// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-148 P0, steps 4b-3 to 4b-8: the open-time train's task beside a
//! session, every way it ends, the association's window (its snapshot at the
//! train's start, its lowering as the flight drains, its restore before the
//! first frame), what the train counts in a session (`Tally`), its line, ran
//! or skipped ([`emit_train`]), what the session's fences read of it (the
//! span, [`ProbeState::fence`], and whether the train met the first frame,
//! [`ProbeState::overlapped`]), and its switch ([`mode`]), with the entry
//! points' skip lines ([`skip`]). **Under `open` the FFmpeg data-channel
//! pump's leader runs it** ([`start`], 4b-8): its state goes to the delivery
//! sampler, the opener reads `overlapped` ([`opener_measured`]), and the task
//! writes its line once it ends (`docs/rate-control.md`, "In the leader pump").
//!
//! **What the task holds (R11).** The association's clock, gauges and pacer,
//! which are atomics and keep no association alive; its [`WindowHandle`], a
//! `Weak`, upgraded for each call on the window alone; the probe channel,
//! which holds its transport as a `Weak`; and a `Weak` of the session's
//! connection and of its SCTP transport. Each handle comes from the
//! transport's accessors, which never wait: one that answers `None` (no
//! association yet, or a slot `stop()` holds) is asked again each tick,
//! within [`NO_ASSOCIATION`]. The connection is upgraded to create
//! `rc-probe` (R2), inside [`NO_CHANNEL`], and for the two pair reads (D31),
//! each inside [`PAIR_READ`]; the session's control slot is a `Weak` too,
//! read at the train's start and at each step until it holds a channel
//! (4b-10), the channel a `Weak` upgraded for one read of its buffered
//! amount at a time (C3). The snapshot holds the association's state while
//! it waits for the association's lock, inside [`NO_SNAPSHOT`]; the lowering
//! and the restore never wait. Nothing else is strong.
//!
//! **Every end** is an [`End`], each with its bound (C8). The token is a
//! child of the session's `session_end` that the pump's guard also cancels
//! ([`Lifetime`]), and every wait races it, so a session's end, or its
//! pump's, ends the task at that wait.
//!
//! **The hand-off.** At the seam the pump calls [`ProbeState::handoff`]. It
//! takes no lock of the association's and never turns the pacer off: it caps
//! the pacer at the bytes in flight (ruling C4), so the first frame waits
//! behind what the train has out until the task's exit, within a tick. Every
//! write to the pacer, the seam's and the task's, is made under the state's
//! one lock, and after the seam's a step's steer only lowers the cap: the cap
//! is the least of the train's and the seam's, whatever the interleaving.
//!
//! **One exit.** Every end but a panic leaves through `one_exit::exit`:
//! first the exit's work, the window lowered toward the snapshot, then
//! `Pacing` dropped, which turns the pacer off. Only `one_exit` can make or
//! drop the task's `Pacing`, and the call that drops it takes a receipt only
//! the work gives, so the order is the types'. The task never calls
//! `Pacing::follow(None)`. On a panic the unwind drops `Pacing`, and nothing
//! is recorded.
//!
//! **The window (D35, ruling C4).** Once `rc-probe` is open, and before the
//! pacer goes on, the task takes the window's snapshot: the association as
//! the train finds it. The exit lowers the window toward it, or to what is in
//! flight where that is more, before the pacer goes off, so the window the
//! train grew lets nothing leave at once. For an end that drains, the restore
//! loop runs beside the span: each tick until the hand-off it tries to write
//! the snapshot back, and at each refusal lowers the window again as the
//! flight drains. Every write to the window is made under the state's lock,
//! as every write to the pacer is, after the pacer's start: none follows the
//! first frame's release. What the window came to is `reset` ([`Facts`]).

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::Notify;
use tokio::time::Instant;
use tokio_util::sync::{CancellationToken, DropGuard};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::ice_transport::ice_candidate_pair::RTCIceCandidatePair;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::sctp::association::delivery::{Acks, Delivery, DeliveryClock};
use webrtc::sctp::association::gauges::{AckSample, GaugeReader, Gauges};
use webrtc::sctp::association::pacer::PaceSwitch;
use webrtc::sctp::association::windows::{Lowered, RestoreRefusal, WindowHandle, Windows};
use webrtc::sctp_transport::RTCSctpTransport;

use crate::media_inflight::PairWatch;
use crate::media_train::{DEADLINE, Pace, Pacing, Reading, Step, Stop, Train, Trials, Unit};

pub mod session;

pub use self::one_exit::run;

/// The step loop's tick: a step each millisecond, as 4a's runner steps.
pub const TICK: Duration = Duration::from_millis(1);
/// How long the association's handles may answer none: `no_association`.
pub const NO_ASSOCIATION: Duration = Duration::from_secs(5);
/// How long `rc-probe` may take to open: `no_channel`.
pub const NO_CHANNEL: Duration = Duration::from_secs(1);
/// How long the window's snapshot may wait for the association's lock:
/// `no_snapshot`.
pub const NO_SNAPSHOT: Duration = Duration::from_millis(100);
/// The span's bound: twice D38's 2.5 s (the plan's §0).
pub const SPAN: Duration = Duration::from_millis(2 * DEADLINE.as_millis() as u64);
/// How long the exit tries again a lowering that found the association's
/// lock held, a try a tick, before it turns the pacer off all the same.
pub const LOWER_WAIT: Duration = Duration::from_millis(10);
/// How long after the stop the restore is tried: `gave_up` at its end.
pub const RESTORE_FOR: Duration = Duration::from_secs(5);
/// The probe channel's label (D31).
pub const PROBE_LABEL: &str = "rc-probe";
/// C3: how long past the least round trip control's buffered amount may
/// stand above 0 without falling before the train yields (`yield`). A
/// constant, not a knob (D41).
pub const YIELD_AFTER: Duration = Duration::from_millis(100);
/// How long one read of the selected candidate pair may take, at the
/// train's start and at its stop (D31, C8's `path_changed`). A read past it
/// finds no pair, which is no change.
pub const PAIR_READ: Duration = Duration::from_millis(100);

/// How the task ended: C8's table, and `first_frame_first`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The machine stopped at one of its own bounds (D38), or read `ready`
    /// after the hand-off.
    Stopped(Stop),
    /// Control's message waited (C3): read as `ready`.
    Yield,
    /// `session_end` fired: the session's stop, close or drop.
    SessionEnd,
    /// The pump's guard dropped: the pump returned, was aborted or panicked.
    PumpEnded,
    /// A write erred: the channel or the association closed.
    SendFailed,
    /// A write waited past what was left of D38's 2.5 s.
    SendTimeout,
    /// The association's handles answered none for [`NO_ASSOCIATION`].
    NoAssociation,
    /// `rc-probe` was refused, or not open within [`NO_CHANNEL`].
    NoChannel,
    /// The window's snapshot waited past [`NO_SNAPSHOT`] for the
    /// association's lock.
    NoSnapshot,
    /// The pair at the stop is not the start's (D31).
    PathChanged,
    /// The session's connection, its transport or its association is gone.
    Gone,
    /// The first frame was handed over before the train wrote a byte: it
    /// writes nothing.
    FirstFrameFirst,
}

impl End {
    pub fn as_str(self) -> &'static str {
        match self {
            End::Stopped(_) => "stopped",
            End::Yield => "yield",
            End::SessionEnd => "session_end",
            End::PumpEnded => "pump_ended",
            End::SendFailed => "send_failed",
            End::SendTimeout => "send_timeout",
            End::NoAssociation => "no_association",
            End::NoChannel => "no_channel",
            End::NoSnapshot => "no_snapshot",
            End::PathChanged => "path_changed",
            End::Gone => "gone",
            End::FirstFrameFirst => "first_frame_first",
        }
    }
}

/// The task's lifetime (C8, ruling Q13): a child of the session's
/// `session_end`, so the session's stop, close or drop ends it, and cancelled
/// by the guard its pump holds, so a pump that returns, is aborted or panics
/// ends it too.
pub struct Lifetime {
    session_end: CancellationToken,
    token: CancellationToken,
}

impl Lifetime {
    /// The task's lifetime under `session_end`, and the guard the pump holds.
    pub fn new(session_end: &CancellationToken) -> (Self, DropGuard) {
        let token = session_end.child_token();
        let guard = token.clone().drop_guard();
        (
            Self {
                session_end: session_end.clone(),
                token,
            },
            guard,
        )
    }

    fn why(&self) -> End {
        if self.session_end.is_cancelled() {
            End::SessionEnd
        } else {
            End::PumpEnded
        }
    }

    fn ended(&self) -> Option<End> {
        self.token.is_cancelled().then(|| self.why())
    }

    async fn cancelled(&self) -> End {
        self.token.cancelled().await;
        self.why()
    }
}

/// The association's acknowledgement clock and gauges, lock-free.
pub trait Meters: Send + Sync {
    fn delivery(&self) -> Delivery;
    /// The SACKs the association accepted and the instant of the last
    /// (4b-5b): loads, taking nothing. A step reads them before the gauges.
    fn acks(&self) -> Acks;
    /// The gauges, taking the least acknowledgement delay: the train is the
    /// one taker (C1).
    fn take(&self) -> Gauges;
    /// The gauges, taking nothing: the seam's read of what is in flight.
    fn peek(&self) -> Gauges;
    /// FR-148 D96 — the least acknowledgement sample since the previous
    /// such take, taking it: the gauges' span word, which neither take nor
    /// peek touches. Its one taker is the probe session at rest
    /// (`session::RestNoise`).
    fn take_span(&self) -> Option<AckSample>;
}

/// [`Meters`] on an association's own clock and gauges.
pub struct SctpMeters {
    clock: DeliveryClock,
    gauges: GaugeReader,
}

impl SctpMeters {
    pub fn new(clock: DeliveryClock, gauges: GaugeReader) -> Self {
        Self { clock, gauges }
    }
}

impl Meters for SctpMeters {
    fn delivery(&self) -> Delivery {
        self.clock.read()
    }

    fn acks(&self) -> Acks {
        self.clock.acks()
    }

    fn take(&self) -> Gauges {
        self.gauges.take()
    }

    fn peek(&self) -> Gauges {
        self.gauges.peek()
    }

    fn take_span(&self) -> Option<AckSample> {
        self.gauges.take_span()
    }
}

/// An association's handles, as the task holds them.
pub struct Handles<W> {
    pub meters: Arc<dyn Meters>,
    pub pacer: PaceSwitch,
    /// The window's handle: the snapshot, the lowering and the restore.
    pub windows: W,
}

/// The three calls the task makes on the association's window: the vendored
/// [`WindowHandle`]'s, and in the cells a stand-in's.
pub trait WindowCalls: Send + Sync {
    /// The congestion window, slow start threshold and `partial_bytes_acked`
    /// as they stand, read under the association's lock, which it waits
    /// for; `None` once the association is gone.
    fn snapshot(&self) -> impl Future<Output = Option<Windows>> + Send;
    /// Writes `to` back, under the association's lock, only with nothing
    /// pending or in flight, outside fast recovery, and with `may`, asked
    /// last, agreeing. It never waits for the lock.
    fn try_restore(&self, to: &Windows, may: impl FnOnce() -> bool) -> Result<(), RestoreRefusal>;
    /// Lowers the congestion window toward `to`'s, never below what is in
    /// flight or one MTU, and never raises it. It never waits for the lock.
    fn try_lower(&self, to: &Windows) -> Result<Lowered, RestoreRefusal>;
}

impl WindowCalls for WindowHandle {
    fn snapshot(&self) -> impl Future<Output = Option<Windows>> + Send {
        WindowHandle::snapshot(self)
    }

    fn try_restore(&self, to: &Windows, may: impl FnOnce() -> bool) -> Result<(), RestoreRefusal> {
        WindowHandle::try_restore(self, to, may)
    }

    fn try_lower(&self, to: &Windows) -> Result<Lowered, RestoreRefusal> {
        WindowHandle::try_lower(self, to)
    }
}

/// The window's handle and the snapshot taken with it: what the exit and the
/// restore loop lower the window toward, and what the restore writes back.
struct Snapped<W> {
    handle: W,
    snapshot: Windows,
}

/// What a handle's reach answers.
pub enum Reach<T> {
    Ready(T),
    /// Not yet: no association, or its slot is held. Asked again next tick.
    NotYet,
    Gone,
}

/// Why `rc-probe` did not open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unopened {
    /// The connection is gone: `gone`.
    Gone,
    /// The connection refused it, or it closed while it opened: `no_channel`.
    Refused,
}

/// What the task runs beside: a session's connection (`PeerLink`), or in
/// the cells a stand-in or `shaped_link`'s association.
pub trait Link: Send + Sync {
    type Writer: ProbeWriter;
    type Windows: WindowCalls;
    /// The session's control channel, whose buffered amount the yield reads
    /// (C3).
    type Control: ProbeWriter;
    /// The association's handles, from accessors that never wait.
    fn handles(&self) -> Reach<Handles<Self::Windows>>;
    /// Opens `rc-probe`, ordered and reliable (D34).
    fn open_probe(&self) -> impl Future<Output = Result<Self::Writer, Unopened>> + Send;
    /// Whether the session still holds its connection.
    fn alive(&self) -> bool;
    /// The session's control channel, as a `Weak` (R11), asked at the train's
    /// start and again at each step until it answers one (4b-10), never
    /// waiting: the task upgrades it for one read at a time, and keeps nothing
    /// strong. `None` when the session has none yet: no yield is read.
    fn control(&self) -> Option<Weak<Self::Control>> {
        None
    }
    /// The selected candidate pair, read once (D31, R13): `None` when the
    /// connection is gone or no pair is selected.
    fn pair(&self) -> impl Future<Output = Option<RTCIceCandidatePair>> + Send {
        async { None }
    }
}

/// Why a write did not go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unsent {
    Failed,
    Timeout,
}

/// A channel the task writes or watches. The train writes `rc-probe`, and
/// reads its buffered amount at each step (C2) and for the span; it reads
/// control's at each step (C3) with the same [`ProbeWriter::buffered`].
pub trait ProbeWriter: Send + Sync {
    /// Writes one message, waiting at most `bound` (`send_timeout`).
    fn send_within(
        &self,
        message: &Bytes,
        bound: Duration,
    ) -> impl Future<Output = Result<(), Unsent>> + Send;
    /// The channel's bytes written and not yet acknowledged.
    fn buffered(&self) -> impl Future<Output = usize> + Send;
}

impl ProbeWriter for RTCDataChannel {
    async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
        // A write cut at its bound, or by the race it waits in, was never
        // queued: SCTP queues a small message as its last step, with no await after.
        match tokio::time::timeout(bound, self.send(message)).await {
            Ok(Ok(_)) => Ok(()),
            Ok(Err(_)) => Err(Unsent::Failed),
            Err(_) => Err(Unsent::Timeout),
        }
    }

    async fn buffered(&self) -> usize {
        self.buffered_amount().await
    }
}

impl<W: ProbeWriter> ProbeWriter for Arc<W> {
    fn send_within(
        &self,
        message: &Bytes,
        bound: Duration,
    ) -> impl Future<Output = Result<(), Unsent>> + Send {
        (**self).send_within(message, bound)
    }

    fn buffered(&self) -> impl Future<Output = usize> + Send {
        (**self).buffered()
    }
}

/// A session's control slot (`AgentPeer::control_dc`): the viewer's
/// `control` channel once it has opened, `None` until then.
pub type ControlSlot = tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>;

/// The channel a slot holds now, never waiting: the slot upgraded for this
/// read alone, then `try_lock`. A held lock, an empty slot, and a slot its
/// owner has dropped all read as none.
fn channel_in<T>(slot: &Weak<tokio::sync::Mutex<Option<Arc<T>>>>) -> Option<Weak<T>> {
    let slot = slot.upgrade()?;
    let held = slot.try_lock().ok()?;
    held.as_ref().map(Arc::downgrade)
}

/// A session's connection, held as R11 says: `Weak`s only.
pub struct PeerLink {
    pc: Weak<RTCPeerConnection>,
    sctp: Weak<RTCSctpTransport>,
    control: Option<Weak<ControlSlot>>,
}

impl PeerLink {
    pub fn new(pc: &Arc<RTCPeerConnection>) -> Self {
        Self {
            pc: Arc::downgrade(pc),
            sctp: Arc::downgrade(&pc.sctp()),
            control: None,
        }
    }

    /// The session's control slot, for the yield (C3), held as a `Weak`
    /// (R11): [`Link::control`] reads it at the train's start and the task
    /// reads it again at each step until it holds a channel (4b-10), so a
    /// channel that opens after the train's start is read from the step that
    /// finds it.
    pub fn with_control_slot(self, slot: &Arc<ControlSlot>) -> Self {
        Self {
            control: Some(Arc::downgrade(slot)),
            ..self
        }
    }
}

impl Link for PeerLink {
    type Writer = Arc<RTCDataChannel>;
    type Windows = WindowHandle;
    type Control = RTCDataChannel;

    fn handles(&self) -> Reach<Handles<WindowHandle>> {
        let Some(sctp) = self.sctp.upgrade() else {
            return Reach::Gone;
        };
        match (
            sctp.delivery_clock(),
            sctp.gauges(),
            sctp.pacer(),
            sctp.windows(),
        ) {
            (Some(clock), Some(gauges), Some(pacer), Some(windows)) => Reach::Ready(Handles {
                meters: Arc::new(SctpMeters::new(clock, gauges)),
                pacer,
                windows,
            }),
            _ => Reach::NotYet,
        }
    }

    async fn open_probe(&self) -> Result<Arc<RTCDataChannel>, Unopened> {
        let probe = {
            // R2: the one upgrade outside the two pair reads, for this call
            // only, inside the open's bound.
            let Some(pc) = self.pc.upgrade() else {
                return Err(Unopened::Gone);
            };
            let ordered = RTCDataChannelInit {
                ordered: Some(true),
                ..Default::default()
            };
            pc.create_data_channel(PROBE_LABEL, Some(ordered))
                .await
                .map_err(|_| Unopened::Refused)?
        };
        loop {
            match probe.ready_state() {
                RTCDataChannelState::Open => return Ok(probe),
                RTCDataChannelState::Closing | RTCDataChannelState::Closed => {
                    return Err(Unopened::Refused);
                }
                _ => tokio::time::sleep(TICK).await,
            }
        }
    }

    fn alive(&self) -> bool {
        self.pc.strong_count() > 0
    }

    /// The slot's channel as the slot holds it now, never waiting
    /// ([`channel_in`]): a held lock, an empty slot, and a slot the session
    /// has dropped all read as none, and the train's next step asks again.
    fn control(&self) -> Option<Weak<RTCDataChannel>> {
        channel_in(self.control.as_ref()?)
    }

    async fn pair(&self) -> Option<RTCIceCandidatePair> {
        // D31, R13: one of the two pair reads, the connection upgraded for
        // it alone, as `on_pair_check` reads the pair (`media_delivery`).
        let dtls = self.pc.upgrade()?.sctp().transport();
        dtls.ice_transport().get_selected_candidate_pair().await
    }
}

/// What the task and the pump share: the hand-off, the span, the outcome and
/// the facts for the line, and what the session's fences read (4b-6).
#[derive(Default)]
pub struct ProbeState {
    /// The hand-off's flag, for a read without the lock. It is set under the
    /// lock, after the seam's cap.
    handed: AtomicBool,
    written: AtomicU64,
    wake: Notify,
    inner: Mutex<Inner>,
    /// The exit's seam for the cells: what the pacer was when each exit began.
    #[cfg(test)]
    exits: Mutex<Vec<ExitSeen>>,
}

#[derive(Default)]
struct Inner {
    /// The pacer the task turned on, from then until its exit turns it off.
    live: Option<PaceSwitch>,
    /// The association's gauges, from the pacer's start, and kept after the
    /// exit: the stop's read, the seam's read of the window, and the span's
    /// of the losses. Atomics, which keep no association alive (R11).
    meters: Option<Arc<dyn Meters>>,
    handoff: Option<Handoff>,
    paced_at: Option<Instant>,
    first_write: Option<Instant>,
    span_end: Option<(Instant, SpanEnd)>,
    outcome: Option<End>,
    reading: Option<Reading>,
    facts: Facts,
    /// The restore's last refusal, and the last refusal seen: the exit's
    /// lowering's, then each restore's. `reset_refusal` is one of the two.
    restore_refusal: Option<RestoreRefusal>,
    refusal: Option<RestoreRefusal>,
    /// The task has ended: a hand-off after it records nothing for the line.
    over: bool,
    /// FR-148 P3-3 — the session's probes after the open: the terms the
    /// sampler publishes, the latest probe's span, and its reading.
    session: session::Shared,
}

/// What the task records for the train's line (C11), each fact complete once
/// [`run`] has returned. A fact the task never reached stays `None`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Facts {
    /// The window as the train found it: taken once `rc-probe` opened, before
    /// the pacer went on and before the train's first write. Its `ssthresh`
    /// is the line's `ssthresh_at_start`.
    pub snapshot: Option<Windows>,
    /// The gauges, read with the snapshot: the open path and the peer's
    /// window at the start.
    pub start: Option<Gauges>,
    /// The length of the train's messages (`Train::message_len`).
    pub message_len: Option<usize>,
    /// What the cap's trials came to at the stop (`Train::trials`).
    pub trials: Option<Trials>,
    /// The stop, as the exit found it.
    pub stop: Option<AtStop>,
    /// The exit's lowering: its last answer.
    pub exit_lowering: Option<Result<Lowered, RestoreRefusal>>,
    /// The lowerings the task wrote, the exit's and the loop's, and the last.
    pub lowerings: u32,
    pub last_lowered: Option<Lowered>,
    /// When the exit turned the pacer off.
    pub unpaced_at: Option<Instant>,
    /// When the restore wrote the snapshot back.
    pub restored_at: Option<Instant>,
    /// What the first frame met, and why: `None` for an end before the
    /// train's first write, the skip line's.
    pub reset: Option<Reset>,
    pub reset_refusal: Option<RestoreRefusal>,
    /// The congestion window at the first frame's release: the hand-off with
    /// the pacer off, the exit's `off` with it on (its cap held the frame).
    pub cwnd_at_handoff: Option<u32>,
    /// The hand-off's instant less the stop's.
    pub first_frame_after: Option<Offset>,
    /// Fast retransmissions and T3-rtx expiries from the stop to the span's
    /// end, or its cut.
    pub losses_after_stop: Option<(u64, u64)>,
    /// The span's end less the first write.
    pub span: Option<Duration>,
    /// What the train counts in a session (4b-5), as its last step read
    /// them: the least of the peer's window over the steps; the bytes the
    /// association acknowledged over the train beside the probe's own (C2);
    /// the longest control's buffered amount stood above 0 without falling
    /// (C3), a read past its bound counting that bound, `None` where the
    /// train never held a control channel, or it was gone at each step's
    /// read from the one that found it (4b-10); and the longest gap between
    /// two steps (C12), `None` with one step.
    pub rwnd_min: Option<u32>,
    pub others_bytes: Option<u64>,
    pub control_wait_max: Option<Duration>,
    pub step_gap_max: Option<Duration>,
    /// What the acknowledgements say (4b-5b): the peer's window read with
    /// the snapshot, `None` while no SACK had said it (`rwnd_min` takes the
    /// same rule); the SACKs the association accepted from the train's first
    /// write to its stop; and the longest gap between two consecutive SACKs
    /// inside that span, read at the steps, `None` below two.
    pub rwnd_start: Option<u32>,
    pub acks: Option<u64>,
    pub ack_gap_max: Option<Duration>,
    /// The least round trip the yield rule held at the step before the one
    /// that read `control_wait_max` (4b-7): that stand is at most
    /// `YIELD_AFTER`, this least and one step's gap. At a yield whose
    /// declared stand is the longest, it is the least of the step before
    /// the declaring one. `None` where no SACK had set a least by then. The
    /// real-time cells' bar on the stand reads it, and the line carries it
    /// as `control_wait_least_ms` (4b-10).
    pub control_wait_least: Option<Duration>,
    /// When the train first held the session's control channel, on the
    /// clock its steps read (4b-10): zero where the read at its start held
    /// it, and otherwise when the step that found it asked. `None` where no
    /// ask found one.
    pub control_found: Option<Duration>,
}

/// The stop: the train's end, as the exit found it before its lowering.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AtStop {
    pub at: Instant,
    /// One read of the gauges: the line's `inflight_at_stop` and
    /// `pending_at_stop`, and where `losses_after_stop` starts. `None` before
    /// the pacer went on.
    pub gauges: Option<Gauges>,
}

/// The first frame's hand-off against the stop: after it, or before it, as
/// at a `ready` stop, where the frame came first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Offset {
    /// At the stop, or this long after it.
    After(Duration),
    /// This long before it.
    Before(Duration),
}

impl Offset {
    fn between(stop: Instant, handoff: Instant) -> Self {
        match handoff.checked_duration_since(stop) {
            Some(after) => Self::After(after),
            None => Self::Before(stop.duration_since(handoff)),
        }
    }
}

/// What the first frame met (D35, ruling C4): the line's `reset`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reset {
    /// The restore wrote the snapshot back before the hand-off.
    Restored,
    /// The frame was handed over with no restore, and the window had been
    /// lowered before its release.
    Lowered,
    /// The frame was handed over with no restore, and no lowering written
    /// before its release.
    SkippedBusy,
    /// The loop ended with neither a restore nor a hand-off.
    GaveUp,
    /// An end that cuts the span, after the first write: no loop ran.
    NotTried,
}

impl Reset {
    pub fn as_str(self) -> &'static str {
        match self {
            Reset::Restored => "restored",
            Reset::Lowered => "lowered",
            Reset::SkippedBusy => "skipped_busy",
            Reset::GaveUp => "gave_up",
            Reset::NotTried => "not_tried",
        }
    }
}

/// How the restore loop ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Followed {
    Restored,
    Handed,
    GaveUp,
}

/// One try of the restore loop.
enum Tried {
    Restored,
    Handed,
    Refused,
    Gone,
}

/// The hand-off, and the cap the seam set if the pacer was on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Handoff {
    pub at: Instant,
    pub capped: Option<SeamCap>,
}

/// What the seam read in flight, and the cap it set: the least of that and
/// the train's cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SeamCap {
    pub inflight: u64,
    pub cap: u64,
}

/// How the span ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanEnd {
    /// The last byte the train wrote was acknowledged.
    Drained,
    /// Its bound, [`SPAN`] from the first write, passed first.
    Bound,
    /// The session, its pump or its channel ended it.
    Cut,
}

/// FR-148 P0 (4b-6) — the span as the session's fences read it
/// ([`ProbeState::fence`]): plain values, which the delivery sampler hands to
/// the readers that do not import this module, the governor and the budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Fence {
    /// The train's first write: the span's start.
    pub start: Instant,
    /// The span's end: its drain, its cut, or its bound, [`SPAN`] from the
    /// first write, once that has passed, closed by the task or not yet.
    /// `None` while it is open.
    pub end: Option<Instant>,
    /// The reset was `lowered` or `skipped_busy` ([`Reset`]): the first
    /// frame's release met the train's window, and its burst lands after the
    /// span.
    pub burst: bool,
}

impl Fence {
    /// Whether a reader at `now` is inside the span: before its end. A `now`
    /// read before the first write was noted is inside too, since the train
    /// had begun writing before the reader looked.
    pub fn inside(&self, now: Instant) -> bool {
        self.end.is_none_or(|end| now < end)
    }
}

#[cfg(test)]
#[derive(Debug, Clone, Copy)]
pub(crate) struct ExitSeen {
    pub(crate) end: End,
    pub(crate) at: Instant,
    pub(crate) pacer_on: bool,
    pub(crate) cap: Option<u64>,
}

impl ProbeState {
    /// The one lock. No await holds it, and a poisoned one is still read, so
    /// the pump's seam never panics on it.
    fn lock(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The seam's hand-off: the first frame is about to go. It records the
    /// hand-off and its instant and, if the pacer is on, caps it at the bytes
    /// in flight now (the gauges' `inflight_bytes`), or where the train's cap
    /// already was below that. It takes no lock of the association's and
    /// never turns the pacer off (ruling C4): the gauges and `PaceSwitch` are
    /// atomics, and the lock it takes is this state's, which no await holds.
    /// The task's exit turns the pacer off within a tick. With the pacer off
    /// the frame is released here, and the same read of the gauges gives the
    /// window it meets. Called again, it writes nothing.
    pub fn handoff(&self) {
        if self.handed.load(Ordering::SeqCst) {
            return;
        }
        let mut guard = self.lock();
        let inner = &mut *guard;
        if inner.handoff.is_some() {
            return;
        }
        let at = Instant::now();
        let gauges = inner.meters.as_ref().map(|meters| meters.peek());
        let capped = match (&inner.live, gauges) {
            (Some(switch), Some(gauges)) if switch.is_on() => {
                let inflight = gauges.inflight_bytes;
                let cap = switch.cap().map_or(inflight, |c| c.min(inflight));
                switch.steer(switch.share(), Some(cap));
                Some(SeamCap { inflight, cap })
            }
            _ => None,
        };
        if !inner.over {
            if capped.is_none() {
                inner.facts.cwnd_at_handoff = gauges.map(|gauges| gauges.cwnd);
            }
            if let Some(stop) = inner.facts.stop {
                inner.facts.first_frame_after = Some(Offset::between(stop.at, at));
            }
        }
        inner.handoff = Some(Handoff { at, capped });
        self.handed.store(true, Ordering::SeqCst);
        drop(guard);
        self.wake.notify_waiters();
    }

    pub fn is_handed(&self) -> bool {
        self.handed.load(Ordering::SeqCst)
    }

    pub fn handed(&self) -> Option<Handoff> {
        self.lock().handoff
    }

    /// When the task turned the pacer on.
    pub fn paced_at(&self) -> Option<Instant> {
        self.lock().paced_at
    }

    /// When the train began its first write: the span's start.
    pub fn first_write(&self) -> Option<Instant> {
        self.lock().first_write
    }

    /// Bytes of payload the train wrote.
    pub fn written(&self) -> u64 {
        self.written.load(Ordering::SeqCst)
    }

    /// Whether the span is open at `now` (the plan's §0): from the first
    /// write until the last byte the train wrote is acknowledged, or its
    /// bound.
    pub fn span_open(&self, now: Instant) -> bool {
        let inner = self.lock();
        inner.first_write.is_some_and(|first| {
            let end = inner.span_end.map_or(first + SPAN, |(at, _)| at);
            first <= now && now < end
        })
    }

    pub fn span_end(&self) -> Option<(Instant, SpanEnd)> {
        self.lock().span_end
    }

    /// How the task ended, once its exit has run.
    pub fn outcome(&self) -> Option<End> {
        self.lock().outcome
    }

    /// The machine's reading, at an end that is its stop.
    pub fn reading(&self) -> Option<Reading> {
        self.lock().reading.clone()
    }

    /// What the task recorded for the line: complete once [`run`] returned.
    pub fn facts(&self) -> Facts {
        self.lock().facts
    }

    /// FR-148 P0 (4b-6) — the span at `now`, as the session's fences read it:
    /// `None` until the train's first write, and for a train that never
    /// wrote. Its bound, once passed, is its end, as [`Self::span_open`]
    /// reads it; `burst` is read from the reset, which the task records at
    /// its end. It never waits, and takes no lock but the state's own.
    pub fn fence(&self, now: Instant) -> Option<Fence> {
        let inner = self.lock();
        // FR-148 P3-3 — a session probe's span, once one wrote, is the latest:
        // the readers fence it as they fence the train's. No burst: the
        // stream ran beside it all along.
        if let Some(span) = inner.session.span {
            let bound = span.start + SPAN;
            let end = span.end.or_else(|| (now >= bound).then_some(bound));
            return Some(Fence {
                start: span.start,
                end,
                burst: false,
            });
        }
        let start = inner.first_write?;
        let bound = start + SPAN;
        let end = inner
            .span_end
            .map(|(at, _)| at)
            .or_else(|| (now >= bound).then_some(bound));
        let burst = matches!(inner.facts.reset, Some(Reset::Lowered | Reset::SkippedBusy));
        Some(Fence { start, end, burst })
    }

    /// FR-148 P3-3 (D94, the lending rule) — the target a session probe's
    /// span lends the in-flight budget at `now`: its latest round's, while the
    /// span is open; `None` outside one, and always for the open-time train.
    pub fn lent(&self, now: Instant) -> Option<u64> {
        let inner = self.lock();
        let span = inner.session.span?;
        let open = span.end.is_none_or(|end| now < end) && now < span.start + SPAN;
        open.then_some(span.lent_bps)
    }

    /// FR-148 P3-3 — the sampler's terms at its heartbeat, for the task.
    pub fn publish(&self, terms: session::Terms) {
        self.lock().session.terms = Some(terms);
    }

    /// The terms the sampler published last.
    pub fn terms(&self) -> Option<session::Terms> {
        self.lock().session.terms
    }

    /// FR-148 P3-3 — a session probe's reading the sampler has not folded,
    /// taken: the sampler folds each once.
    pub fn take_session_reading(&self) -> Option<crate::media_train::beside::Probed> {
        self.lock().session.reading.take()
    }

    /// FR-148 P3-3 — how the sampler's fold of the last reading moved the
    /// bracket: the task's interval reads it.
    pub fn note_moved(&self, moved: session::Moved) {
        self.lock().session.moved = Some(moved);
    }

    fn take_moved(&self) -> Option<session::Moved> {
        self.lock().session.moved.take()
    }

    fn note_session_reading(&self, probed: crate::media_train::beside::Probed) {
        self.lock().session.reading = Some(probed);
    }

    /// The cells' seam: a session span as the task opens, lends and closes it.
    pub(crate) fn open_session_span(&self, at: Instant, lent_bps: u64) {
        self.lock().session.span = Some(session::Span {
            start: at,
            end: None,
            lent_bps,
        });
    }

    pub(crate) fn lend_session_span(&self, lent_bps: u64) {
        if let Some(span) = self
            .lock()
            .session
            .span
            .as_mut()
            .filter(|s| s.end.is_none())
        {
            span.lent_bps = lent_bps;
        }
    }

    pub(crate) fn close_session_span(&self, at: Instant) {
        if let Some(span) = self
            .lock()
            .session
            .span
            .as_mut()
            .filter(|s| s.end.is_none())
        {
            span.end = Some(at);
        }
    }

    /// FR-148 P0 (D35, R18) — whether the train and the first frame met: the
    /// train wrote, and the machine's stop in its reading is `ready` (4b-5's
    /// yield's is too), or the end is `yield`, or the reset is `lowered` or
    /// `skipped_busy`. The opener reads it to skip FR-35's write to the rate
    /// memory (4b-8). False for a train that never wrote a byte
    /// (`first_frame_first`, every skip), and for a `restored` reset after a
    /// stop that is not `ready`. It reads what the task recorded, complete
    /// once [`run`] has returned: until the task's end a reset not yet
    /// written reads as none. It never waits, and takes no lock but the
    /// state's own.
    pub fn overlapped(&self) -> bool {
        let inner = self.lock();
        inner.first_write.is_some()
            && (inner
                .reading
                .as_ref()
                .is_some_and(|reading| reading.stop == Stop::Ready)
                || inner.outcome == Some(End::Yield)
                || matches!(inner.facts.reset, Some(Reset::Lowered | Reset::SkippedBusy)))
    }

    /// Waits for the hand-off. A `Notified` hears `notify_waiters` from the
    /// moment it is made, so a hand-off between the check and the wait
    /// still wakes it.
    async fn handed_wait(&self) {
        loop {
            let woken = self.wake.notified();
            if self.is_handed() {
                return;
            }
            woken.await;
        }
    }

    fn note_first_write(&self) {
        self.lock().first_write.get_or_insert_with(Instant::now);
    }

    fn note_written(&self, bytes: u64) {
        self.written.fetch_add(bytes, Ordering::SeqCst);
    }

    fn note_snapshot(&self, snapshot: Windows, start: Gauges) {
        let mut inner = self.lock();
        inner.facts.snapshot = Some(snapshot);
        inner.facts.start = Some(start);
    }

    /// The train's message length, and its trials so far: after its start
    /// and after each step, so they are the stop's at any end.
    fn note_train(&self, train: &Train) {
        let mut inner = self.lock();
        inner.facts.message_len = Some(train.message_len());
        inner.facts.trials = Some(train.trials());
    }

    /// What the train counted (4b-5), after each step's reads, so it is the
    /// last step's at any end; and again after the stop's read (4b-5b).
    fn note_tally(&self, tally: &Tally) {
        let mut inner = self.lock();
        inner.facts.rwnd_min = tally.rwnd_min;
        inner.facts.others_bytes = tally.others_bytes();
        inner.facts.control_wait_max = tally.control_wait_max();
        inner.facts.step_gap_max = tally.step_gap_max;
        inner.facts.rwnd_start = tally.rwnd_start;
        inner.facts.acks = tally.acks();
        inner.facts.ack_gap_max = tally.ack_gap_max;
        inner.facts.control_wait_least = tally.wait_least;
        inner.facts.control_found = tally.control_found;
    }

    /// The stop, at the exit's start and before its lowering: its instant and
    /// one read of the gauges. A hand-off already made came before it.
    fn note_stop(&self) {
        let mut guard = self.lock();
        let inner = &mut *guard;
        let at = Instant::now();
        let gauges = inner.meters.as_ref().map(|meters| meters.peek());
        inner.facts.stop = Some(AtStop { at, gauges });
        if let Some(handoff) = inner.handoff {
            inner.facts.first_frame_after = Some(Offset::between(at, handoff.at));
        }
    }

    fn stopped_at(&self) -> Option<Instant> {
        self.lock().facts.stop.map(|stop| stop.at)
    }

    /// One lowering, under the state's lock, as every write of the task's to
    /// the window is: it never waits, so no await holds the lock, and the
    /// seam's hand-off is ordered against it.
    fn lower<W: WindowCalls>(&self, window: &Snapped<W>) -> Result<Lowered, RestoreRefusal> {
        let mut inner = self.lock();
        let answer = window.handle.try_lower(&window.snapshot);
        if let Ok(lowered) = answer {
            inner.facts.lowerings += 1;
            inner.facts.last_lowered = Some(lowered);
        }
        answer
    }

    /// The exit's lowering, once it has ended: its last answer.
    fn note_exit_lowering(&self, answer: Result<Lowered, RestoreRefusal>) {
        let mut inner = self.lock();
        inner.facts.exit_lowering = Some(answer);
        if let Err(refusal) = answer {
            inner.refusal = Some(refusal);
        }
    }

    /// One try of the restore loop, under the state's lock: none once the
    /// hand-off has come. The restore asks its gate, D35's third condition,
    /// last and under the association's lock. On a refusal the window is
    /// lowered toward the snapshot, following the drain down, and the
    /// restore's refusal stays the last one: a lowering's adds nothing but
    /// `gone`.
    fn restore<W: WindowCalls>(&self, window: &Snapped<W>) -> Tried {
        let mut guard = self.lock();
        let inner = &mut *guard;
        if inner.handoff.is_some() {
            return Tried::Handed;
        }
        match window
            .handle
            .try_restore(&window.snapshot, || !self.is_handed())
        {
            Ok(()) => {
                inner.facts.restored_at = Some(Instant::now());
                Tried::Restored
            }
            // The hand-off came under the association's lock: as the hand-off.
            Err(RestoreRefusal::Gate) => Tried::Handed,
            Err(refusal) => {
                inner.restore_refusal = Some(refusal);
                inner.refusal = Some(refusal);
                if refusal == RestoreRefusal::Gone {
                    return Tried::Gone;
                }
                match window.handle.try_lower(&window.snapshot) {
                    Ok(lowered) => {
                        inner.facts.lowerings += 1;
                        inner.facts.last_lowered = Some(lowered);
                        Tried::Refused
                    }
                    Err(RestoreRefusal::Gone) => {
                        inner.refusal = Some(RestoreRefusal::Gone);
                        Tried::Gone
                    }
                    Err(_) => Tried::Refused,
                }
            }
        }
    }

    /// The span's end, with its losses since the stop (C4: the burst's cost,
    /// if the first frame met one) and its length.
    fn close_span(&self, how: SpanEnd) {
        let mut guard = self.lock();
        let inner = &mut *guard;
        if let (Some(first), None) = (inner.first_write, inner.span_end) {
            let at = Instant::now().min(first + SPAN);
            inner.span_end = Some((at, how));
            inner.facts.span = Some(at.duration_since(first));
            let stopped = inner.facts.stop.and_then(|stop| stop.gauges);
            if let (Some(meters), Some(stopped)) = (&inner.meters, stopped) {
                let now = meters.peek();
                inner.facts.losses_after_stop = Some((
                    now.fast_retransmits
                        .saturating_sub(stopped.fast_retransmits),
                    now.t3_expiries.saturating_sub(stopped.t3_expiries),
                ));
            }
        }
    }

    fn record(&self, end: End, reading: Option<Reading>) {
        let mut inner = self.lock();
        debug_assert!(inner.outcome.is_none(), "one outcome a task");
        inner.outcome = Some(end);
        inner.reading = reading;
    }

    /// The task's end: the line's `reset` and its refusal, from how the loop
    /// ended. An end before the first write has none: it is the skip line's.
    /// Every lowering the task wrote came before the first frame's release:
    /// the exit's before its `off`, the loop's before the hand-off, each
    /// under the lock the seam takes.
    fn finish(&self, followed: Option<Followed>) {
        let mut inner = self.lock();
        inner.over = true;
        if inner.first_write.is_none() {
            return;
        }
        let (reset, refusal) = match followed {
            None => (Reset::NotTried, None),
            Some(Followed::Restored) => (Reset::Restored, None),
            Some(Followed::Handed) if inner.facts.lowerings > 0 => {
                (Reset::Lowered, inner.restore_refusal)
            }
            Some(Followed::Handed) => (Reset::SkippedBusy, inner.refusal),
            Some(Followed::GaveUp) => (Reset::GaveUp, inner.refusal),
        };
        inner.facts.reset = Some(reset);
        inner.facts.reset_refusal = refusal;
    }

    #[cfg(test)]
    fn see_exit(&self, end: End) {
        let (pacer_on, cap) = self
            .lock()
            .live
            .as_ref()
            .map_or((false, None), |switch| (switch.is_on(), switch.cap()));
        self.exits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(ExitSeen {
                end,
                at: Instant::now(),
                pacer_on,
                cap,
            });
    }

    #[cfg(test)]
    pub(crate) fn exits(&self) -> Vec<ExitSeen> {
        self.exits
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// A span as a cell outside this module sets one (4b-6): the train's
    /// first write, the span's end (`None` while it is open) and the reset.
    #[cfg(test)]
    pub(crate) fn set_span(&self, first: Instant, end: Option<Instant>, reset: Option<Reset>) {
        let mut inner = self.lock();
        inner.first_write = Some(first);
        inner.span_end = end.map(|at| (at, SpanEnd::Drained));
        inner.facts.reset = reset;
    }

    /// A task's end as a cell outside this module sets one (FR-148 P3-1):
    /// the outcome, the machine's reading and the trials at the stop.
    #[cfg(test)]
    pub(crate) fn set_end(&self, end: End, reading: Option<Reading>, trials: Option<Trials>) {
        let mut inner = self.lock();
        inner.outcome = Some(end);
        inner.reading = reading;
        inner.facts.trials = trials;
    }
}

/// The sampler that holds the state is `Debug`: the state's atomics, with no
/// lock taken.
impl std::fmt::Debug for ProbeState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProbeState")
            .field("handed", &self.is_handed())
            .field("written", &self.written())
            .finish_non_exhaustive()
    }
}

/// The one exit, and the only code that makes, steers or drops the task's
/// `Pacing`.
mod one_exit {
    use super::*;

    /// The task's hold on the pacer: `Pacing` from the train's start, nothing
    /// before it. Only this module makes one, and only [`exit`] drops it.
    pub(super) struct Paced(Option<Pacing>);

    impl Paced {
        /// The cells' seam: a hold that never paced, for driving the steering
        /// and the exit by hand.
        #[cfg(test)]
        pub(super) fn idle() -> Self {
            Self(None)
        }

        /// Turns the pacer on, unless the first frame was already handed
        /// over: then it answers `false` and the pacer stays off.
        pub(super) fn on(
            &mut self,
            state: &ProbeState,
            pacer: &PaceSwitch,
            meters: &Arc<dyn Meters>,
        ) -> bool {
            let mut inner = state.lock();
            if inner.handoff.is_some() {
                return false;
            }
            inner.live = Some(pacer.clone());
            inner.meters = Some(Arc::clone(meters));
            inner.paced_at = Some(Instant::now());
            self.0 = Some(Pacing::on(pacer.clone()));
            true
        }

        /// Steers the pacer to a step's pace, under the lock the seam takes.
        /// Before the hand-off it follows the pace. After it, a step only
        /// lowers the cap and keeps the share: a step that read "not handed"
        /// before the seam capped steers after it, sees the hand-off here,
        /// and cannot lift the cap.
        pub(super) fn steer(&self, state: &ProbeState, pace: Pace) {
            let Some(pacing) = &self.0 else {
                return;
            };
            let inner = state.lock();
            if inner.handoff.is_none() {
                pacing.follow(Some(pace));
                return;
            }
            if let (Some(cap), Some(switch)) = (pace.cap, &inner.live)
                && switch.cap().is_none_or(|held| cap < held)
            {
                switch.steer(switch.share(), Some(cap));
            }
        }
    }

    /// Runs a train beside a session until one of its ends, and returns it.
    /// Every end but a panic leaves the train through [`exit`]. After the
    /// exit the task waits out the span and, beside it, the restore loop.
    /// `life` is the session's: [`Lifetime::new`] makes it, and the pump
    /// holds its guard.
    pub async fn run<L: Link>(link: L, state: Arc<ProbeState>, life: Lifetime) -> End {
        run_keeping(&link, &state, &life).await.0
    }

    /// FR-148 P3-3 — [`run`], answering `rc-probe` too, where the train
    /// opened it: the session's probes after it write on the same channel.
    pub(super) async fn run_keeping<L: Link>(
        link: &L,
        state: &Arc<ProbeState>,
        life: &Lifetime,
    ) -> (End, Option<L::Writer>) {
        let (link, state, life) = (link, state.as_ref(), life);
        let mut paced = Paced(None);
        let mut probe = None;
        let mut window = None;
        let mut tallied = None;
        let (end, reading) = train(
            link,
            state,
            life,
            &mut paced,
            &mut probe,
            &mut window,
            &mut tallied,
        )
        .await;
        // 4b-5b: the acknowledgements at the stop, the end of `acks`'s span:
        // no await from this read to the exit's read of the stop.
        if let Some((tally, meters)) = tallied.as_mut() {
            tally.stop(meters.acks());
            state.note_tally(tally);
        }
        let end = exit(state, life, paced, window.as_ref(), end, reading).await;
        let followed = settle(link, state, life, probe.as_ref(), window.as_ref(), end).await;
        state.finish(followed);
        (end, probe)
    }

    /// The one exit. Its order is the code's, not a convention: it reads the
    /// stop, then [`work`] lowers the window, then [`off`] drops `Pacing`,
    /// and takes the receipt only [`work`] gives.
    pub(super) async fn exit<W: WindowCalls>(
        state: &ProbeState,
        life: &Lifetime,
        paced: Paced,
        window: Option<&Snapped<W>>,
        end: End,
        reading: Option<Reading>,
    ) -> End {
        #[cfg(test)]
        state.see_exit(end);
        state.note_stop();
        let done = work(state, life, window).await;
        off(state, paced, done);
        state.record(end, reading);
        end
    }

    /// The exit's work is done: the receipt [`off`] takes.
    struct ExitWork(());

    /// The exit's work, before the pacer goes off (ruling C4, items 2 and
    /// 3): the window lowered toward the snapshot, never below what is in
    /// flight. A lowering that finds the association's lock held is tried
    /// again each tick, within [`LOWER_WAIT`], and a fired token ends the
    /// retries, so a session's end has still tried once. Any other answer
    /// ends the work: written, fast recovery (whose loss response owns the
    /// window), or gone. An end before the pacer's start has no window, and
    /// the work does nothing. No await holds the state's lock, and until
    /// [`off`] the pacer stays on at the cap it had, the train's or the seam's.
    async fn work<W: WindowCalls>(
        state: &ProbeState,
        life: &Lifetime,
        window: Option<&Snapped<W>>,
    ) -> ExitWork {
        if let Some(window) = window {
            let until = Instant::now() + LOWER_WAIT;
            loop {
                let answer = state.lower(window);
                let next = Instant::now() + TICK;
                if answer != Err(RestoreRefusal::Busy) || next > until || life.ended().is_some() {
                    state.note_exit_lowering(answer);
                    break;
                }
                tokio::select! {
                    biased;
                    _ = life.cancelled() => {
                        state.note_exit_lowering(answer);
                        break;
                    }
                    () = tokio::time::sleep_until(next) => {}
                }
            }
        }
        ExitWork(())
    }

    /// The pacer off: `Pacing` dropped, under the lock the seam takes, so
    /// the seam writes nothing to it after. A frame handed over while the
    /// pacer was on is released here, its cap gone: the window it meets is
    /// read here, under the same lock.
    fn off(state: &ProbeState, paced: Paced, _done: ExitWork) {
        let mut inner = state.lock();
        if inner.live.take().is_some() {
            inner.facts.unpaced_at = Some(Instant::now());
            if inner
                .handoff
                .is_some_and(|handoff| handoff.capped.is_some())
            {
                let cwnd = inner.meters.as_ref().map(|meters| meters.peek().cwnd);
                inner.facts.cwnd_at_handoff = cwnd;
            }
        }
        drop(paced);
        drop(inner);
    }
}

/// The train: the association's handles, `rc-probe`, the pair at its start,
/// the window's snapshot, then a step each tick until an end. It turns the
/// pacer on and steers it through `paced`, and never off: it answers its
/// end, and [`run`] takes every end to the exit. The probe channel goes out through `probe` and,
/// once the pacer is on, the snapshot and its handle through `window`, and
/// the tally with the meters it reads through `tallied`, for the stop's read.
async fn train<L: Link>(
    link: &L,
    state: &ProbeState,
    life: &Lifetime,
    paced: &mut one_exit::Paced,
    probe: &mut Option<L::Writer>,
    window: &mut Option<Snapped<L::Windows>>,
    tallied: &mut Option<(Tally, Arc<dyn Meters>)>,
) -> (End, Option<Reading>) {
    let asked = Instant::now();
    let Handles {
        meters,
        pacer,
        windows,
    } = loop {
        if let Some(end) = life.ended() {
            return (end, None);
        }
        if state.is_handed() {
            return (End::FirstFrameFirst, None);
        }
        if !link.alive() {
            return (End::Gone, None);
        }
        match link.handles() {
            Reach::Ready(handles) => break handles,
            Reach::Gone => return (End::Gone, None),
            Reach::NotYet if asked.elapsed() >= NO_ASSOCIATION => {
                return (End::NoAssociation, None);
            }
            Reach::NotYet => {}
        }
        tokio::select! {
            biased;
            end = life.cancelled() => return (end, None),
            () = state.handed_wait() => {}
            () = tokio::time::sleep(TICK) => {}
        }
    };
    let writer = tokio::select! {
        biased;
        end = life.cancelled() => return (end, None),
        () = state.handed_wait() => return (End::FirstFrameFirst, None),
        opened = link.open_probe() => match opened {
            Ok(writer) => &*probe.insert(writer),
            Err(Unopened::Gone) => return (End::Gone, None),
            Err(Unopened::Refused) => return (End::NoChannel, None),
        },
        () = tokio::time::sleep(NO_CHANNEL) => return (End::NoChannel, None),
    };
    // D31: the pair at the train's start, once `rc-probe` is open and before
    // the snapshot, within its bound. A read past it finds none: no change.
    let mut pairs = PairWatch::default();
    let at_start = tokio::select! {
        biased;
        end = life.cancelled() => return (end, None),
        () = state.handed_wait() => return (End::FirstFrameFirst, None),
        pair = link.pair() => pair,
        () = tokio::time::sleep(PAIR_READ) => None,
    };
    pairs.changed(at_start);
    // The window as the train finds it, once, before the pacer goes on and
    // before the train's size is read: nothing of the train's is sent yet.
    // The snapshot waits for the association's lock, so it races the token,
    // the hand-off and its bound, as every wait does.
    let snapshot = tokio::select! {
        biased;
        end = life.cancelled() => return (end, None),
        () = state.handed_wait() => return (End::FirstFrameFirst, None),
        snapped = windows.snapshot() => match snapped {
            Some(snapshot) => snapshot,
            None => return (End::Gone, None),
        },
        () = tokio::time::sleep(NO_SNAPSHOT) => return (End::NoSnapshot, None),
    };
    // 4b-5b: the acknowledgements, then the gauges, as each step reads them:
    // the peer's window counts once a SACK has said it.
    let acks_at_start = meters.acks();
    let start = meters.peek();
    state.note_snapshot(snapshot, start);
    let mut train = Train::new(meters.take().max_payload);
    state.note_train(&train);
    if !paced.on(state, &pacer, &meters) {
        return (End::FirstFrameFirst, None);
    }
    // The window goes out with the pacer on, and only then: a hand-off before
    // it released the first frame at once, with nothing of the train's sent,
    // so no lowering may follow it, and none is needed.
    *window = Some(Snapped {
        handle: windows,
        snapshot,
    });
    let message = Bytes::from(vec![0x7e; train.message_len()]);
    let msg = message.len() as u64;
    let t0 = Instant::now();
    let deadline = t0 + DEADLINE;
    let mut control = link.control();
    let tally = Tally::new(msg, control.is_some(), acks_at_start, &start);
    let (tally, meters) = tallied.insert((tally, meters));
    let mut wrote = false;
    loop {
        if state.is_handed() && state.written() == 0 {
            return (End::FirstFrameFirst, None);
        }
        // C2: `rc-probe`'s buffered amount, each read bounded (R10). Its slot
        // is held only by its close, where a write waits too and ends
        // `send_timeout` at the same bound: what is left of D38's 2.5 s.
        let buffered = tokio::select! {
            biased;
            end = life.cancelled() => return (end, None),
            read = writer.buffered() => read,
            () = tokio::time::sleep_until(deadline) => return (End::SendTimeout, None),
        };
        // 4b-10: while the train holds no control channel, each step asks the
        // session's slot again, an ask that never waits. The step that finds
        // one reads it, as every step after it does, and the yield's rule
        // starts there; a channel found and later dropped is not asked again.
        if control.is_none() {
            control = link.control();
            if control.is_some() {
                tally.found_control(t0.elapsed());
            }
        }
        // C3: control's, the channel upgraded for this read alone, within
        // the yield's own bound (C8): a read past it is a message stuck.
        let control_read = match control.as_ref().map(Weak::upgrade) {
            Some(Some(control)) => {
                let bound = YIELD_AFTER + tally.least.unwrap_or_default();
                tokio::select! {
                    biased;
                    end = life.cancelled() => return (end, None),
                    read = control.buffered() => Some(Ok(read)),
                    () = tokio::time::sleep(bound) => Some(Err(bound)),
                }
            }
            // No control channel, or the session dropped it: no read.
            _ => None,
        };
        // The hand-off, read before the gauges. One that comes after this
        // read is the next step's `ready`, and its cap holds over this step's.
        let ready = state.is_handed();
        // 4b-5b: the acknowledgements before the gauges: a window read after
        // a count above 0 is that SACK's or a later one's (`DeliveryClock::acks`).
        let acks = meters.acks();
        let gauges = meters.take();
        let delivery = meters.delivery();
        let at = t0.elapsed();
        let (own, own_gauges) = own_counts(state.written(), buffered as u64, &delivery, &gauges);
        tally.step(at, acks, &delivery, &own, &own_gauges);
        let stuck = control_read.is_some_and(|read| tally.control(at, read));
        state.note_tally(tally);
        let step = train.step(at, &own, &own_gauges, ready || stuck);
        state.note_train(&train);
        let n = match step {
            Step::Write(n) => n,
            Step::Stopped(reading) => {
                debug_assert_eq!(
                    reading.min_rtt, tally.least,
                    "the machine's least, mirrored"
                );
                // `yield` where the stuck message alone made the machine stop
                // `ready`: a stop of its own, or the hand-off's, is the stop's.
                let end = if stuck && !ready && reading.stop == Stop::Ready {
                    End::Yield
                } else {
                    End::Stopped(reading.stop)
                };
                // D31: the pair at the stop, within its bound. A new one ends
                // `path_changed`, and the reading stays on the line.
                let at_stop = tokio::select! {
                    biased;
                    end = life.cancelled() => return (end, None),
                    pair = link.pair() => pair,
                    () = tokio::time::sleep(PAIR_READ) => None,
                };
                let end = if pairs.changed(at_stop) {
                    End::PathChanged
                } else {
                    end
                };
                return (end, Some(reading));
            }
        };
        if let Some(pace) = train.pace() {
            paced.steer(state, pace);
        }
        for _ in 0..n / msg {
            if state.is_handed() {
                break;
            }
            if !wrote {
                state.note_first_write();
                // 4b-5b: the start of `acks`'s span.
                tally.first_write(meters.acks());
                wrote = true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            tokio::select! {
                biased;
                end = life.cancelled() => return (end, None),
                () = state.handed_wait() => break,
                sent = writer.send_within(&message, left) => match sent {
                    Ok(()) => state.note_written(msg),
                    Err(Unsent::Failed) => return (End::SendFailed, None),
                    Err(Unsent::Timeout) => return (End::SendTimeout, None),
                },
            }
        }
        if !state.is_handed() {
            tokio::select! {
                biased;
                end = life.cancelled() => return (end, None),
                () = state.handed_wait() => {}
                () = tokio::time::sleep(TICK) => {}
            }
        }
        if !link.alive() {
            return (End::Gone, None);
        }
    }
}

/// After the exit, the span: from the first write until `rc-probe`'s
/// buffered amount reads 0, every byte the train wrote acknowledged, or the
/// bound passes. Beside it, for the same ends, the restore loop
/// ([`follow`]); the task ends once both have, and either can outlive the
/// other. An end that took the channel or the session with it cuts the span
/// at once and runs no loop: it answers `None`, as an end before the first
/// write does.
async fn settle<L: Link>(
    link: &L,
    state: &ProbeState,
    life: &Lifetime,
    probe: Option<&L::Writer>,
    window: Option<&Snapped<L::Windows>>,
    end: End,
) -> Option<Followed> {
    let first = state.first_write()?;
    let drains = matches!(
        end,
        End::Stopped(_) | End::Yield | End::PathChanged | End::SendTimeout
    );
    let Some(probe) = probe.filter(|_| drains) else {
        state.close_span(SpanEnd::Cut);
        return None;
    };
    let span = async {
        let until = first + SPAN;
        let how = loop {
            if Instant::now() >= until {
                break SpanEnd::Bound;
            }
            let left = tokio::select! {
                biased;
                _ = life.cancelled() => break SpanEnd::Cut,
                left = probe.buffered() => left,
                () = tokio::time::sleep_until(until) => break SpanEnd::Bound,
            };
            if left == 0 {
                break SpanEnd::Drained;
            }
            if !link.alive() {
                break SpanEnd::Cut;
            }
            tokio::select! {
                biased;
                _ = life.cancelled() => break SpanEnd::Cut,
                () = tokio::time::sleep(TICK) => {}
            }
        };
        state.close_span(how);
    };
    let restore = async {
        match window {
            Some(window) => Some(follow(state, life, window).await),
            None => None,
        }
    };
    let ((), followed) = tokio::join!(span, restore);
    followed
}

/// The restore loop (D35, ruling C4): one try a tick from the exit
/// ([`ProbeState::restore`]), until the hand-off, [`RESTORE_FOR`] after the
/// stop (`gave_up`), a gone association, or the token (`gave_up`, with the
/// last refusal). After a restore it tries nothing more and waits for the
/// hand-off, on its notify, within the same bound: D31 puts the time from
/// the stop to the first frame on the line, and the frame often comes after
/// the restore. The span has no part in it: a drained span says nothing of
/// the other streams' bytes in flight.
async fn follow<W: WindowCalls>(
    state: &ProbeState,
    life: &Lifetime,
    window: &Snapped<W>,
) -> Followed {
    let until = state.stopped_at().unwrap_or_else(Instant::now) + RESTORE_FOR;
    loop {
        if life.ended().is_some() {
            return Followed::GaveUp;
        }
        if state.is_handed() {
            return Followed::Handed;
        }
        if Instant::now() >= until {
            return Followed::GaveUp;
        }
        match state.restore(window) {
            Tried::Restored => break,
            Tried::Handed => return Followed::Handed,
            Tried::Gone => return Followed::GaveUp,
            Tried::Refused => {}
        }
        let next = until.min(Instant::now() + TICK);
        tokio::select! {
            biased;
            _ = life.cancelled() => return Followed::GaveUp,
            () = state.handed_wait() => {}
            () = tokio::time::sleep_until(next) => {}
        }
    }
    tokio::select! {
        biased;
        _ = life.cancelled() => {}
        () = state.handed_wait() => {}
        () = tokio::time::sleep_until(until) => {}
    }
    Followed::Restored
}

/// C2's adapter (ruling 2): what the machine reads of `rc-probe`'s own bytes,
/// from the bytes the task wrote and the channel's buffered amount. The
/// acknowledged bytes are `written - buffered`: SCTP lowers a stream's
/// buffered amount by what each SACK newly acknowledged of it, gap blocks
/// included, as the clock counts the association's. The pending bytes are
/// the association's, at most `buffered`, since the probe's pending bytes
/// are buffered too. Every other gauge is the association's, the path's and
/// the cap's. With only the train writing, both equal the association's.
fn own_counts(
    written: u64,
    buffered: u64,
    delivery: &Delivery,
    gauges: &Gauges,
) -> (Delivery, Gauges) {
    let own = Delivery {
        acked_bytes: written.saturating_sub(buffered),
        ..*delivery
    };
    let gauges = Gauges {
        pending_bytes: gauges.pending_bytes.min(buffered),
        ..*gauges
    };
    (own, gauges)
}

/// What the train counts in a session beside the machine (4b-5), a step at
/// a time: the clock at the first step and the last, the probe's own
/// acknowledged bytes, the least round trip, the peer's least window, the
/// gaps between steps, and control's wait (C3). And what the
/// acknowledgements say (4b-5b): the SACKs from the first write to the stop,
/// the longest gap between two, and the peer's window only once a SACK has
/// said it.
#[derive(Debug)]
struct Tally {
    msg: u64,
    /// The association's acknowledged bytes at the first step, and at the
    /// last; the probe's own at the last (0 at the first: nothing written).
    clock_first: Option<u64>,
    clock_last: u64,
    own_last: u64,
    /// The machine's sample rule (`Train::step`), on the same inputs: a step
    /// that saw more than a message acknowledged takes the least
    /// acknowledgement delay. The machine's least round trip, mirrored: the
    /// stop's reading carries the same.
    last_acked: u64,
    least: Option<Duration>,
    /// The peer's least window over the steps, and its window at the start
    /// (4b-5b), each from a reading whose SACK count, read just before it,
    /// was above 0: one side of a new association holds 0 until its first
    /// SACK says the window. A 0 a SACK said counts.
    rwnd_min: Option<u32>,
    rwnd_start: Option<u32>,
    last_at: Option<Duration>,
    step_gap_max: Option<Duration>,
    /// 4b-5b: the acknowledgements at the first write, at the last read (a
    /// step's or the stop's), and at the step where the count last moved
    /// (the first write's to begin with); and the longest gap between two
    /// consecutive SACKs inside the span.
    acks_first: Option<Acks>,
    acks_last: Option<Acks>,
    acks_moved: Option<Acks>,
    ack_gap_max: Option<Duration>,
    /// C3's rule on control's buffered amount; `None` until the train holds
    /// a control channel, and when it first held it (4b-10): zero at its
    /// start, or when the step that found it asked.
    waits: Option<Waits>,
    control_found: Option<Duration>,
    /// The least as the step before this one left it: the least the rule
    /// held there (4b-7).
    least_before: Option<Duration>,
    /// The least the rule held at the step before the read that saw
    /// control's longest stand: each step takes a lower delay before the
    /// rule judges with it, so a stand that the step lowering the least
    /// declares is bounded by the least before (`Facts::control_wait_least`).
    wait_least: Option<Duration>,
}

impl Tally {
    /// `acks` and `start`: the acknowledgements, then the gauges, read with
    /// the snapshot.
    fn new(msg: u64, control: bool, acks: Acks, start: &Gauges) -> Self {
        Self {
            msg,
            clock_first: None,
            clock_last: 0,
            own_last: 0,
            last_acked: 0,
            least: None,
            rwnd_min: None,
            rwnd_start: (acks.count > 0).then_some(start.rwnd),
            last_at: None,
            step_gap_max: None,
            acks_first: None,
            acks_last: None,
            acks_moved: None,
            ack_gap_max: None,
            waits: control.then(Waits::default),
            control_found: control.then_some(Duration::ZERO),
            least_before: None,
            wait_least: None,
        }
    }

    /// The step that asked at `at` found control's channel (4b-10): the
    /// yield's rule starts there, with nothing read yet. Once a channel is
    /// held it is never found again.
    fn found_control(&mut self, at: Duration) {
        if self.waits.is_none() {
            self.waits = Some(Waits::default());
            self.control_found = Some(at);
        }
    }

    /// One step's reads at `at`: the acknowledgements, then the clock as
    /// read and what the adapter gave the machine.
    fn step(
        &mut self,
        at: Duration,
        acks: Acks,
        clock: &Delivery,
        own: &Delivery,
        gauges: &Gauges,
    ) {
        self.least_before = self.least;
        self.clock_first.get_or_insert(clock.acked_bytes);
        self.clock_last = clock.acked_bytes;
        self.own_last = own.acked_bytes;
        let step_acked = own.acked_bytes.saturating_sub(self.last_acked);
        if step_acked > self.msg
            && let Some(s) = gauges.ack_delay_min
        {
            self.least = Some(self.least.map_or(s, |least| least.min(s)));
        }
        if step_acked > 0 {
            self.last_acked = own.acked_bytes;
        }
        if acks.count > 0 {
            self.rwnd_min = Some(
                self.rwnd_min
                    .map_or(gauges.rwnd, |least| least.min(gauges.rwnd)),
            );
        }
        if let Some(last) = self.last_at {
            let gap = at.saturating_sub(last);
            self.step_gap_max = Some(self.step_gap_max.map_or(gap, |most| most.max(gap)));
        }
        self.last_at = Some(at);
        self.step_acks(acks);
    }

    /// The acknowledgements at the train's first write: the start of the
    /// span `acks` and `ack_gap_max` count.
    fn first_write(&mut self, acks: Acks) {
        if self.acks_first.is_none() {
            self.acks_first = Some(acks);
            self.acks_last = Some(acks);
            self.acks_moved = Some(acks);
        }
    }

    /// A step's acknowledgements, inside the span. Where the count moved
    /// since the step it last moved at, the gap is the last instant now less
    /// the last instant then, counted when that one's SACK came inside the
    /// span: exact where the count moved by one, and where it moved by more,
    /// an upper bound on the longest gap among those SACKs, high by at most
    /// the gap between the two steps' reads.
    fn step_acks(&mut self, acks: Acks) {
        let (Some(first), Some(moved)) = (self.acks_first, self.acks_moved) else {
            return;
        };
        self.acks_last = Some(acks);
        if acks.count <= moved.count {
            return;
        }
        if moved.count > first.count
            && let (Some(now), Some(then)) = (acks.last, moved.last)
        {
            let gap = now.saturating_duration_since(then);
            self.ack_gap_max = Some(self.ack_gap_max.map_or(gap, |most| most.max(gap)));
        }
        self.acks_moved = Some(acks);
    }

    /// The acknowledgements at the stop: the end of `acks`'s span. No gap is
    /// read here: the stop is not a step, and `step_gap_max` bounds only a
    /// gap read at one.
    fn stop(&mut self, acks: Acks) {
        if self.acks_first.is_some() {
            self.acks_last = Some(acks);
        }
    }

    /// The SACKs counted from the first write to the last read; `None`
    /// before the first write.
    fn acks(&self) -> Option<u64> {
        let first = self.acks_first?;
        let last = self.acks_last.unwrap_or(first);
        Some(last.count.saturating_sub(first.count))
    }

    /// Control's read at `at`: its buffered amount, or the bound it did not
    /// answer within. Whether a message is stuck. A read that saw a longer
    /// stand keeps the least of the step before it.
    fn control(&mut self, at: Duration, read: Result<usize, Duration>) -> bool {
        let (least, before) = (self.least, self.least_before);
        let Some(waits) = self.waits.as_mut() else {
            return false;
        };
        let most = waits.most;
        let stuck = waits.read(at, read, least);
        if waits.most != most {
            self.wait_least = before;
        }
        stuck
    }

    /// The bytes the association acknowledged from the first step to the
    /// last beside the probe's own: the session's other streams' (C2). A SACK
    /// handled between the step's two reads, the probe's buffered amount and
    /// then the clock, can only add to it.
    fn others_bytes(&self) -> Option<u64> {
        let first = self.clock_first?;
        Some(
            self.clock_last
                .saturating_sub(first)
                .saturating_sub(self.own_last),
        )
    }

    fn control_wait_max(&self) -> Option<Duration> {
        self.waits.as_ref().and_then(|waits| waits.most)
    }
}

/// C3's rule (ruling 3), on control's buffered amount, read at each step.
/// An amount that stood above 0 without falling for longer than
/// [`YIELD_AFTER`] and the least round trip is a message stuck, not one in
/// flight: the train yields. An amount that falls at least once a round trip
/// is a busy stream, and never yields. With no least round trip yet nothing
/// is stuck: a first window on a long path is in flight, not stuck.
#[derive(Debug, Default)]
struct Waits {
    /// The amount the last read gave.
    last: usize,
    /// Since when it has stood above 0 without falling: the read that saw it
    /// rise from 0, or fall and stay above 0.
    since: Option<Duration>,
    /// The longest it stood, at a read: the line's `control_wait_max_ms`.
    most: Option<Duration>,
}

impl Waits {
    /// One read at `at`: the amount, or the bound a read did not answer
    /// within (`Err`), which counts as a message stuck that long at least
    /// (C8's bound for `yield`). Whether a message is stuck.
    fn read(
        &mut self,
        at: Duration,
        read: Result<usize, Duration>,
        least: Option<Duration>,
    ) -> bool {
        let stood =
            |since: Option<Duration>| since.map_or(Duration::ZERO, |s| at.saturating_sub(s));
        let (stood, stuck) = match read {
            Ok(amount) => {
                self.since = match self.since {
                    _ if amount == 0 => None,
                    Some(since) if amount >= self.last => Some(since),
                    _ => Some(at),
                };
                self.last = amount;
                let stood = stood(self.since);
                (
                    stood,
                    least.is_some_and(|least| stood > YIELD_AFTER + least),
                )
            }
            Err(bound) => (stood(self.since).max(bound), true),
        };
        self.most = Some(self.most.map_or(stood, |most| most.max(stood)));
        stuck
    }
}

/// The train's line (FR-148 P0 4b-4; C11, as the rulings amend it): under
/// `open`, at INFO, ran or skipped, the names and their order pinned by a
/// test. The entry points write their skip lines ([`skip`], 4b-7), and 4b-8's
/// leader its own: a skip line at its start, or the train's once the task has ended.
pub const TRAIN_LINE: &str = "path train (FR-148 P0, 4b)";

/// The line's `provenance`: the train's reading is a provenance of its own,
/// and never becomes the floor (D39).
const PROVENANCE: &str = "probe";

/// How the session reached its entry point: the line's `entry` (C8, C9).
/// [`Entry`] carries it to the leader pump.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// At the session's open: its first join as a follower, or a leader's
    /// pump.
    Open,
    /// A follower that spilled from its shared pipeline into a pump of its
    /// own.
    Spilled,
    /// A follower whose shared pipeline closed, re-dispatched: into a pump of
    /// its own, or a join of the new owner's pipeline.
    Redispatch,
}

impl EntryKind {
    pub fn word(self) -> &'static str {
        match self {
            EntryKind::Open => "open",
            EntryKind::Spilled => "spilled",
            EntryKind::Redispatch => "redispatch",
        }
    }
}

/// What the caller knows of the session for its line: the entry points'
/// [`skip`] (4b-7) and 4b-8's leader fill it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LineContext {
    pub session_id: bson::oid::ObjectId,
    pub pump: crate::media_delivery::Pump,
    pub entry: EntryKind,
    /// The carrier of the session's selected pair, as the pick reads it.
    pub carrier: crate::media_deadline::CarrierClass,
    /// The in-flight budget's switch, as the caller read it (C6).
    pub budget: crate::media_inflight::Mode,
    /// The deadline lane's switch, as the caller read it (C7).
    pub lane: crate::media_deadline::Mode,
}

/// Why the train did not run: the skip line's `why` (C9, D40).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// A shared pipeline took the session, which has no pump of its own (the
    /// FFmpeg wrapper's line, 4b-7).
    Follower,
    /// The VP9-444 pump, whose libvpx opens too fast for a train (D36; its
    /// wrapper's line, 4b-7).
    Vp9444,
    /// A pump a spill entered, not the session's open (D40; the leader's,
    /// 4b-8).
    Spilled,
    /// A pump an owner's re-dispatch entered (Q11; the leader's).
    Redispatch,
    /// The legacy stats path, where the first frame's signal never fires (D40,
    /// Q20; the leader's).
    StatsPath,
    /// The mesh relay carrier (D40, O8; the leader's).
    MeshRelay,
    /// A carrier the pick cannot read, which may be the mesh relay (Q10; the
    /// leader's).
    CarrierUnknown,
    /// The in-flight budget acts on the session: `on`, on a relay (Q6; the
    /// leader's).
    BudgetOn,
    /// The deadline lane is `on` (Q7; the leader's).
    DeadlineOn,
    /// `path_model` is `off`, which forces the probe off (Q8; the leader's).
    PathModelOff,
    /// The task ended before the train's first write: its end's word
    /// ([`TrainLine::of`]).
    Ended(End),
}

impl Why {
    pub fn word(self) -> &'static str {
        match self {
            Why::Follower => "follower",
            Why::Vp9444 => "vp9_444",
            Why::Spilled => "spilled",
            Why::Redispatch => "redispatch",
            Why::StatsPath => "stats_path",
            Why::MeshRelay => "mesh_relay",
            Why::CarrierUnknown => "carrier_unknown",
            Why::BudgetOn => "budget_on",
            Why::DeadlineOn => "deadline_on",
            Why::PathModelOff => "path_model_off",
            Why::Ended(end) => end.as_str(),
        }
    }
}

/// The train's line, a value: the session's context and the line's form,
/// built by [`TrainLine::of`] or [`TrainLine::skipped`] and written by
/// [`emit_train`]. Every word on it comes from an enum's own, and every other
/// value is a number: no field can carry an address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrainLine {
    pub ctx: LineContext,
    pub form: Form,
}

/// The train ran, or it was skipped and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Form {
    Skipped(Why),
    Ran(Box<Ran>),
}

/// The ran line's fields, as the task recorded them, in the line's order.
/// A field of the machine's reading is `None` at an end that has no stop,
/// and a fact the task never reached stays `None`. 4b-5 fills `rwnd_min`,
/// `others_bytes`, `control_wait_max` and `step_gap_max`. 4b-5b fills `acks`
/// and `ack_gap_max` from the clock's count of the SACKs and the instant of
/// the last (`DeliveryClock::acks`), and reads `rwnd_start` and `rwnd_min`
/// only once a SACK has said the peer's window. 4b-10 adds what judges the
/// yield and places the span: `control_wait_least`, `control_found` and
/// `first_write_ago`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ran {
    pub end: End,
    pub stop: Option<Stop>,
    pub low_bps: Option<u64>,
    pub high_bps: Option<u64>,
    pub floor_only: Option<bool>,
    pub unit: Option<Unit>,
    /// O10's classifier on the gauges read with the snapshot, before the
    /// train's first write.
    pub open_path: crate::media_delivery::OpenedBy,
    /// The snapshot's slow start threshold.
    pub ssthresh_at_start: Option<u32>,
    /// The peer's window, read with the snapshot; and its least over the
    /// train's steps (4b-5). Each takes a reading only when the SACK count
    /// read just before it was above 0, so `None` while no SACK had said
    /// the window (4b-5b); a 0 a SACK said counts.
    pub rwnd_start: Option<u32>,
    pub rwnd_min: Option<u32>,
    pub min_rtt: Option<Duration>,
    pub rounds: Option<u32>,
    pub duration: Option<Duration>,
    pub message_len: Option<usize>,
    /// The bytes of payload the task wrote ([`ProbeState::written`]), never
    /// the reading's `written_bytes`, which counts what the train asked for.
    pub written: u64,
    /// The SCTP packets that carry `written`, by the reading's formula.
    pub wire_bytes: Option<u64>,
    pub fast_retransmits: Option<u64>,
    pub t3_expiries: Option<u64>,
    pub trials: Option<Trials>,
    pub inflight_at_stop: Option<u64>,
    pub pending_at_stop: Option<u64>,
    pub losses_after_stop: Option<(u64, u64)>,
    pub cwnd_at_handoff: Option<u32>,
    pub reset: Option<Reset>,
    pub reset_refusal: Option<RestoreRefusal>,
    pub first_frame_after: Option<Offset>,
    /// 4b-5's: what the association acknowledged of the session's other
    /// streams over the train (C2), and the longest a control message waited
    /// (C3).
    pub others_bytes: Option<u64>,
    pub control_wait_max: Option<Duration>,
    /// 4b-10's: the least the yield rule held at the step before the one
    /// that read `control_wait_max` (`Facts::control_wait_least`), `None`
    /// where that stand was read before any SACK had set a least; and when
    /// the train first held the control channel (`Facts::control_found`).
    pub control_wait_least: Option<Duration>,
    pub control_found: Option<Duration>,
    /// The SACKs the association accepted from the train's first write to
    /// its stop, and the longest gap between two consecutive ones inside
    /// that span, read at the steps (4b-5b): exact where the count moved by
    /// one between two steps, and where it moved by more an upper bound,
    /// high by at most the gap between those steps, which `step_gap_max`
    /// bounds; `None` below two. And 4b-5's longest gap between two steps
    /// (C12).
    pub acks: Option<u64>,
    pub ack_gap_max: Option<Duration>,
    pub step_gap_max: Option<Duration>,
    pub span: Option<Duration>,
    /// 4b-10's: how long before the line was built, which is its write, the
    /// train's first write was. With the line's own time it places the span.
    pub first_write_ago: Option<Duration>,
}

impl TrainLine {
    /// A skip line: the wrappers' (4b-7) and the leader's (4b-8).
    pub fn skipped(ctx: LineContext, why: Why) -> Self {
        Self {
            ctx,
            form: Form::Skipped(why),
        }
    }

    /// The line a task's state gives once [`run`] has returned: a skip line
    /// for an end before the train's first write, its `why` that end, and a
    /// ran line otherwise. `None` while the task has no outcome, a caller's
    /// error: the caller writes nothing. The outcome is recorded at the exit,
    /// before the span and the restore loop end, so a call between the two
    /// reads no `reset` and no span yet. `first_write_ago` is read here, so
    /// the caller writes the line it builds at once, as the task does.
    pub fn of(ctx: LineContext, state: &ProbeState) -> Option<Self> {
        let written = state.written();
        let inner = state.lock();
        let end = inner.outcome?;
        let Some(first_write) = inner.first_write else {
            return Some(Self::skipped(ctx, Why::Ended(end)));
        };
        let facts = inner.facts;
        let reading = inner.reading.as_ref();
        let at_stop = facts.stop.and_then(|stop| stop.gauges);
        let message_len = facts.message_len;
        let ran = Ran {
            end,
            stop: reading.map(|r| r.stop),
            low_bps: reading.map(|r| r.low_bps),
            high_bps: reading.and_then(|r| r.high_bps),
            floor_only: reading.map(|r| r.floor_only),
            unit: reading.map(|r| r.unit),
            open_path: crate::media_delivery::OpenedBy::of(facts.start.as_ref()),
            ssthresh_at_start: facts.snapshot.map(|window| window.ssthresh),
            rwnd_start: facts.rwnd_start,
            rwnd_min: facts.rwnd_min,
            min_rtt: reading.and_then(|r| r.min_rtt),
            rounds: reading.map(|r| r.rounds),
            duration: reading.map(|r| r.duration),
            message_len,
            written,
            wire_bytes: message_len.map(|len| {
                let len = u64::try_from(len).unwrap_or(u64::MAX);
                crate::media_train::wire_bytes(written, len)
            }),
            fast_retransmits: reading.map(|r| r.fast_retransmits),
            t3_expiries: reading.map(|r| r.t3_expiries),
            trials: facts.trials,
            inflight_at_stop: at_stop.map(|gauges| gauges.inflight_bytes),
            pending_at_stop: at_stop.map(|gauges| gauges.pending_bytes),
            losses_after_stop: facts.losses_after_stop,
            cwnd_at_handoff: facts.cwnd_at_handoff,
            reset: facts.reset,
            reset_refusal: facts.reset_refusal,
            first_frame_after: facts.first_frame_after,
            others_bytes: facts.others_bytes,
            control_wait_max: facts.control_wait_max,
            control_wait_least: facts.control_wait_least,
            control_found: facts.control_found,
            acks: facts.acks,
            ack_gap_max: facts.ack_gap_max,
            step_gap_max: facts.step_gap_max,
            span: facts.span,
            first_write_ago: Some(Instant::now().saturating_duration_since(first_write)),
        };
        Some(Self {
            ctx,
            form: Form::Ran(Box::new(ran)),
        })
    }
}

/// Writes the train's line at INFO: the skip form, or the ran form with every
/// field of [`Ran`] in its order, durations in whole milliseconds rounded
/// down, `none` for a field with no value. [`skip`] calls it at the entry
/// points (4b-7); [`start`] at the leader's skips, and its task once [`run`] has returned (4b-8).
pub fn emit_train(line: &TrainLine) {
    let ctx = &line.ctx;
    let session_id = ctx.session_id;
    match &line.form {
        Form::Skipped(why) => tracing::info!(
            %session_id,
            pump = %ctx.pump.word(),
            entry = %ctx.entry.word(),
            ran = false,
            why = %why.word(),
            carrier = %ctx.carrier.word(),
            budget = %ctx.budget.word(),
            lane = %ctx.lane.word(),
            "{TRAIN_LINE}"
        ),
        Form::Ran(train) => tracing::info!(
            %session_id,
            pump = %ctx.pump.word(),
            entry = %ctx.entry.word(),
            ran = true,
            end = %train.end.as_str(),
            stop = %OrNone(train.stop.map(Stop::as_str)),
            low_bps = %OrNone(train.low_bps),
            high_bps = %OrNone(train.high_bps),
            floor_only = %OrNone(train.floor_only),
            unit = %OrNone(train.unit.map(Unit::word)),
            provenance = %PROVENANCE,
            carrier = %ctx.carrier.word(),
            open_path = %train.open_path.word(),
            ssthresh_at_start = %OrNone(train.ssthresh_at_start),
            rwnd_start = %OrNone(train.rwnd_start),
            rwnd_min = %OrNone(train.rwnd_min),
            min_rtt_ms = %OrNone(train.min_rtt.map(whole_ms)),
            rounds = %OrNone(train.rounds),
            duration_ms = %OrNone(train.duration.map(whole_ms)),
            message_len = %OrNone(train.message_len),
            written = train.written,
            wire_bytes = %OrNone(train.wire_bytes),
            fast_retransmits = %OrNone(train.fast_retransmits),
            t3_expiries = %OrNone(train.t3_expiries),
            trials = %OrNone(train.trials.map(trial_counts)),
            inflight_at_stop = %OrNone(train.inflight_at_stop),
            pending_at_stop = %OrNone(train.pending_at_stop),
            losses_after_stop = %OrNone(train.losses_after_stop.map(|(f, t)| Counts([f, t]))),
            cwnd_at_handoff = %OrNone(train.cwnd_at_handoff),
            reset = %OrNone(train.reset.map(Reset::as_str)),
            reset_refusal = %OrNone(train.reset_refusal.as_ref().map(RestoreRefusal::as_str)),
            first_frame_after_ms = %OrNone(train.first_frame_after.map(signed_ms)),
            others_bytes = %OrNone(train.others_bytes),
            control_wait_max_ms = %OrNone(train.control_wait_max.map(whole_ms)),
            control_wait_least_ms = %OrNone(train.control_wait_least.map(whole_ms)),
            control_found_ms = %OrNone(train.control_found.map(whole_ms)),
            budget = %ctx.budget.word(),
            lane = %ctx.lane.word(),
            acks = %OrNone(train.acks),
            ack_gap_max_ms = %OrNone(train.ack_gap_max.map(whole_ms)),
            step_gap_max_ms = %OrNone(train.step_gap_max.map(whole_ms)),
            span_ms = %OrNone(train.span.map(whole_ms)),
            first_write_ago_ms = %OrNone(train.first_write_ago.map(whole_ms)),
            "{TRAIN_LINE}"
        ),
    }
}

/// A field's value, or `none`.
struct OrNone<T>(Option<T>);

impl<T: std::fmt::Display> std::fmt::Display for OrNone<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.0 {
            Some(value) => value.fmt(f),
            None => f.write_str("none"),
        }
    }
}

/// Counts in parentheses, a comma between two and no space: `(1,0,2)`.
struct Counts<const N: usize>([u64; N]);

impl<const N: usize> std::fmt::Display for Counts<N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("(")?;
        for (i, n) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(",")?;
            }
            write!(f, "{n}")?;
        }
        f.write_str(")")
    }
}

/// `(engaged,confirmed,lifted,claimed,refuted,long,grown)`.
fn trial_counts(trials: Trials) -> Counts<7> {
    let Trials {
        engaged,
        confirmed,
        lifted,
        claimed,
        refuted,
        long,
        grown,
    } = trials;
    Counts([engaged, confirmed, lifted, claimed, refuted, long, grown].map(u64::from))
}

/// Whole milliseconds, rounded down.
fn whole_ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// The first frame against the stop: after it positive, before it negative,
/// its size in whole milliseconds rounded down, so a frame less than a
/// millisecond before the stop reads 0.
fn signed_ms(offset: Offset) -> i64 {
    let (size, sign) = match offset {
        Offset::After(size) => (size, 1),
        Offset::Before(size) => (size, -1),
    };
    sign * i64::try_from(size.as_millis()).unwrap_or(i64::MAX)
}

/// The probe ladder's switch (D37, D94): `ROOMLERD_PATH_PROBE`, or the config
/// key `path_probe`. `off`, the default, creates no channel, no task and no
/// line. Under `open` each session entry point that runs no train writes its
/// skip line ([`skip`], 4b-7), and 4b-8's leader pump runs the train. FR-148
/// P3-3: `session` includes `open`, and the probe task goes on after the
/// first frame on both data-channel pumps (`media_probe::session`): probes
/// fill the shadow model's bracket, and nothing reads it. Its kill value is
/// `open`. `follow` joins the ladder with P3-4, its first reader.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Off,
    Open,
    Session,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Open => "open",
            Mode::Session => "session",
        }
    }

    /// FR-148 P3-3 — probes run in a session after its open: `session`.
    pub fn probes(self) -> bool {
        self == Mode::Session
    }

    /// The switch as a pump runs it, beside the path model's (ruling Q8):
    /// `PATH_MODEL=off`, P0's kill switch, forces it `off`; `shadow` and `on`
    /// leave it as it was set, so neither turns it on (D37).
    pub fn beside(self, path_model: crate::media_delivery::Mode) -> Self {
        match path_model {
            crate::media_delivery::Mode::Off => Mode::Off,
            crate::media_delivery::Mode::Shadow | crate::media_delivery::Mode::On => self,
        }
    }
}

/// The switch, read once per data-channel pump, beside `ROOMLERD_PATH_MODEL`'s
/// read (`media_delivery::DeliverySampler::from_env`), and at each entry point
/// that writes a skip line ([`skip`]). A set variable wins over the config key
/// `path_probe`.
pub fn mode() -> Mode {
    mode_of(tunnel_core::env::node_env("PATH_PROBE").as_deref())
}

/// `open` and `session` as written; unset or any other value is `off`:
/// `OPEN`, D37's retired `train`, and any word a later build adds to the
/// probe ladder (R25), `follow` among them until P3-4 reads it. An agent
/// before P3-3 reads `session` as `off` the same way.
pub fn mode_of(value: Option<&str>) -> Mode {
    match value {
        Some("open") => Mode::Open,
        Some("session") => Mode::Session,
        _ => Mode::Off,
    }
}

/// How a session reached its pump (C8): what the FFmpeg wrapper hands the
/// leader pump ([`start`], 4b-8). The task's token is a child of `session_end`
/// ([`Lifetime::new`]), and the leader skips the train for a spilled or a
/// re-dispatched entry and for a session on the legacy stats path.
#[derive(Debug, Clone)]
pub struct Entry {
    /// The session's end: its stop, close or drop.
    pub session_end: CancellationToken,
    pub session_id: bson::oid::ObjectId,
    pub kind: EntryKind,
    /// The session's stats path (FR-135 R0, `MediaPath::Stats`): `true` on
    /// the new one, the only path whose first-frame signal fires (D40,
    /// ruling Q20).
    pub stats_new: bool,
}

/// An entry point's skip line (C9): the one call an entry point makes where
/// it knows the session runs no train. Under `off` it writes nothing and
/// reads nothing more. Under `open` it writes one `path train` line,
/// `ran=false`, its `why` the reason, with the two switches as the entry
/// point reads them (the in-flight budget's and the deadline lane's) and
/// `carrier=unknown`: a wrapper reads no carrier (4b-8's leader does). The
/// FFmpeg wrapper calls it at each join as a follower (`follower`), and the
/// VP9-444 wrapper once, at the session's open (`vp9_444`).
pub fn skip(
    session_id: bson::oid::ObjectId,
    pump: crate::media_delivery::Pump,
    entry: EntryKind,
    why: Why,
) {
    skip_under(mode(), session_id, pump, entry, why);
}

/// [`skip`] under a switch already read.
fn skip_under(
    mode: Mode,
    session_id: bson::oid::ObjectId,
    pump: crate::media_delivery::Pump,
    entry: EntryKind,
    why: Why,
) {
    if mode == Mode::Off {
        return;
    }
    let ctx = LineContext {
        session_id,
        pump,
        entry,
        carrier: crate::media_deadline::CarrierClass::Unknown,
        budget: crate::media_inflight::mode(),
        lane: crate::media_deadline::mode(),
    };
    emit_train(&TrainLine::skipped(ctx, why));
}

/// FR-148 P0 (4b-8, C9) — the leader pump's one call, after the lanes' read
/// and before capture's open (R3): the train beside the session's open, or
/// the leader's skip line. Under `off` it returns before anything else: no
/// read of the connection or of the control slot, no line, no channel and no
/// task (D37, R23). Under `open`:
/// - `PATH_MODEL=off`, which forces the probe off (ruling Q8), writes the
///   skip line `path_model_off` and reads no carrier;
/// - otherwise the selected pair's carrier is read once
///   (`media_deadline::class_now`), and the first skip `leader_skip` finds
///   writes its line, with that carrier and the two switches as this pump
///   read them (the in-flight budget's and the deadline lane's);
/// - where none holds, the train starts: the session's control slot handed
///   over as a `Weak` ([`PeerLink::with_control_slot`]), which the task
///   reads at the train's start and at each step until it holds a channel
///   (4b-10); the task under the session's end and a guard the pump
///   holds (C8, [`Lifetime`]); and its state handed to the sampler
///   ([`DeliverySampler::hold_probe`]), whose seam hands the first frame
///   over (`on_media_write`). The task writes the train's line once [`run`]
///   has returned (D72, D74).
///
/// It waits only for the carrier's read: the control slot is not read here.
///
/// [`DeliverySampler::hold_probe`]: crate::media_delivery::DeliverySampler::hold_probe
pub async fn start(
    entry: Entry,
    pc: &Arc<RTCPeerConnection>,
    control: &Arc<ControlSlot>,
    sampler: &mut crate::media_delivery::DeliverySampler,
    constrained: bool,
) -> Probe {
    if sampler.path_probe_as_read() == Mode::Off {
        return Probe::default();
    }
    let (budget, lane) = (sampler.budget_switch(), sampler.deadline().mode());
    let context = |carrier| LineContext {
        session_id: entry.session_id,
        pump: crate::media_delivery::Pump::FfmpegDc,
        entry: entry.kind,
        carrier,
        budget,
        lane,
    };
    if sampler.path_probe() == Mode::Off {
        let unread = crate::media_deadline::CarrierClass::Unknown;
        emit_train(&TrainLine::skipped(context(unread), Why::PathModelOff));
        return Probe::default();
    }
    let (carrier, _) = crate::media_deadline::class_now(pc).await;
    let ctx = context(carrier);
    let session = sampler.path_probe() == Mode::Session;
    let train = match leader_skip(&ctx, entry.stats_new, constrained) {
        // FR-148 P3-3 — the budget acting on a relay skips the train, as on
        // master, and no probe after it: the span lends the budget its
        // target (D94), so a session probe runs there.
        Some(Why::BudgetOn) if session => {
            emit_train(&TrainLine::skipped(ctx, Why::BudgetOn));
            false
        }
        Some(why) => {
            emit_train(&TrainLine::skipped(ctx, why));
            return Probe::default();
        }
        None => true,
    };
    let link = PeerLink::new(pc).with_control_slot(control);
    let state = Arc::new(ProbeState::default());
    let (life, guard) = Lifetime::new(&entry.session_end);
    tokio::spawn(train_then_line(
        link,
        Arc::clone(&state),
        life,
        ctx,
        train,
        session,
    ));
    sampler.hold_probe(Arc::clone(&state));
    Probe {
        state: Some(state),
        _ends_with_the_pump: Some(guard),
    }
}

/// The leader's skip (C9), from what [`start`] read, first to last: the
/// entry (`spilled`, `redispatch`: D40, ruling Q11), the stats path
/// (`stats_path`: D40, Q20), the deadline lane `on` on any carrier
/// (`deadline_on`: Q7), the in-flight budget acting, `on` on a relay
/// (`budget_on`: Q6; `constrained` is the pump's read, the one the budget
/// acts on), then the carrier: the mesh relay (`mesh_relay`: D40, O8), or
/// one the pick cannot read, which may be it (`carrier_unknown`: Q10).
/// `None`: the train runs.
fn leader_skip(ctx: &LineContext, stats_new: bool, constrained: bool) -> Option<Why> {
    use crate::media_deadline::CarrierClass;
    match ctx.entry {
        EntryKind::Spilled => return Some(Why::Spilled),
        EntryKind::Redispatch => return Some(Why::Redispatch),
        EntryKind::Open => {}
    }
    if !stats_new {
        return Some(Why::StatsPath);
    }
    if ctx.lane == crate::media_deadline::Mode::On {
        return Some(Why::DeadlineOn);
    }
    if ctx.budget == crate::media_inflight::Mode::On && constrained {
        return Some(Why::BudgetOn);
    }
    match ctx.carrier {
        CarrierClass::MeshRelay => Some(Why::MeshRelay),
        CarrierClass::Unknown => Some(Why::CarrierUnknown),
        CarrierClass::Direct
        | CarrierClass::TurnUdp
        | CarrierClass::TurnTcp
        | CarrierClass::TurnTls
        | CarrierClass::MeshDirect => None,
    }
}

/// The task [`start`] spawns: the train beside the session, then its line,
/// once [`run`] has returned (D72): the skip line of an end before the first
/// write, the ran line otherwise. The line is built and written with no wait
/// between, so its `first_write_ago_ms` runs to its own write (4b-10).
///
/// FR-148 P3-3 — under `session` the task goes on as the session's probe
/// task ([`session::run`]) on the train's `rc-probe`, and with no train
/// where the budget acting on a relay skipped it (`train` false).
async fn train_then_line<L: Link>(
    link: L,
    state: Arc<ProbeState>,
    life: Lifetime,
    ctx: LineContext,
    train: bool,
    session: bool,
) {
    let mut writer = None;
    if train {
        let (_, kept) = one_exit::run_keeping(&link, &state, &life).await;
        if let Some(line) = TrainLine::of(ctx, &state) {
            emit_train(&line);
        }
        writer = kept;
    }
    if session && life.ended().is_none() {
        session::run(&link, &state, &life, &ctx, writer).await;
    }
}

/// FR-148 P3-3 (D36) — the VP9-444 pump's one call, after its sampler: the
/// session's probe task with no train, under `session` only. It opens
/// `rc-probe` at its first probe. Under `off` and `open` it returns at once
/// and reads nothing (the wrapper's `vp9_444` skip line stands); under
/// `session` a leader's skip but `budget_on` writes the probe's own skip
/// line (`path probe`, `ran=false`, its `why` the train's word) and starts
/// nothing. The task ends with the pump: the guard in the answer is its only
/// end.
pub async fn start_session(
    session_id: bson::oid::ObjectId,
    pc: &Arc<RTCPeerConnection>,
    control: &Arc<ControlSlot>,
    sampler: &mut crate::media_delivery::DeliverySampler,
) -> Probe {
    if sampler.path_probe() != Mode::Session {
        return Probe::default();
    }
    let (carrier, _) = crate::media_deadline::class_now(pc).await;
    let ctx = LineContext {
        session_id,
        pump: crate::media_delivery::Pump::Vp9444Dc,
        entry: EntryKind::Open,
        carrier,
        budget: sampler.budget_switch(),
        lane: sampler.deadline().mode(),
    };
    match leader_skip(&ctx, true, false) {
        None | Some(Why::BudgetOn) => {}
        Some(why) => {
            session::emit(&session::ProbeLine {
                session_id,
                pump: ctx.pump,
                wants: session::WantSet::default(),
                interval: session::INTERVAL_MIN,
                form: session::LineForm::Skipped(session::Why::Entry(why.word())),
            });
            return Probe::default();
        }
    }
    let link = PeerLink::new(pc).with_control_slot(control);
    let state = Arc::new(ProbeState::default());
    let (life, guard) = Lifetime::new(&CancellationToken::new());
    tokio::spawn(train_then_line(
        link,
        Arc::clone(&state),
        life,
        ctx,
        false,
        true,
    ));
    sampler.hold_probe(Arc::clone(&state));
    Probe {
        state: Some(state),
        _ends_with_the_pump: Some(guard),
    }
}

/// FR-148 P0 (4b-8) — what the leader pump holds of its train, from
/// [`start`] to its own end: the train's state, which the opener reads
/// ([`opener_measured`]), and the guard whose drop ends the task with the
/// pump (C8, [`Lifetime`]): a pump that returns, is aborted or panics ends
/// it `pump_ended`. Empty where no train started: under `off`, and after a
/// skip line.
#[derive(Default)]
pub struct Probe {
    state: Option<Arc<ProbeState>>,
    _ends_with_the_pump: Option<DropGuard>,
}

impl Probe {
    /// The train's state, where this pump started one.
    pub fn state(&self) -> Option<&Arc<ProbeState>> {
        self.state.as_ref()
    }

    /// The opener's write through the train (D35, ruling C5): `write` runs
    /// unless the train met the first frame ([`ProbeState::overlapped`], one
    /// read that never waits). Where it met it, nothing is written and the
    /// answer is the opener line's `opener_skipped` ([`OPENER_SKIPPED`]).
    /// With no train it writes, and answers `None`.
    fn opener(&self, write: impl FnOnce()) -> Option<&'static str> {
        if self.state.as_deref().is_some_and(ProbeState::overlapped) {
            return Some(OPENER_SKIPPED);
        }
        write();
        None
    }
}

/// The FR-35 opener line's `opener_skipped` where the train met the first
/// frame and the opener wrote nothing (D35).
pub const OPENER_SKIPPED: &str = "train";

/// FR-148 P0 (4b-8, D35, D86) — the FR-35 opener's write to the rate memory,
/// at its grace's end, through the train: skipped where the train met the
/// first frame, with [`OPENER_SKIPPED`] for the opener line's field; written
/// as before otherwise, and wherever no train ran. It reads what the task has
/// recorded and never waits: a reset the task has not written yet, its span
/// still open, reads as none ([`ProbeState::overlapped`]).
pub fn opener_measured(
    probe: &Probe,
    memory: &crate::media_pair_memory::PumpMemory,
    bps: u32,
) -> Option<&'static str> {
    probe.opener(|| memory.opener_measured(bps))
}

/// The line's cells (4b-4): its names and their order, the skip form, what
/// a value can be, and one formula for `wire_bytes`. The cell that reads a
/// task's state is in `tests`, beside the stand-in it needs.
#[cfg(test)]
mod line_tests {
    use bson::oid::ObjectId;

    use super::*;
    use crate::media_deadline::{self, CarrierClass};
    use crate::media_delivery::{OpenedBy, Pump};
    use crate::media_inflight;

    pub(super) fn ctx() -> LineContext {
        LineContext {
            session_id: ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap(),
            pump: Pump::FfmpegDc,
            entry: EntryKind::Open,
            carrier: CarrierClass::TurnUdp,
            budget: media_inflight::Mode::Shadow,
            lane: media_deadline::Mode::Off,
        }
    }

    /// What `f` logs, as the daemon's log file writes it (`roomler_node_core::
    /// logging::init`'s file layer: time, level, message, fields; no target).
    pub(super) fn logged(f: impl FnOnce()) -> String {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .finish();
        roomler_log_capture::with_default(subscriber, f);
        log.text()
    }

    /// What `f` logs on its own thread while it is polled, as the daemon's
    /// log file writes it. A task it spawns logs to nobody.
    pub(super) async fn logged_async<F: Future>(f: F) -> (F::Output, String) {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .finish();
        let out = roomler_log_capture::with_default_async(subscriber, f).await;
        (out, log.text())
    }

    /// The one line `line` writes, at INFO.
    pub(super) fn one(line: &TrainLine) -> String {
        let out = logged(|| emit_train(line));
        assert_eq!(out.lines().count(), 1, "one line: {out:?}");
        assert!(out.contains(" INFO "), "at INFO: {out:?}");
        out
    }

    /// A line's fields after its name, each `name=value`, in order.
    pub(super) fn fields(line: &str) -> Vec<(String, String)> {
        let (_, rest) = line
            .split_once(TRAIN_LINE)
            .unwrap_or_else(|| panic!("not the train's line: {line:?}"));
        rest.split_whitespace()
            .map(|field| match field.split_once('=') {
                Some((name, value)) => (name.to_owned(), value.to_owned()),
                None => panic!("{field:?} is no name=value in {line:?}"),
            })
            .collect()
    }

    /// The ran line's names, in their order.
    const NAMES: [&str; 43] = [
        "session_id",
        "pump",
        "entry",
        "ran",
        "end",
        "stop",
        "low_bps",
        "high_bps",
        "floor_only",
        "unit",
        "provenance",
        "carrier",
        "open_path",
        "ssthresh_at_start",
        "rwnd_start",
        "rwnd_min",
        "min_rtt_ms",
        "rounds",
        "duration_ms",
        "message_len",
        "written",
        "wire_bytes",
        "fast_retransmits",
        "t3_expiries",
        "trials",
        "inflight_at_stop",
        "pending_at_stop",
        "losses_after_stop",
        "cwnd_at_handoff",
        "reset",
        "reset_refusal",
        "first_frame_after_ms",
        "others_bytes",
        "control_wait_max_ms",
        "control_wait_least_ms",
        "control_found_ms",
        "budget",
        "lane",
        "acks",
        "ack_gap_max_ms",
        "step_gap_max_ms",
        "span_ms",
        "first_write_ago_ms",
    ];

    /// The ten skip words (C9), each with its `Why`.
    pub(super) const SKIPS: [(Why, &str); 10] = [
        (Why::Follower, "follower"),
        (Why::Vp9444, "vp9_444"),
        (Why::Spilled, "spilled"),
        (Why::Redispatch, "redispatch"),
        (Why::StatsPath, "stats_path"),
        (Why::MeshRelay, "mesh_relay"),
        (Why::CarrierUnknown, "carrier_unknown"),
        (Why::BudgetOn, "budget_on"),
        (Why::DeadlineOn, "deadline_on"),
        (Why::PathModelOff, "path_model_off"),
    ];

    /// The ends that can come before the train's first write, each with its
    /// word: every wait before it races the token and the hand-off, and the
    /// first step always writes.
    pub(super) const BEFORE_THE_FIRST_WRITE: [(End, &str); 7] = [
        (End::SessionEnd, "session_end"),
        (End::PumpEnded, "pump_ended"),
        (End::Gone, "gone"),
        (End::NoAssociation, "no_association"),
        (End::NoChannel, "no_channel"),
        (End::NoSnapshot, "no_snapshot"),
        (End::FirstFrameFirst, "first_frame_first"),
    ];

    const STOPS: [Stop; 7] = [
        Stop::Delay,
        Stop::Plateau,
        Stop::Loss,
        Stop::Budget,
        Stop::Deadline,
        Stop::Ready,
        Stop::Stall,
    ];

    /// Every end: the machine's stops, and the task's own.
    fn ends() -> Vec<End> {
        let own = [
            End::Yield,
            End::SessionEnd,
            End::PumpEnded,
            End::SendFailed,
            End::SendTimeout,
            End::NoAssociation,
            End::NoChannel,
            End::NoSnapshot,
            End::PathChanged,
            End::Gone,
            End::FirstFrameFirst,
        ];
        STOPS.map(End::Stopped).into_iter().chain(own).collect()
    }

    /// A ran line with every field set.
    fn full() -> TrainLine {
        TrainLine {
            ctx: ctx(),
            form: Form::Ran(Box::new(Ran {
                end: End::Stopped(Stop::Delay),
                stop: Some(Stop::Delay),
                low_bps: Some(7_663_200),
                high_bps: Some(9_216_000),
                floor_only: Some(false),
                unit: Some(Unit::SctpPayloadBps),
                open_path: OpenedBy::InitAck,
                ssthresh_at_start: Some(1_048_576),
                rwnd_start: Some(1_048_576),
                rwnd_min: Some(921_600),
                min_rtt: Some(Duration::from_micros(81_900)),
                rounds: Some(6),
                duration: Some(Duration::from_millis(1_204)),
                message_len: Some(1_200),
                written: 114_000,
                wire_bytes: Some(116_660),
                fast_retransmits: Some(0),
                t3_expiries: Some(0),
                trials: Some(Trials {
                    engaged: 1,
                    confirmed: 1,
                    lifted: 0,
                    claimed: 1,
                    refuted: 0,
                    long: 0,
                    grown: 0,
                }),
                inflight_at_stop: Some(21_600),
                pending_at_stop: Some(2_400),
                losses_after_stop: Some((0, 1)),
                cwnd_at_handoff: Some(4_380),
                reset: Some(Reset::Lowered),
                reset_refusal: Some(RestoreRefusal::InFlight),
                first_frame_after: Some(Offset::After(Duration::from_micros(219_700))),
                others_bytes: Some(2_404),
                control_wait_max: Some(Duration::from_millis(12)),
                control_wait_least: Some(Duration::from_micros(84_600)),
                control_found: Some(Duration::from_micros(3_900)),
                acks: Some(57),
                ack_gap_max: Some(Duration::from_millis(41)),
                step_gap_max: Some(Duration::from_millis(2)),
                span: Some(Duration::from_millis(1_576)),
                first_write_ago: Some(Duration::from_micros(1_587_400)),
            })),
        }
    }

    /// `full`, with `f` applied to its fields.
    fn with(f: impl FnOnce(&mut Ran)) -> TrainLine {
        let mut line = full();
        if let Form::Ran(ran) = &mut line.form {
            f(ran);
        }
        line
    }

    /// C11 as the rulings amend it: a ran line with every field set names
    /// each in its order, and nothing else, on one line at INFO. Its cost.
    #[test]
    fn the_train_line_names_its_fields_in_order() {
        let out = one(&full());
        let mut rest = out.as_str();
        for want in [
            " INFO ",
            TRAIN_LINE,
            " session_id=65a1b2c3d4e5f60718293a4b",
            " pump=ffmpeg-dc",
            " entry=open",
            " ran=true",
            " end=stopped",
            " stop=delay",
            " low_bps=7663200",
            " high_bps=9216000",
            " floor_only=false",
            " unit=sctp_payload_bps",
            " provenance=probe",
            " carrier=turn_udp",
            " open_path=init_ack",
            " ssthresh_at_start=1048576",
            " rwnd_start=1048576",
            " rwnd_min=921600",
            " min_rtt_ms=81",
            " rounds=6",
            " duration_ms=1204",
            " message_len=1200",
            " written=114000",
            " wire_bytes=116660",
            " fast_retransmits=0",
            " t3_expiries=0",
            " trials=(1,1,0,1,0,0,0)",
            " inflight_at_stop=21600",
            " pending_at_stop=2400",
            " losses_after_stop=(0,1)",
            " cwnd_at_handoff=4380",
            " reset=lowered",
            " reset_refusal=inflight",
            " first_frame_after_ms=219",
            " others_bytes=2404",
            " control_wait_max_ms=12",
            " control_wait_least_ms=84",
            " control_found_ms=3",
            " budget=shadow",
            " lane=off",
            " acks=57",
            " ack_gap_max_ms=41",
            " step_gap_max_ms=2",
            " span_ms=1576",
            " first_write_ago_ms=1587",
        ] {
            let at = rest
                .find(want)
                .unwrap_or_else(|| panic!("{want:?} is not in order in {out:?}"));
            rest = &rest[at + want.len()..];
        }
        let names: Vec<String> = fields(&out).into_iter().map(|(name, _)| name).collect();
        assert_eq!(names, NAMES, "the names, and no other");
        // Its cost: one line a session.
        println!("train line: {} bytes\n{out}", out.len());
        assert!(out.len() < 1_024, "{} bytes: {out:?}", out.len());
    }

    /// C9's ten skip words, and each end that can come before the train's
    /// first write: a skip line names its `why` after the context, in their
    /// order, and nothing of the train's. A ran line has no `why`. A task
    /// that ended before its first write gives its end's skip line, and one
    /// with no outcome gives no line.
    #[test]
    fn a_skip_line_carries_ran_false_and_its_why() {
        let ended = BEFORE_THE_FIRST_WRITE.map(|(end, word)| (Why::Ended(end), word));
        for (why, word) in SKIPS.into_iter().chain(ended) {
            let out = one(&TrainLine::skipped(ctx(), why));
            let want = [
                ("session_id", "65a1b2c3d4e5f60718293a4b"),
                ("pump", "ffmpeg-dc"),
                ("entry", "open"),
                ("ran", "false"),
                ("why", word),
                ("carrier", "turn_udp"),
                ("budget", "shadow"),
                ("lane", "off"),
            ]
            .map(|(name, value)| (name.to_owned(), value.to_owned()));
            assert_eq!(fields(&out), want, "{out:?}");
            for train in [" end=", " stop=", " reset="] {
                assert!(!out.contains(train), "{train:?} on a skip line: {out:?}");
            }
        }
        let skip = one(&TrainLine::skipped(ctx(), Why::MeshRelay));
        println!("skip line: {} bytes\n{skip}", skip.len());
        let ran = one(&full());
        assert!(!ran.contains(" why="), "{ran:?}");
        for (end, _) in BEFORE_THE_FIRST_WRITE {
            let state = ProbeState::default();
            state.record(end, None);
            state.finish(None);
            let skipped = TrainLine::skipped(ctx(), Why::Ended(end));
            assert_eq!(TrainLine::of(ctx(), &state), Some(skipped), "{end:?}");
        }
        let unended = ProbeState::default();
        assert_eq!(TrainLine::of(ctx(), &unended), None, "no outcome, no line");
    }

    /// `^(none|true|false|-?[0-9]+|\([0-9]+(,[0-9]+)*\)|[0-9a-f]{24}|[a-z][a-z0-9_-]*)$`,
    /// by hand: this crate has no regex.
    fn plain(value: &str) -> bool {
        matches!(value, "none" | "true" | "false")
            || digits(value.strip_prefix('-').unwrap_or(value))
            || counts(value)
            || hex24(value)
            || word(value)
    }

    fn digits(value: &str) -> bool {
        !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit())
    }

    fn counts(value: &str) -> bool {
        let inner = value.strip_prefix('(').and_then(|v| v.strip_suffix(')'));
        inner.is_some_and(|inner| inner.split(',').all(digits))
    }

    fn hex24(value: &str) -> bool {
        value.len() == 24
            && value
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn word(value: &str) -> bool {
        let mut bytes = value.bytes();
        bytes.next().is_some_and(|b| b.is_ascii_lowercase())
            && bytes.all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
    }

    /// Each word field's closed set: its enum's words, written out here, and
    /// `none` where the field is an `Option`.
    fn closed(name: &str) -> Option<&'static [&'static str]> {
        let words: &'static [&'static str] = match name {
            "pump" => &["vp9-444-dc", "ffmpeg-dc"],
            "entry" => &["open", "spilled", "redispatch"],
            "ran" => &["true", "false"],
            "why" => &[
                "follower",
                "vp9_444",
                "spilled",
                "redispatch",
                "stats_path",
                "mesh_relay",
                "carrier_unknown",
                "budget_on",
                "deadline_on",
                "path_model_off",
                "stopped",
                "yield",
                "session_end",
                "pump_ended",
                "send_failed",
                "send_timeout",
                "no_association",
                "no_channel",
                "no_snapshot",
                "path_changed",
                "gone",
                "first_frame_first",
            ],
            "end" => &[
                "stopped",
                "yield",
                "session_end",
                "pump_ended",
                "send_failed",
                "send_timeout",
                "no_association",
                "no_channel",
                "no_snapshot",
                "path_changed",
                "gone",
                "first_frame_first",
            ],
            "stop" => &[
                "delay", "plateau", "loss", "budget", "deadline", "ready", "stall", "none",
            ],
            "floor_only" => &["true", "false", "none"],
            "unit" => &["sctp_payload_bps", "none"],
            "provenance" => &["probe"],
            "carrier" => &[
                "unknown",
                "direct",
                "turn_udp",
                "turn_tcp",
                "turn_tls",
                "mesh_direct",
                "mesh_relay",
            ],
            "open_path" => &["cookie_echo", "init_ack", "unknown", "unread"],
            "reset" => &[
                "restored",
                "lowered",
                "skipped_busy",
                "gave_up",
                "not_tried",
                "none",
            ],
            "reset_refusal" => &[
                "busy", "pending", "inflight", "recovery", "gate", "gone", "none",
            ],
            "budget" | "lane" => &["off", "shadow", "on"],
            _ => return None,
        };
        Some(words)
    }

    /// No field can carry an address. Lines at the extremes (zeros, the
    /// maxima, no values, a first frame before the stop) and with every
    /// variant of every word field: every value is a number, a tuple of
    /// counts, `none`, a word of its field's closed set, or the session's id.
    /// And by type: the line's types name no `String` and no `str`, so a word
    /// can only be an enum's.
    #[test]
    fn no_field_can_carry_an_address() {
        let mut lines = vec![
            with(|r| {
                *r = Ran {
                    low_bps: Some(0),
                    high_bps: Some(0),
                    floor_only: Some(true),
                    ssthresh_at_start: Some(0),
                    rwnd_start: Some(0),
                    rwnd_min: Some(0),
                    min_rtt: Some(Duration::ZERO),
                    rounds: Some(0),
                    duration: Some(Duration::ZERO),
                    message_len: Some(0),
                    written: 0,
                    wire_bytes: Some(0),
                    fast_retransmits: Some(0),
                    t3_expiries: Some(0),
                    trials: Some(Trials::default()),
                    inflight_at_stop: Some(0),
                    pending_at_stop: Some(0),
                    losses_after_stop: Some((0, 0)),
                    cwnd_at_handoff: Some(0),
                    first_frame_after: Some(Offset::After(Duration::ZERO)),
                    others_bytes: Some(0),
                    control_wait_max: Some(Duration::ZERO),
                    control_wait_least: Some(Duration::ZERO),
                    control_found: Some(Duration::ZERO),
                    acks: Some(0),
                    ack_gap_max: Some(Duration::ZERO),
                    step_gap_max: Some(Duration::ZERO),
                    span: Some(Duration::ZERO),
                    first_write_ago: Some(Duration::ZERO),
                    ..*r
                }
            }),
            with(|r| {
                let max = Some(Duration::MAX);
                *r = Ran {
                    low_bps: Some(u64::MAX),
                    high_bps: Some(u64::MAX),
                    ssthresh_at_start: Some(u32::MAX),
                    rwnd_start: Some(u32::MAX),
                    rwnd_min: Some(u32::MAX),
                    min_rtt: max,
                    rounds: Some(u32::MAX),
                    duration: max,
                    message_len: Some(usize::MAX),
                    written: u64::MAX,
                    wire_bytes: Some(u64::MAX),
                    fast_retransmits: Some(u64::MAX),
                    t3_expiries: Some(u64::MAX),
                    trials: Some(Trials {
                        engaged: u32::MAX,
                        confirmed: u32::MAX,
                        lifted: u32::MAX,
                        claimed: u32::MAX,
                        refuted: u32::MAX,
                        long: u32::MAX,
                        grown: u32::MAX,
                    }),
                    inflight_at_stop: Some(u64::MAX),
                    pending_at_stop: Some(u64::MAX),
                    losses_after_stop: Some((u64::MAX, u64::MAX)),
                    cwnd_at_handoff: Some(u32::MAX),
                    first_frame_after: Some(Offset::Before(Duration::MAX)),
                    others_bytes: Some(u64::MAX),
                    control_wait_max: max,
                    control_wait_least: max,
                    control_found: max,
                    acks: Some(u64::MAX),
                    ack_gap_max: max,
                    step_gap_max: max,
                    span: max,
                    first_write_ago: max,
                    ..*r
                }
            }),
            with(|r| {
                *r = Ran {
                    end: End::Gone,
                    stop: None,
                    low_bps: None,
                    high_bps: None,
                    floor_only: None,
                    unit: None,
                    open_path: OpenedBy::Unread,
                    ssthresh_at_start: None,
                    rwnd_start: None,
                    rwnd_min: None,
                    min_rtt: None,
                    rounds: None,
                    duration: None,
                    message_len: None,
                    written: 0,
                    wire_bytes: None,
                    fast_retransmits: None,
                    t3_expiries: None,
                    trials: None,
                    inflight_at_stop: None,
                    pending_at_stop: None,
                    losses_after_stop: None,
                    cwnd_at_handoff: None,
                    reset: None,
                    reset_refusal: None,
                    first_frame_after: None,
                    others_bytes: None,
                    control_wait_max: None,
                    control_wait_least: None,
                    control_found: None,
                    acks: None,
                    ack_gap_max: None,
                    step_gap_max: None,
                    span: None,
                    first_write_ago: None,
                }
            }),
        ];
        // The first frame against the stop, at the edges of its rounding.
        let offsets = [
            (Offset::After(Duration::MAX), "9223372036854775807"),
            (Offset::Before(Duration::MAX), "-9223372036854775807"),
            (Offset::Before(Duration::from_micros(2_700)), "-2"),
            (Offset::Before(Duration::from_micros(999)), "0"),
            (Offset::After(Duration::from_micros(999)), "0"),
            (Offset::After(Duration::from_micros(1_000)), "1"),
        ];
        let first = lines.len();
        for (offset, _) in offsets {
            lines.push(with(|r| r.first_frame_after = Some(offset)));
        }
        for end in ends() {
            lines.push(with(|r| r.end = end));
            lines.push(TrainLine::skipped(ctx(), Why::Ended(end)));
        }
        for (why, _) in SKIPS {
            lines.push(TrainLine::skipped(ctx(), why));
        }
        for stop in STOPS {
            lines.push(with(|r| r.stop = Some(stop)));
        }
        for floor_only in [true, false] {
            lines.push(with(|r| r.floor_only = Some(floor_only)));
        }
        lines.push(with(|r| r.unit = Some(Unit::SctpPayloadBps)));
        for open_path in [
            OpenedBy::CookieEcho,
            OpenedBy::InitAck,
            OpenedBy::Unknown,
            OpenedBy::Unread,
        ] {
            lines.push(with(|r| r.open_path = open_path));
        }
        for reset in [
            Reset::Restored,
            Reset::Lowered,
            Reset::SkippedBusy,
            Reset::GaveUp,
            Reset::NotTried,
        ] {
            lines.push(with(|r| r.reset = Some(reset)));
        }
        for refusal in [
            RestoreRefusal::Busy,
            RestoreRefusal::Pending,
            RestoreRefusal::InFlight,
            RestoreRefusal::FastRecovery,
            RestoreRefusal::Gate,
            RestoreRefusal::Gone,
        ] {
            lines.push(with(|r| r.reset_refusal = Some(refusal)));
        }
        let mut contexts = Vec::new();
        for pump in [Pump::Vp9444Dc, Pump::FfmpegDc] {
            contexts.push(LineContext { pump, ..ctx() });
        }
        for entry in [EntryKind::Open, EntryKind::Spilled, EntryKind::Redispatch] {
            contexts.push(LineContext { entry, ..ctx() });
        }
        for carrier in CarrierClass::ALL {
            contexts.push(LineContext { carrier, ..ctx() });
        }
        for budget in [
            media_inflight::Mode::Off,
            media_inflight::Mode::Shadow,
            media_inflight::Mode::On,
        ] {
            contexts.push(LineContext { budget, ..ctx() });
        }
        for lane in [
            media_deadline::Mode::Off,
            media_deadline::Mode::Shadow,
            media_deadline::Mode::On,
        ] {
            contexts.push(LineContext { lane, ..ctx() });
        }
        for ctx in contexts {
            lines.push(TrainLine { ctx, ..full() });
            lines.push(TrainLine::skipped(ctx, Why::Follower));
        }
        let out = logged(|| lines.iter().for_each(emit_train));
        let printed: Vec<&str> = out.lines().collect();
        assert_eq!(printed.len(), lines.len(), "a line each");
        let mut bad = Vec::new();
        for line in &printed {
            for (name, value) in fields(line) {
                if !plain(&value) {
                    bad.push(format!("{name}={value}: not a plain value"));
                }
                let known = match (closed(&name), name.as_str()) {
                    (Some(words), _) => words.contains(&value.as_str()),
                    (None, "session_id") => hex24(&value),
                    (None, "trials" | "losses_after_stop") => value == "none" || counts(&value),
                    (None, "first_frame_after_ms") => {
                        value == "none" || digits(value.strip_prefix('-').unwrap_or(&value))
                    }
                    (None, _) => value == "none" || digits(&value),
                };
                if !known {
                    bad.push(format!("{name}={value}: not one of the field's values"));
                }
            }
        }
        for (k, (_, want)) in offsets.iter().enumerate() {
            let got = fields(printed[first + k]);
            let value = got.iter().find(|(name, _)| name == "first_frame_after_ms");
            if value.map(|(_, v)| v.as_str()) != Some(*want) {
                bad.push(format!("first_frame_after_ms {value:?}, not {want}"));
            }
        }
        // The pin, on each type's body, its comments left out. (Each head is
        // built from parts, so the search never finds this cell.)
        let src = include_str!("media_probe.rs").replace("\r\n", "\n");
        for (kind, name) in [
            ("struct", "TrainLine"),
            ("struct", "LineContext"),
            ("enum", "Form"),
            ("struct", "Ran"),
            ("enum", "Why"),
            ("enum", "EntryKind"),
        ] {
            let head = ["\npub ", kind, " ", name, " {"].concat();
            let at = src.find(&head).unwrap_or_else(|| panic!("{head:?}"));
            let body = &src[at + head.len()..];
            let body = &body[..body.find("\n}").expect("the body's end")];
            let code: Vec<&str> = body
                .lines()
                .filter(|l| !l.trim_start().starts_with("//"))
                .collect();
            let code = code.join("\n");
            let tokens: Vec<&str> = code
                .split(|c: char| !(c.is_alphanumeric() || c == '_'))
                .collect();
            for text in ["String", "str"] {
                if tokens.contains(&text) {
                    bad.push(format!("{kind} {name} names {text}"));
                }
            }
        }
        assert!(bad.is_empty(), "{bad:#?}\n{out}");
    }

    /// One formula: the reading's `wire_bytes` and the line's, from what the
    /// task wrote, agree for the same bytes and message length; and
    /// `media_train.rs` spells the formula once, in the function the
    /// reading's build calls.
    #[test]
    fn wire_bytes_is_one_formula() {
        let mut bad = Vec::new();
        for max_payload in [1_200, 1_188, 1] {
            let gauges = Gauges {
                max_payload,
                cwnd: 4_380,
                ssthresh: 1 << 20,
                rwnd: 1 << 20,
                ..Gauges::default()
            };
            let mut train = Train::new(max_payload);
            let first = train.step(Duration::ZERO, &Delivery::default(), &gauges, false);
            assert!(matches!(first, Step::Write(n) if n > 0), "{first:?}");
            let reading = match train.step(
                Duration::from_millis(1),
                &Delivery::default(),
                &gauges,
                true,
            ) {
                Step::Stopped(reading) => reading,
                step => panic!("{step:?}"),
            };
            let state = ProbeState::default();
            state.note_train(&train);
            state.note_first_write();
            state.note_written(reading.written_bytes);
            state.record(End::Stopped(reading.stop), Some(reading.clone()));
            state.finish(None);
            let ran = match TrainLine::of(ctx(), &state).map(|line| line.form) {
                Some(Form::Ran(ran)) => ran,
                form => panic!("{form:?}"),
            };
            let both = (ran.wire_bytes, Some(reading.wire_bytes));
            if both.0 != both.1 || ran.written != reading.written_bytes {
                bad.push(format!("{max_payload}: the line's, the reading's {both:?}"));
            }
        }
        // The formula's two operations, and the reading's call: each once.
        let src = include_str!("media_train.rs").replace("\r\n", "\n");
        for needle in [
            "div_ceil(",
            "* PACKET_OVERHEAD",
            "wire_bytes(self.written, self.msg)",
        ] {
            let n = src.matches(needle).count();
            if n != 1 {
                bad.push(format!("{needle:?}: {n} in media_train.rs, not 1"));
            }
        }
        assert!(bad.is_empty(), "{bad:#?}");
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicU32, AtomicUsize};

    use tokio::sync::{mpsc, watch};
    use webrtc::data_channel::data_channel_state::RTCDataChannelState;
    use webrtc::peer_connection::configuration::RTCConfiguration;
    use webrtc::sctp::association::pacer::WHOLE;

    use super::*;
    use crate::media_train::{BUDGET, DEADLINE};

    const MSG: u64 = 1_200;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// How the stand-in's association acknowledges what the train writes:
    /// readings the machine's own tests make by hand.
    #[derive(Debug, Clone, Copy)]
    enum Path {
        /// Every byte as soon as it is written, at a least delay of 20 ms:
        /// nothing pushes back, so the budget ends the train
        /// (`a_link_that_never_pushes_back_ends_on_the_budget`).
        Instant,
        /// Nothing, three messages in flight and one pending: the deadline
        /// ends it (`the_deadline_ends_it_before_the_trains_time_is_up`).
        Silent,
        /// As `Instant`, with a fast retransmission from this take on: `loss`.
        LossAt(u32),
        /// As `Instant` up to this many bytes, then nothing while bytes are in
        /// flight: `stall`.
        StallAfter(u64),
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum ReachAs {
        Ready,
        Never,
        Gone,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum OpenAs {
        Opens,
        Never,
        Refused,
        Gone,
    }

    /// How the stand-in's window answers the snapshot.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum SnapAs {
        Comes,
        /// The association's lock stays held: it never answers.
        Never,
        /// The association is gone.
        Gone,
    }

    /// The window the stand-in's association has when the train finds it:
    /// the window and threshold its gauges say (`Stand::gauges`).
    const SNAP: Windows = Windows {
        cwnd: 4_380,
        ssthresh: 1 << 20,
        partial_bytes_acked: 0,
    };
    /// The window the train grows it to, from its first write: slow start
    /// grows it at every acknowledgement while the pacer holds the sender.
    const GROWN: u32 = 48_000;
    /// The floor of every window the association writes: one MTU.
    const MTU: u32 = 1_228;

    /// One call the task made on the stand-in's window: its instant, its
    /// answer, and whether the pacer was on then.
    #[derive(Debug, Clone, Copy)]
    struct Call {
        at: Instant,
        asked: Asked,
        pacer_on: bool,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Asked {
        Snapshot,
        Restore(Result<(), RestoreRefusal>),
        Lower(Result<Lowered, RestoreRefusal>),
    }

    /// The stand-in: an association, the link to it and the probe's writer,
    /// all scripted, and what the task did to each.
    struct Stand {
        path: Path,
        reach: ReachAs,
        open: OpenAs,
        snap: SnapAs,
        /// The write of this number fails, or waits past its bound.
        fail_at: Option<u32>,
        block_at: Option<u32>,
        /// The probe's buffered amount never answers.
        buffered_hangs: bool,
        /// The take of this number panics, as a bug in the task would.
        panic_at: Option<u32>,
        pacer: PaceSwitch,
        alive: AtomicBool,
        /// What is in flight: the seam's read, and the window's.
        inflight: AtomicU64,
        /// The window's model, as the vendored handle reads and writes it:
        /// the congestion window, what is pending, fast recovery, and the
        /// association gone.
        cwnd: AtomicU32,
        pending: AtomicU64,
        recovery: AtomicBool,
        dropped: AtomicBool,
        /// The next this many restores or lowerings find the association's
        /// lock held.
        busy: AtomicU32,
        /// What leaves flight before each restore: a tick's acknowledgements.
        drain: u64,
        /// The loss counts the gauges read.
        fast_retransmits: AtomicU64,
        t3_expiries: AtomicU64,
        /// Every call on the window, in order.
        calls: Mutex<Vec<Call>>,
        sent: AtomicU64,
        sends: AtomicU32,
        takes: AtomicU32,
        asks: AtomicU32,
        opening: AtomicBool,
        blocked: AtomicBool,
        buffered_reads: AtomicU32,
        /// Takes from the first step on that found the pacer off.
        takes_unpaced: AtomicU32,
        bounds: Mutex<Vec<Duration>>,
        /// Called inside the take of this number: after the step read the
        /// hand-off, before it steers.
        at_take: Mutex<Option<AtTake>>,
        /// 4b-5: the steps' reads of the probe's buffered amount, counted
        /// apart from the span's, and whether they never answer.
        step_reads: AtomicU32,
        step_read_hangs: bool,
        /// 4b-5: bytes of the session's other streams the clock counts
        /// beside the probe's (C2).
        others: AtomicU64,
        /// 4b-5: the peer's window from the take of this number on, and
        /// (4b-5b) before it: 1 MiB, or 0 on the side of a new association
        /// no SACK has said the window to yet.
        rwnd_from: Option<(u32, u32)>,
        rwnd_open: u32,
        /// 4b-5b: the instants of the SACKs the association accepted: a read
        /// counts those at or before its own instant. One came before the
        /// task started, so the peer's window counts from the first step.
        sacks: Mutex<Vec<Instant>>,
        /// 4b-5: the write of this number takes this long.
        slow_at: Option<(u32, Duration)>,
        /// 4b-5: the session's control channel (C3), in a slot as the
        /// session's is, which a cell can fill or hold at any time; and
        /// (4b-10) each ask of it, its instant and whether it found one.
        /// And what each pair read answers, in order: no pair once the
        /// script runs out (D31).
        control: Arc<tokio::sync::Mutex<Option<Arc<StandControl>>>>,
        control_asks: Mutex<Vec<(Instant, bool)>>,
        pairs: Mutex<VecDeque<PairAs>>,
        pair_reads: AtomicU32,
    }

    /// A control slot that holds `control`.
    fn holding(control: &Arc<StandControl>) -> Arc<tokio::sync::Mutex<Option<Arc<StandControl>>>> {
        Arc::new(tokio::sync::Mutex::new(Some(Arc::clone(control))))
    }

    /// The stand-in's control channel (C3): its buffered amount is the
    /// cell's to set, and its reads are counted.
    #[derive(Default)]
    struct StandControl {
        amount: AtomicUsize,
        reads: AtomicU32,
        hangs: AtomicBool,
    }

    impl StandControl {
        fn set(&self, amount: usize) {
            self.amount.store(amount, Ordering::SeqCst);
        }
    }

    impl ProbeWriter for StandControl {
        async fn send_within(&self, _: &Bytes, _: Duration) -> Result<(), Unsent> {
            Ok(())
        }

        async fn buffered(&self) -> usize {
            self.reads.fetch_add(1, Ordering::SeqCst);
            if self.hangs.load(Ordering::SeqCst) {
                std::future::pending::<()>().await;
            }
            self.amount.load(Ordering::SeqCst)
        }
    }

    /// What one read of the selected pair answers.
    #[derive(Debug, Clone)]
    enum PairAs {
        Is(Box<Option<RTCIceCandidatePair>>),
        /// It never answers.
        Never,
    }

    /// A take's number, and what the stand-in calls inside it.
    type AtTake = (u32, Box<dyn FnOnce() + Send>);

    /// A wait before the pacer's start: its name, a stand-in that holds the
    /// task there, and how a cell sees the task waiting in it.
    type Wait = (&'static str, Stand, fn(&Stand) -> bool);

    fn stand(path: Path) -> Stand {
        Stand {
            path,
            reach: ReachAs::Ready,
            open: OpenAs::Opens,
            snap: SnapAs::Comes,
            fail_at: None,
            block_at: None,
            buffered_hangs: false,
            panic_at: None,
            pacer: PaceSwitch::default(),
            alive: AtomicBool::new(true),
            inflight: AtomicU64::new(0),
            cwnd: AtomicU32::new(SNAP.cwnd),
            pending: AtomicU64::new(0),
            recovery: AtomicBool::new(false),
            dropped: AtomicBool::new(false),
            busy: AtomicU32::new(0),
            drain: 0,
            fast_retransmits: AtomicU64::new(0),
            t3_expiries: AtomicU64::new(0),
            calls: Mutex::default(),
            sent: AtomicU64::new(0),
            sends: AtomicU32::new(0),
            takes: AtomicU32::new(0),
            asks: AtomicU32::new(0),
            opening: AtomicBool::new(false),
            blocked: AtomicBool::new(false),
            buffered_reads: AtomicU32::new(0),
            takes_unpaced: AtomicU32::new(0),
            bounds: Mutex::default(),
            at_take: Mutex::default(),
            step_reads: AtomicU32::new(0),
            step_read_hangs: false,
            others: AtomicU64::new(0),
            rwnd_from: None,
            rwnd_open: 1 << 20,
            sacks: Mutex::new(vec![Instant::now()]),
            slow_at: None,
            control: Arc::default(),
            control_asks: Mutex::default(),
            pairs: Mutex::default(),
            pair_reads: AtomicU32::new(0),
        }
    }

    impl Stand {
        fn sent(&self) -> u64 {
            self.sent.load(Ordering::SeqCst)
        }

        fn call(&self, asked: Asked) {
            self.calls.lock().unwrap().push(Call {
                at: Instant::now(),
                asked,
                pacer_on: self.pacer.is_on(),
            });
        }

        fn calls(&self) -> Vec<Call> {
            self.calls.lock().unwrap().clone()
        }

        fn restores(&self) -> Vec<Call> {
            let calls = self.calls().into_iter();
            calls
                .filter(|c| matches!(c.asked, Asked::Restore(_)))
                .collect()
        }

        fn lowers(&self) -> Vec<Call> {
            let calls = self.calls().into_iter();
            calls
                .filter(|c| matches!(c.asked, Asked::Lower(_)))
                .collect()
        }

        /// Whether this try finds the association's lock held.
        fn held(&self) -> bool {
            self.busy
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| n.checked_sub(1))
                .is_ok()
        }

        fn acked(&self) -> u64 {
            match self.path {
                Path::Instant | Path::LossAt(_) => self.sent(),
                Path::Silent => 0,
                Path::StallAfter(n) => self.sent().min(n),
            }
        }

        /// A SACK now, as the association would count one.
        fn sack(&self) {
            self.sacks.lock().unwrap().push(Instant::now());
        }

        /// The session's control slot gets `control`, as the peer's
        /// `control` arm fills it once the viewer's channel opens (4b-10),
        /// or loses its channel with `None`.
        fn fill(&self, control: Option<&Arc<StandControl>>) {
            *self.control.try_lock().expect("a free slot") = control.map(Arc::clone);
        }

        /// Each ask of the control slot so far: its instant, and whether it
        /// found a channel (4b-10).
        fn asks(&self) -> Vec<(Instant, bool)> {
            self.control_asks.lock().unwrap().clone()
        }

        fn gauges(&self, take: u32) -> Gauges {
            let rwnd = match self.rwnd_from {
                Some((from, rwnd)) if take >= from => rwnd,
                _ => self.rwnd_open,
            };
            let open = Gauges {
                max_payload: 1_200,
                cwnd: 4_380,
                ssthresh: 1 << 20,
                rwnd,
                ..Gauges::default()
            };
            let sampled = Gauges {
                ack_delay_min: Some(ms(20)),
                ..open
            };
            match self.path {
                Path::Instant => sampled,
                Path::Silent => Gauges {
                    inflight_bytes: 3 * MSG,
                    pending_bytes: MSG,
                    ..open
                },
                Path::LossAt(n) => Gauges {
                    fast_retransmits: u64::from(take >= n),
                    ..sampled
                },
                Path::StallAfter(_) => Gauges {
                    inflight_bytes: self.sent() - self.acked(),
                    ..sampled
                },
            }
        }
    }

    impl Meters for Stand {
        fn delivery(&self) -> Delivery {
            Delivery {
                acked_bytes: self.acked() + self.others.load(Ordering::SeqCst),
                ..Delivery::default()
            }
        }

        fn acks(&self) -> Acks {
            let now = Instant::now();
            let sacks = self.sacks.lock().unwrap();
            let came = sacks.iter().filter(|&&at| at <= now);
            Acks {
                count: came.clone().count() as u64,
                last: came.max().copied(),
            }
        }

        fn take(&self) -> Gauges {
            let take = self.takes.fetch_add(1, Ordering::SeqCst) + 1;
            // Take 1 is the train's size, before the pacer goes on.
            if take >= 2 && !self.pacer.is_on() {
                self.takes_unpaced.fetch_add(1, Ordering::SeqCst);
            }
            if self.panic_at == Some(take) {
                // The test runner prints this panic's line: it is the cell's.
                panic!("a stand-in's panic, the pacer on: {}", self.pacer.is_on());
            }
            let call = {
                let mut at = self.at_take.lock().unwrap();
                if at.as_ref().is_some_and(|(n, _)| *n == take) {
                    at.take()
                } else {
                    None
                }
            };
            if let Some((_, call)) = call {
                call();
            }
            self.gauges(take)
        }

        /// The window's model as the gauges store it, beside the take's
        /// readings.
        fn peek(&self) -> Gauges {
            Gauges {
                cwnd: self.cwnd.load(Ordering::SeqCst),
                inflight_bytes: self.inflight.load(Ordering::SeqCst),
                pending_bytes: self.pending.load(Ordering::SeqCst),
                fast_retransmits: self.fast_retransmits.load(Ordering::SeqCst),
                t3_expiries: self.t3_expiries.load(Ordering::SeqCst),
                ..self.gauges(self.takes.load(Ordering::SeqCst))
            }
        }

        /// No span word: the stand-in's SACKs give none (FR-148 D96).
        fn take_span(&self) -> Option<AckSample> {
            None
        }
    }

    /// The stand-in's window handle: the vendored handle's rules
    /// (`windows.rs`) on the stand-in's model, each call recorded.
    struct StandWindows(Arc<Stand>);

    impl WindowCalls for StandWindows {
        async fn snapshot(&self) -> Option<Windows> {
            let s = &self.0;
            s.call(Asked::Snapshot);
            match s.snap {
                SnapAs::Comes => Some(Windows {
                    cwnd: s.cwnd.load(Ordering::SeqCst),
                    ..SNAP
                }),
                SnapAs::Never => std::future::pending().await,
                SnapAs::Gone => None,
            }
        }

        fn try_restore(
            &self,
            to: &Windows,
            may: impl FnOnce() -> bool,
        ) -> Result<(), RestoreRefusal> {
            let s = &self.0;
            let _ = s
                .inflight
                .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                    Some(n.saturating_sub(s.drain))
                });
            let answer = if s.dropped.load(Ordering::SeqCst) {
                Err(RestoreRefusal::Gone)
            } else if s.held() {
                Err(RestoreRefusal::Busy)
            } else if s.pending.load(Ordering::SeqCst) > 0 {
                Err(RestoreRefusal::Pending)
            } else if s.inflight.load(Ordering::SeqCst) > 0 {
                Err(RestoreRefusal::InFlight)
            } else if s.recovery.load(Ordering::SeqCst) {
                Err(RestoreRefusal::FastRecovery)
            } else if !may() {
                Err(RestoreRefusal::Gate)
            } else {
                s.cwnd.store(to.cwnd.max(MTU), Ordering::SeqCst);
                Ok(())
            };
            s.call(Asked::Restore(answer));
            answer
        }

        fn try_lower(&self, to: &Windows) -> Result<Lowered, RestoreRefusal> {
            let s = &self.0;
            let answer = if s.dropped.load(Ordering::SeqCst) {
                Err(RestoreRefusal::Gone)
            } else if s.held() {
                Err(RestoreRefusal::Busy)
            } else if s.recovery.load(Ordering::SeqCst) {
                Err(RestoreRefusal::FastRecovery)
            } else {
                let before = s.cwnd.load(Ordering::SeqCst);
                let in_flight =
                    u32::try_from(s.inflight.load(Ordering::SeqCst)).unwrap_or(u32::MAX);
                let after = before.min(to.cwnd.max(in_flight).max(MTU));
                s.cwnd.store(after, Ordering::SeqCst);
                Ok(Lowered { before, after })
            };
            s.call(Asked::Lower(answer));
            answer
        }
    }

    struct StandLink(Arc<Stand>);

    struct StandWriter(Arc<Stand>);

    impl Link for StandLink {
        type Writer = StandWriter;
        type Windows = StandWindows;
        type Control = StandControl;

        fn handles(&self) -> Reach<Handles<StandWindows>> {
            self.0.asks.fetch_add(1, Ordering::SeqCst);
            match self.0.reach {
                ReachAs::Ready => Reach::Ready(Handles {
                    meters: Arc::clone(&self.0) as Arc<dyn Meters>,
                    pacer: self.0.pacer.clone(),
                    windows: StandWindows(Arc::clone(&self.0)),
                }),
                ReachAs::Never => Reach::NotYet,
                ReachAs::Gone => Reach::Gone,
            }
        }

        async fn open_probe(&self) -> Result<StandWriter, Unopened> {
            self.0.opening.store(true, Ordering::SeqCst);
            match self.0.open {
                OpenAs::Opens => Ok(StandWriter(Arc::clone(&self.0))),
                OpenAs::Never => std::future::pending().await,
                OpenAs::Refused => Err(Unopened::Refused),
                OpenAs::Gone => Err(Unopened::Gone),
            }
        }

        fn alive(&self) -> bool {
            self.0.alive.load(Ordering::SeqCst)
        }

        /// The slot read as the session's is ([`channel_in`]), each ask
        /// recorded.
        fn control(&self) -> Option<Weak<StandControl>> {
            let found = channel_in(&Arc::downgrade(&self.0.control));
            let ask = (Instant::now(), found.is_some());
            self.0.control_asks.lock().unwrap().push(ask);
            found
        }

        async fn pair(&self) -> Option<RTCIceCandidatePair> {
            self.0.pair_reads.fetch_add(1, Ordering::SeqCst);
            let next = self.0.pairs.lock().unwrap().pop_front();
            match next {
                Some(PairAs::Is(pair)) => *pair,
                Some(PairAs::Never) => std::future::pending().await,
                None => None,
            }
        }
    }

    impl ProbeWriter for StandWriter {
        async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
            let s = &self.0;
            let n = s.sends.fetch_add(1, Ordering::SeqCst) + 1;
            s.bounds.lock().unwrap().push(bound);
            if s.fail_at == Some(n) {
                return Err(Unsent::Failed);
            }
            if let Some((at, slow)) = s.slow_at
                && at == n
            {
                tokio::time::sleep(slow).await;
            }
            if s.block_at == Some(n) {
                // What SCTP's flow control does on a dead path: the write
                // never completes, and only its bound lets it go, as
                // `RTCDataChannel`'s `send_within` bounds the real one.
                s.blocked.store(true, Ordering::SeqCst);
                let _ = tokio::time::timeout(bound, std::future::pending::<()>()).await;
                return Err(Unsent::Timeout);
            }
            s.sent.fetch_add(message.len() as u64, Ordering::SeqCst);
            s.cwnd.fetch_max(GROWN, Ordering::SeqCst);
            Ok(())
        }

        async fn buffered(&self) -> usize {
            let s = &self.0;
            // A step reads it with the pacer on, and the span with it off:
            // each is counted, and hangs, apart.
            let (reads, hangs) = if s.pacer.is_on() {
                (&s.step_reads, s.step_read_hangs)
            } else {
                (&s.buffered_reads, s.buffered_hangs)
            };
            reads.fetch_add(1, Ordering::SeqCst);
            if hangs {
                std::future::pending::<()>().await;
            }
            usize::try_from(s.sent() - s.acked()).unwrap_or(usize::MAX)
        }
    }

    /// A task on a stand-in, and what its session holds: `session_end` and
    /// the pump's guard.
    struct Rig {
        stand: Arc<Stand>,
        state: Arc<ProbeState>,
        session_end: CancellationToken,
        guard: Option<DropGuard>,
        task: tokio::task::JoinHandle<End>,
    }

    fn start(stand: Stand) -> Rig {
        let stand = Arc::new(stand);
        let state = Arc::new(ProbeState::default());
        let session_end = CancellationToken::new();
        let (life, guard) = Lifetime::new(&session_end);
        let task = tokio::spawn(run(StandLink(Arc::clone(&stand)), Arc::clone(&state), life));
        Rig {
            stand,
            state,
            session_end,
            guard: Some(guard),
            task,
        }
    }

    /// `start`, with the seam called inside the step's take `take`.
    fn start_handing_at(stand: Stand, take: u32) -> Rig {
        let rig = start(stand);
        let state = Arc::clone(&rig.state);
        *rig.stand.at_take.lock().unwrap() = Some((take, Box::new(move || state.handoff())));
        rig
    }

    impl Rig {
        /// Lets the task run, a tick at a time, until `done` holds.
        async fn until(&self, what: &str, done: impl Fn(&Rig) -> bool) {
            let by = Instant::now() + Duration::from_secs(30);
            while !done(self) {
                assert!(Instant::now() < by, "never: {what}");
                tokio::time::sleep(TICK).await;
            }
        }

        fn first_write(&self) -> impl Fn(&Rig) -> bool {
            |r: &Rig| r.state.written() > 0
        }

        /// The task's end, and what every end leaves: one exit, the pacer
        /// off, and one outcome, the end's.
        async fn ends(self, want: End) -> (Arc<Stand>, Arc<ProbeState>) {
            let Rig {
                stand,
                state,
                guard,
                task,
                ..
            } = self;
            let end = tokio::time::timeout(Duration::from_secs(60), task)
                .await
                .expect("the task ended")
                .expect("the task did not panic");
            drop(guard);
            assert_eq!(end, want, "the end");
            assert_eq!(state.exits().len(), 1, "{want:?}: one exit");
            assert_eq!(state.exits()[0].end, want, "{want:?}: the exit's end");
            assert!(!stand.pacer.is_on(), "{want:?}: the pacer is off");
            assert_eq!(state.outcome(), Some(want), "{want:?}: its outcome");
            (stand, state)
        }
    }

    /// The machine's own stops, each on readings its tests make by hand.
    const STOPS: [(Path, Stop); 4] = [
        (Path::Instant, Stop::Budget),
        (Path::Silent, Stop::Deadline),
        (Path::LossAt(4), Stop::Loss),
        (Path::StallAfter(2 * MSG), Stop::Stall),
    ];

    /// Every end 4b-3 reaches leaves the pacer off and exactly one outcome,
    /// through the one exit, and a panic leaves it off with none. `yield` and
    /// `path_changed` are read from 4b-5 on, and their cells are 4b-5's
    /// (`counts`). `every_end_lowers_before_the_pacer_goes_off` reads the
    /// window's lowering at the same ends.
    #[tokio::test(start_paused = true)]
    async fn every_end_turns_the_pacer_off() {
        for (path, stop) in STOPS {
            start(stand(path)).ends(End::Stopped(stop)).await;
        }
        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        rig.state.handoff();
        rig.ends(End::Stopped(Stop::Ready)).await;

        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        rig.session_end.cancel();
        rig.ends(End::SessionEnd).await;
        let mut rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        drop(rig.guard.take());
        rig.ends(End::PumpEnded).await;

        let failing = Stand {
            fail_at: Some(3),
            ..stand(Path::Instant)
        };
        start(failing).ends(End::SendFailed).await;
        let waiting = Stand {
            block_at: Some(3),
            ..stand(Path::Instant)
        };
        start(waiting).ends(End::SendTimeout).await;

        let never = Stand {
            reach: ReachAs::Never,
            ..stand(Path::Instant)
        };
        start(never).ends(End::NoAssociation).await;
        for open in [OpenAs::Never, OpenAs::Refused] {
            let closed = Stand {
                open,
                ..stand(Path::Instant)
            };
            start(closed).ends(End::NoChannel).await;
        }

        let gone = Stand {
            reach: ReachAs::Gone,
            ..stand(Path::Instant)
        };
        start(gone).ends(End::Gone).await;
        let gone = Stand {
            open: OpenAs::Gone,
            ..stand(Path::Instant)
        };
        start(gone).ends(End::Gone).await;
        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        rig.stand.alive.store(false, Ordering::SeqCst);
        rig.ends(End::Gone).await;

        let opening = Stand {
            open: OpenAs::Never,
            ..stand(Path::Instant)
        };
        let rig = start(opening);
        rig.until("the open", |r| r.stand.opening.load(Ordering::SeqCst))
            .await;
        rig.state.handoff();
        rig.ends(End::FirstFrameFirst).await;

        // C8's last row: a panic mid-train, with the pacer on. The unwind
        // drops `Pacing`, which turns the pacer off; there is no exit, and
        // nothing is recorded.
        let panics = Stand {
            panic_at: Some(3),
            ..stand(Path::Instant)
        };
        let rig = start(panics);
        let joined = tokio::time::timeout(Duration::from_secs(60), rig.task)
            .await
            .expect("the task ended");
        let payload = joined.expect_err("the task panicked").into_panic();
        let said = payload.downcast_ref::<String>().cloned();
        assert_eq!(
            said.as_deref(),
            Some("a stand-in's panic, the pacer on: true")
        );
        assert!(!rig.stand.pacer.is_on(), "the unwind turned the pacer off");
        assert_eq!(rig.state.outcome(), None, "nothing recorded");
        assert!(rig.state.exits().is_empty(), "no exit");
    }

    /// Cancelled at each of its waits, by the session's end and by the
    /// pump's, the task returns within a tick: the association's, the
    /// channel's open, a write's, the step's tick, and after the exit the
    /// span's read of the buffered amount and its tick.
    #[tokio::test(start_paused = true)]
    async fn a_cancel_at_any_wait_returns_within_a_tick() {
        for pump in [false, true] {
            for wait in [
                "the association",
                "the open",
                "a write",
                "the tick",
                "the span's read",
                "the span's tick",
            ] {
                let s = match wait {
                    "the association" => Stand {
                        reach: ReachAs::Never,
                        ..stand(Path::Instant)
                    },
                    "the open" => Stand {
                        open: OpenAs::Never,
                        ..stand(Path::Instant)
                    },
                    "a write" => Stand {
                        block_at: Some(6),
                        ..stand(Path::Instant)
                    },
                    "the span's read" => Stand {
                        buffered_hangs: true,
                        ..stand(Path::Instant)
                    },
                    _ => stand(Path::Silent),
                };
                let mut rig = start(s);
                let (load, least): (fn(&Stand) -> u32, u32) = match wait {
                    "the association" => (|s| s.asks.load(Ordering::SeqCst), 3),
                    "the open" => (|s| u32::from(s.opening.load(Ordering::SeqCst)), 1),
                    "a write" => (|s| u32::from(s.blocked.load(Ordering::SeqCst)), 1),
                    "the tick" => (|s| s.takes.load(Ordering::SeqCst), 10),
                    "the span's read" => (|s| s.buffered_reads.load(Ordering::SeqCst), 1),
                    _ => (|s| s.buffered_reads.load(Ordering::SeqCst), 3),
                };
                rig.until(wait, |r| load(&r.stand) >= least).await;
                let want = match wait {
                    "the span's read" => End::Stopped(Stop::Budget),
                    "the span's tick" => End::Stopped(Stop::Deadline),
                    _ if pump => End::PumpEnded,
                    _ => End::SessionEnd,
                };
                let at = Instant::now();
                if pump {
                    drop(rig.guard.take());
                } else {
                    rig.session_end.cancel();
                }
                let (_, state) = rig.ends(want).await;
                let took = at.elapsed();
                assert!(
                    took <= TICK + ms(10),
                    "cancelled at {wait} (pump {pump}): returned after {took:?}"
                );
                if wait.starts_with("the span") {
                    assert_eq!(state.span_end().map(|(_, how)| how), Some(SpanEnd::Cut));
                }
            }
        }
    }

    /// When `handoff()` returns, the pacer is on and capped at what is in
    /// flight, or below it where the train's cap already was.
    #[tokio::test(start_paused = true)]
    async fn a_handoff_caps_the_pacer_at_once() {
        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        let pacer = rig.stand.pacer.clone();
        assert!(pacer.is_on() && pacer.cap().is_none(), "paced, uncapped");
        rig.stand.inflight.store(3 * MSG, Ordering::SeqCst);
        rig.state.handoff();
        assert!(pacer.is_on(), "the seam never turns the pacer off");
        assert_eq!(pacer.cap(), Some(3 * MSG), "capped at what is in flight");
        assert_eq!(
            rig.state.handed().and_then(|h| h.capped),
            Some(SeamCap {
                inflight: 3 * MSG,
                cap: 3 * MSG
            })
        );
        // The seam runs at every frame: once handed, it writes nothing more.
        rig.stand.inflight.store(MSG, Ordering::SeqCst);
        rig.state.handoff();
        assert_eq!(pacer.cap(), Some(3 * MSG));
        rig.ends(End::Stopped(Stop::Ready)).await;

        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        let pacer = rig.stand.pacer.clone();
        // A cap below what is in flight, as a step steers one: it stays.
        pacer.steer(pacer.share(), Some(2 * MSG));
        rig.stand.inflight.store(3 * MSG, Ordering::SeqCst);
        rig.state.handoff();
        assert!(pacer.is_on());
        assert_eq!(pacer.cap(), Some(2 * MSG), "the least of the two");
        assert_eq!(
            rig.state.handed().and_then(|h| h.capped),
            Some(SeamCap {
                inflight: 3 * MSG,
                cap: 2 * MSG
            })
        );
        rig.ends(End::Stopped(Stop::Ready)).await;
    }

    /// The hand-off, between two steps and in a write that waits: the
    /// pacer, on when the exit begins, is off within a tick, through the one
    /// exit.
    #[tokio::test(start_paused = true)]
    async fn the_task_turns_the_pacer_off_within_a_tick_of_the_handoff() {
        for in_a_write in [false, true] {
            let rig = if in_a_write {
                start(Stand {
                    block_at: Some(6),
                    ..stand(Path::Instant)
                })
            } else {
                start(stand(Path::Silent))
            };
            rig.until("its steps", |r| {
                r.stand.takes.load(Ordering::SeqCst) >= 10 || r.stand.blocked.load(Ordering::SeqCst)
            })
            .await;
            let handed = Instant::now();
            rig.state.handoff();
            let (_, state) = rig.ends(End::Stopped(Stop::Ready)).await;
            let exit = state.exits()[0];
            assert!(exit.pacer_on, "the pacer was on when the exit began");
            let after = exit.at.duration_since(handed);
            assert!(
                after <= TICK,
                "in a write {in_a_write}: off {after:?} after"
            );
        }
    }

    /// Ruling C4's cell. The seam caps inside a step that read "not handed"
    /// before it steers: the step's pace has no cap, and the cap stays the
    /// seam's. Then the rule alone, both ways: after the seam's cap a step's
    /// cap lowers it and never raises it.
    #[tokio::test(start_paused = true)]
    async fn a_handoff_mid_step_keeps_the_cap() {
        let s = Stand {
            inflight: AtomicU64::new(2 * MSG),
            ..stand(Path::Instant)
        };
        // Take 4 is the third step's: the train runs, its pace uncapped.
        let (_, state) = start_handing_at(s, 4).ends(End::Stopped(Stop::Ready)).await;
        assert_eq!(
            state.handed().and_then(|h| h.capped),
            Some(SeamCap {
                inflight: 2 * MSG,
                cap: 2 * MSG
            })
        );
        let exit = state.exits()[0];
        assert!(exit.pacer_on);
        assert_eq!(exit.cap, Some(2 * MSG), "the step kept the seam's cap");

        let state = ProbeState::default();
        let pacer = PaceSwitch::default();
        let seam = Stand {
            inflight: AtomicU64::new(4 * MSG),
            ..stand(Path::Silent)
        };
        let meters: Arc<dyn Meters> = Arc::new(seam);
        let mut paced = one_exit::Paced::idle();
        assert!(paced.on(&state, &pacer, &meters));
        paced.steer(
            &state,
            Pace {
                share: 500,
                cap: Some(10 * MSG),
            },
        );
        state.handoff();
        assert_eq!(pacer.cap(), Some(4 * MSG), "the seam: the least of the two");
        for (cap, want) in [
            (None, 4),
            (Some(10), 4),
            (Some(4), 4),
            (Some(3), 3),
            (Some(5), 3),
            (None, 3),
            (Some(0), 0),
            (Some(1), 0),
        ] {
            paced.steer(
                &state,
                Pace {
                    share: WHOLE,
                    cap: cap.map(|c| c * MSG),
                },
            );
            assert_eq!(pacer.cap(), Some(want * MSG), "a step's cap {cap:?}");
            assert_eq!(pacer.share(), 500, "and the share stays the seam's");
        }
        let (life, _guard) = Lifetime::new(&CancellationToken::new());
        let no_window = None::<&Snapped<StandWindows>>;
        one_exit::exit(
            &state,
            &life,
            paced,
            no_window,
            End::Stopped(Stop::Ready),
            None,
        )
        .await;
        assert!(!pacer.is_on());
    }

    /// The seam writes nothing to a pacer that is off: after the train's
    /// exit, and before the pacer ever went on.
    #[tokio::test(start_paused = true)]
    async fn with_the_pacer_already_off_the_seam_writes_nothing() {
        let untouched = |p: &PaceSwitch| !p.is_on() && p.cap().is_none() && p.share() == WHOLE;
        let rig = start(stand(Path::Instant));
        rig.until("the exit", |r| r.state.outcome().is_some()).await;
        assert!(untouched(&rig.stand.pacer));
        rig.stand.inflight.store(3 * MSG, Ordering::SeqCst);
        rig.state.handoff();
        assert!(untouched(&rig.stand.pacer), "the seam wrote nothing");
        assert_eq!(rig.state.handed().map(|h| h.capped), Some(None));
        rig.ends(End::Stopped(Stop::Budget)).await;

        let rig = start(Stand {
            reach: ReachAs::Never,
            ..stand(Path::Instant)
        });
        rig.until("the association's wait", |r| {
            r.stand.asks.load(Ordering::SeqCst) >= 3
        })
        .await;
        rig.state.handoff();
        assert!(untouched(&rig.stand.pacer), "the seam wrote nothing");
        assert_eq!(rig.state.handed().map(|h| h.capped), Some(None));
        rig.ends(End::FirstFrameFirst).await;
    }

    /// Handed over before the train's first write, it writes nothing and the
    /// pacer never goes on: in the association's wait and in the channel's
    /// open. Handed over between the pacer's start and the first write, it
    /// still writes nothing, and the seam held the pacer at 0 in flight until
    /// the exit.
    #[tokio::test(start_paused = true)]
    async fn the_first_frame_before_the_first_write_writes_nothing() {
        for waiting in [ReachAs::Never, ReachAs::Ready] {
            let rig = start(Stand {
                reach: waiting,
                open: OpenAs::Never,
                ..stand(Path::Instant)
            });
            rig.until("a wait", |r| {
                r.stand.asks.load(Ordering::SeqCst) >= 3 || r.stand.opening.load(Ordering::SeqCst)
            })
            .await;
            rig.state.handoff();
            let (stand, state) = rig.ends(End::FirstFrameFirst).await;
            assert_eq!(
                (state.written(), stand.sends.load(Ordering::SeqCst)),
                (0, 0)
            );
            assert_eq!(state.paced_at(), None, "the pacer never went on");
            assert_eq!(state.first_write(), None, "no span");
            assert!(state.reading().is_none());
        }
        // Take 2 is the first step's, after the pacer went on.
        let (stand, state) = start_handing_at(stand(Path::Instant), 2)
            .ends(End::FirstFrameFirst)
            .await;
        assert_eq!(
            (state.written(), stand.sends.load(Ordering::SeqCst)),
            (0, 0)
        );
        assert!(state.paced_at().is_some());
        assert_eq!(
            state.handed().and_then(|h| h.capped),
            Some(SeamCap {
                inflight: 0,
                cap: 0
            })
        );
        assert_eq!(state.exits()[0].cap, Some(0));
    }

    /// A write that never completes ends the train `send_timeout` when what
    /// is left of D38's 2.5 s runs out, whichever write it is.
    #[tokio::test(start_paused = true)]
    async fn a_send_past_its_bound_ends_send_timeout() {
        for at in [3, 12] {
            let (stand, state) = start(Stand {
                block_at: Some(at),
                ..stand(Path::Instant)
            })
            .ends(End::SendTimeout)
            .await;
            let first = state.first_write().expect("the train wrote");
            let after = state.exits()[0].at.duration_since(first);
            assert!(
                (DEADLINE..=DEADLINE + TICK).contains(&after),
                "write {at}: ended {after:?} after the first"
            );
            let bounds = stand.bounds.lock().unwrap().clone();
            assert_eq!(bounds.len(), at as usize);
            assert_eq!(bounds[0], DEADLINE);
            assert!(bounds.windows(2).all(|w| w[1] <= w[0]), "{bounds:?}");
            assert_eq!(state.span_end().map(|(_, how)| how), Some(SpanEnd::Drained));
        }
    }

    /// At each of the machine's stops, and at the hand-off's, the pacer is
    /// still on when the exit begins, and no step found it off before.
    #[tokio::test(start_paused = true)]
    async fn a_stop_never_turns_the_pacer_off_outside_the_exit() {
        for (path, stop) in STOPS {
            let (stand, state) = start(stand(path)).ends(End::Stopped(stop)).await;
            assert!(
                state.exits()[0].pacer_on,
                "{stop:?}: on when the exit began"
            );
            assert_eq!(stand.takes_unpaced.load(Ordering::SeqCst), 0, "{stop:?}");
        }
        let (stand, state) = start_handing_at(stand(Path::Instant), 4)
            .ends(End::Stopped(Stop::Ready))
            .await;
        assert!(state.exits()[0].pacer_on);
        assert_eq!(stand.takes_unpaced.load(Ordering::SeqCst), 0);
    }

    /// D35's loop (ruling C4): a `budget` stop with bytes in flight tries
    /// the restore once a tick from the stop, and lowers the window at each
    /// refusal, until the hand-off, and tries nothing after it. The frame met
    /// a lowered window, and the restore's last refusal was `inflight`.
    #[tokio::test(start_paused = true)]
    async fn the_restore_is_tried_every_tick_until_the_handoff() {
        let rig = start(Stand {
            inflight: AtomicU64::new(3 * MSG),
            ..stand(Path::Instant)
        });
        rig.until("twenty tries", |r| r.stand.restores().len() >= 20)
            .await;
        // The count, then the hand-off, with no await between: the task
        // cannot run between them.
        let tried = rig.stand.restores().len();
        rig.state.handoff();
        let (stand, state) = rig.ends(End::Stopped(Stop::Budget)).await;
        let facts = state.facts();
        let stop = facts.stop.expect("the stop").at;
        let restores = stand.restores();
        assert_eq!(restores.len(), tried, "no restore after the hand-off");
        assert_eq!(
            stand.lowers().len(),
            tried + 1,
            "the exit's lowering, one at each refusal, and none after"
        );
        for (k, call) in restores.iter().enumerate() {
            assert_eq!(call.at, stop + TICK * k as u32, "try {k}: one a tick");
            let inflight = Asked::Restore(Err(RestoreRefusal::InFlight));
            assert_eq!(call.asked, inflight, "try {k}");
        }
        assert_eq!(facts.reset, Some(Reset::Lowered));
        assert_eq!(facts.reset_refusal, Some(RestoreRefusal::InFlight));
        assert_eq!(facts.restored_at, None);
    }

    /// With bytes in flight for good and no hand-off, the loop gives up at
    /// its bound: the last try within a tick of the stop and `RESTORE_FOR`,
    /// the task ended there, and the refusal is the restore's last.
    #[tokio::test(start_paused = true)]
    async fn the_restore_gives_up_at_its_bound() {
        let (stand, state) = start(Stand {
            inflight: AtomicU64::new(3 * MSG),
            ..stand(Path::Instant)
        })
        .ends(End::Stopped(Stop::Budget))
        .await;
        let ended = Instant::now();
        let facts = state.facts();
        let bound = facts.stop.expect("the stop").at + RESTORE_FOR;
        assert_eq!(facts.reset, Some(Reset::GaveUp));
        assert_eq!(facts.reset_refusal, Some(RestoreRefusal::InFlight));
        let last = stand.restores().last().expect("tries").at;
        assert!(
            (bound - TICK..bound).contains(&last),
            "the last try {:?} before the bound",
            bound - last
        );
        assert_eq!(ended, bound, "the task ended at the bound");
        assert_eq!(state.handed(), None);
    }

    /// Ruling C4, item 3: at each end that comes after the pacer's start
    /// (C8's table, as `every_end_turns_the_pacer_off` reaches it), the exit
    /// writes its lowering with the pacer still on, then turns the pacer off.
    /// At each end before it no lowering is tried, and the pacer never went
    /// on: before the snapshot, and at a hand-off between the snapshot and
    /// the pacer's start, which met the window with the pacer off.
    #[tokio::test(start_paused = true)]
    async fn every_end_lowers_before_the_pacer_goes_off() {
        let mut after = Vec::new();
        for (path, stop) in STOPS {
            after.push(start(stand(path)).ends(End::Stopped(stop)).await);
        }
        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        rig.state.handoff();
        after.push(rig.ends(End::Stopped(Stop::Ready)).await);
        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        rig.session_end.cancel();
        after.push(rig.ends(End::SessionEnd).await);
        let mut rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        drop(rig.guard.take());
        after.push(rig.ends(End::PumpEnded).await);
        let failing = Stand {
            fail_at: Some(3),
            ..stand(Path::Instant)
        };
        after.push(start(failing).ends(End::SendFailed).await);
        let waiting = Stand {
            block_at: Some(3),
            ..stand(Path::Instant)
        };
        after.push(start(waiting).ends(End::SendTimeout).await);
        let rig = start(stand(Path::Silent));
        rig.until("the first write", rig.first_write()).await;
        rig.stand.alive.store(false, Ordering::SeqCst);
        after.push(rig.ends(End::Gone).await);
        // Take 2 is the first step's: after the snapshot and the pacer's start.
        let handed = start_handing_at(stand(Path::Instant), 2);
        after.push(handed.ends(End::FirstFrameFirst).await);
        for (s, state) in &after {
            let end = state.outcome();
            let first = s.calls().into_iter().find(|c| c.asked != Asked::Snapshot);
            let first = first.unwrap_or_else(|| panic!("{end:?}: no lowering"));
            let Asked::Lower(Ok(lowered)) = first.asked else {
                panic!("{end:?}: the exit's lowering is the first write: {first:?}");
            };
            assert!(first.pacer_on, "{end:?}: written with the pacer on");
            assert!(lowered.after <= lowered.before, "{end:?}: never raised");
            assert_eq!(state.facts().exit_lowering, Some(Ok(lowered)), "{end:?}");
            let off = state.facts().unpaced_at.expect("the pacer went off");
            assert!(first.at <= off, "{end:?}: then the pacer off");
        }

        let mut before = Vec::new();
        let never = Stand {
            reach: ReachAs::Never,
            ..stand(Path::Instant)
        };
        before.push(start(never).ends(End::NoAssociation).await);
        for open in [OpenAs::Never, OpenAs::Refused] {
            let closed = Stand {
                open,
                ..stand(Path::Instant)
            };
            before.push(start(closed).ends(End::NoChannel).await);
        }
        let held = Stand {
            snap: SnapAs::Never,
            ..stand(Path::Instant)
        };
        before.push(start(held).ends(End::NoSnapshot).await);
        let gone = [
            Stand {
                reach: ReachAs::Gone,
                ..stand(Path::Instant)
            },
            Stand {
                open: OpenAs::Gone,
                ..stand(Path::Instant)
            },
            Stand {
                snap: SnapAs::Gone,
                ..stand(Path::Instant)
            },
        ];
        for s in gone {
            before.push(start(s).ends(End::Gone).await);
        }
        let waits: [Wait; 3] = [
            (
                "the handles' wait",
                Stand {
                    reach: ReachAs::Never,
                    ..stand(Path::Instant)
                },
                |s| s.asks.load(Ordering::SeqCst) >= 3,
            ),
            (
                "the open",
                Stand {
                    open: OpenAs::Never,
                    ..stand(Path::Instant)
                },
                |s| s.opening.load(Ordering::SeqCst),
            ),
            (
                "the snapshot's wait",
                Stand {
                    snap: SnapAs::Never,
                    ..stand(Path::Instant)
                },
                |s| !s.calls().is_empty(),
            ),
        ];
        for (wait, s, waiting) in waits {
            let rig = start(s);
            rig.until(wait, |r| waiting(&r.stand)).await;
            rig.state.handoff();
            before.push(rig.ends(End::FirstFrameFirst).await);
        }
        let rig = start(Stand {
            snap: SnapAs::Never,
            ..stand(Path::Instant)
        });
        rig.until("the snapshot's wait", |r| !r.stand.calls().is_empty())
            .await;
        rig.session_end.cancel();
        before.push(rig.ends(End::SessionEnd).await);
        // Take 1 is the train's size: after the snapshot, before the pacer's
        // start. A hand-off there met the window with the pacer off.
        let handed = start_handing_at(stand(Path::Instant), 1);
        before.push(handed.ends(End::FirstFrameFirst).await);
        for (s, state) in &before {
            let end = state.outcome();
            let calls = s.calls();
            assert!(
                calls.iter().all(|c| c.asked == Asked::Snapshot),
                "{end:?}: no lowering tried: {calls:?}"
            );
            assert_eq!(state.paced_at(), None, "{end:?}: the pacer never went on");
            let facts = state.facts();
            assert_eq!(
                (facts.exit_lowering, facts.unpaced_at),
                (None, None),
                "{end:?}"
            );
        }
    }

    /// D35: a stop that drains before the hand-off is restored, one try a
    /// tick and the window lowered at each refusal. The task then waits for
    /// the hand-off and tries nothing, so the line can time the first frame
    /// against the stop. With the pacer off the seam writes nothing to it,
    /// and reads the window the restore wrote.
    #[tokio::test(start_paused = true)]
    async fn a_drained_stop_before_the_handoff_restores() {
        let rig = start(Stand {
            inflight: AtomicU64::new(3 * MSG),
            drain: MSG,
            ..stand(Path::Instant)
        });
        rig.until("the restore", |r| r.state.facts().restored_at.is_some())
            .await;
        tokio::time::sleep(ms(40)).await;
        let calls = rig.stand.calls().len();
        rig.state.handoff();
        let handed = Instant::now();
        let untouched = |p: &PaceSwitch| !p.is_on() && p.cap().is_none() && p.share() == WHOLE;
        assert!(
            untouched(&rig.stand.pacer),
            "the seam wrote nothing to the pacer"
        );
        let (stand, state) = rig.ends(End::Stopped(Stop::Budget)).await;
        assert_eq!(Instant::now(), handed, "the task ended at the hand-off");
        assert_eq!(
            stand.calls().len(),
            calls,
            "nothing tried after the restore"
        );
        let facts = state.facts();
        let stop = facts.stop.expect("the stop").at;
        let restores: Vec<_> = stand
            .restores()
            .iter()
            .map(|c| (c.at - stop, c.asked))
            .collect();
        let inflight = Asked::Restore(Err(RestoreRefusal::InFlight));
        let restored = Asked::Restore(Ok(()));
        assert_eq!(
            restores,
            [(ms(0), inflight), (ms(1), inflight), (ms(2), restored)]
        );
        assert_eq!(facts.restored_at, Some(stop + ms(2)));
        assert_eq!(
            (facts.reset, facts.reset_refusal),
            (Some(Reset::Restored), None)
        );
        assert_eq!(state.handed().map(|h| h.capped), Some(None));
        assert_eq!(facts.first_frame_after, Some(Offset::After(handed - stop)));
        let window = Some(SNAP.cwnd);
        assert_eq!(
            facts.cwnd_at_handoff, window,
            "the window the restore wrote"
        );
        assert_eq!(facts.snapshot, Some(SNAP));
        assert_eq!(facts.start.map(|g| g.ssthresh), Some(SNAP.ssthresh));
        assert_eq!(facts.message_len, Some(MSG as usize));
        assert!(facts.trials.is_some());
    }

    /// Ruling C4, item 2: the window follows the drain down. With what is in
    /// flight falling two messages a tick, each lowering leaves the least of
    /// the last one and what is in flight, never under the snapshot's; once
    /// nothing is in flight the window is the snapshot's, and the restore
    /// runs.
    #[tokio::test(start_paused = true)]
    async fn the_window_follows_the_drain() {
        let (stand, state) = start(Stand {
            inflight: AtomicU64::new(20 * MSG),
            drain: 2 * MSG,
            ..stand(Path::Instant)
        })
        .ends(End::Stopped(Stop::Budget))
        .await;
        let lowered: Vec<u32> = stand
            .lowers()
            .iter()
            .map(|c| match c.asked {
                Asked::Lower(Ok(lowered)) => lowered.after,
                other => panic!("a lowering refused: {other:?}"),
            })
            .collect();
        // The exit's at 20 messages in flight, then the loop's at 18, 16, ...
        // and 2, which is under the snapshot's window.
        let msg = MSG as u32;
        let want: Vec<u32> = (1..=10)
            .rev()
            .map(|k| (2 * k * msg).max(SNAP.cwnd))
            .collect();
        assert_eq!(lowered, want);
        assert!(lowered.windows(2).all(|w| w[1] <= w[0]), "{lowered:?}");
        let calls = stand.calls();
        let restored = calls
            .iter()
            .position(|c| c.asked == Asked::Restore(Ok(())))
            .expect("the restore");
        let last = Asked::Lower(Ok(Lowered {
            before: 2 * 2 * msg,
            after: SNAP.cwnd,
        }));
        assert_eq!(
            calls[restored - 1].asked,
            last,
            "the snapshot's window, then"
        );
        assert_eq!(stand.cwnd.load(Ordering::SeqCst), SNAP.cwnd);
        assert_eq!(state.facts().reset, Some(Reset::Restored));
    }

    /// Ruling C4, item 2: a lowering that finds the association's lock held
    /// is tried again each tick, within `LOWER_WAIT`, the pacer on until it
    /// ends. Held three ticks, it is written at the fourth, and the pacer
    /// goes off at once; held past the bound, nothing is written and the
    /// pacer goes off at the bound, which with the frame handed over is
    /// `skipped_busy`. A session's end stops the retries after one try.
    #[tokio::test(start_paused = true)]
    async fn a_busy_lowering_is_tried_each_tick_within_its_bound() {
        let busy = Asked::Lower(Err(RestoreRefusal::Busy));
        // Take 4 is the third step's: the frame is handed over with the
        // pacer on, and the train stops `ready`.
        {
            let s = Stand {
                busy: AtomicU32::new(3),
                ..stand(Path::Instant)
            };
            let (s, state) = start_handing_at(s, 4).ends(End::Stopped(Stop::Ready)).await;
            let facts = state.facts();
            let stop = facts.stop.expect("the stop").at;
            let lowers: Vec<_> = s
                .lowers()
                .iter()
                .map(|c| (c.at - stop, c.asked, c.pacer_on))
                .collect();
            let wrote = Asked::Lower(Ok(Lowered {
                before: GROWN,
                after: SNAP.cwnd,
            }));
            assert_eq!(
                lowers,
                [
                    (ms(0), busy, true),
                    (ms(1), busy, true),
                    (ms(2), busy, true),
                    (ms(3), wrote, true)
                ]
            );
            assert_eq!(facts.unpaced_at, Some(stop + ms(3)), "off right after");
            assert_eq!(
                (facts.reset, facts.reset_refusal),
                (Some(Reset::Lowered), None)
            );
        }
        {
            let s = Stand {
                busy: AtomicU32::new(u32::MAX),
                ..stand(Path::Instant)
            };
            let (s, state) = start_handing_at(s, 4).ends(End::Stopped(Stop::Ready)).await;
            let facts = state.facts();
            let stop = facts.stop.expect("the stop").at;
            let lowers: Vec<_> = s
                .lowers()
                .iter()
                .map(|c| (c.at - stop, c.asked, c.pacer_on))
                .collect();
            let want: Vec<_> = (0..=10).map(|k| (ms(k), busy, true)).collect();
            assert_eq!(lowers, want, "one a tick, to the bound");
            assert_eq!(
                facts.unpaced_at,
                Some(stop + LOWER_WAIT),
                "off at the bound"
            );
            assert_eq!(facts.lowerings, 0, "nothing written");
            assert_eq!(facts.exit_lowering, Some(Err(RestoreRefusal::Busy)));
            assert_eq!(
                (facts.reset, facts.reset_refusal),
                (Some(Reset::SkippedBusy), Some(RestoreRefusal::Busy))
            );
            let grown = Some(GROWN);
            assert_eq!(
                facts.cwnd_at_handoff, grown,
                "the train's window, at the off"
            );
        }
        let rig = start(Stand {
            busy: AtomicU32::new(u32::MAX),
            ..stand(Path::Silent)
        });
        rig.until("the first write", rig.first_write()).await;
        rig.session_end.cancel();
        let (s, state) = rig.ends(End::SessionEnd).await;
        let lowers = s.lowers();
        assert_eq!(lowers.len(), 1, "a session's end has still tried once");
        let facts = state.facts();
        assert_eq!(facts.unpaced_at, Some(lowers[0].at));
        assert_eq!(
            (facts.reset, facts.reset_refusal),
            (Some(Reset::NotTried), None)
        );
    }

    /// The snapshot's wait races the token, the hand-off and its bound: a
    /// lock held throughout ends `no_snapshot` at `NO_SNAPSHOT`, a gone
    /// association `gone`, a hand-off in the wait `first_frame_first`, and a
    /// session's end `session_end`, at once. In each the pacer never went on
    /// and nothing was written. A snapshot that comes is taken once, before
    /// the train's first write.
    #[tokio::test(start_paused = true)]
    async fn the_snapshot_is_bounded() {
        let held = || Stand {
            snap: SnapAs::Never,
            ..stand(Path::Instant)
        };
        let mut ended = Vec::new();
        {
            let (s, state) = start(held()).ends(End::NoSnapshot).await;
            let asked = s.calls()[0];
            assert_eq!(asked.asked, Asked::Snapshot);
            let after = state.exits()[0].at - asked.at;
            assert_eq!(after, NO_SNAPSHOT, "at its bound");
            ended.push((s, state));
        }
        let gone = Stand {
            snap: SnapAs::Gone,
            ..stand(Path::Instant)
        };
        ended.push(start(gone).ends(End::Gone).await);
        let rig = start(held());
        rig.until("the snapshot's wait", |r| !r.stand.calls().is_empty())
            .await;
        rig.state.handoff();
        ended.push(rig.ends(End::FirstFrameFirst).await);
        let rig = start(held());
        rig.until("the snapshot's wait", |r| !r.stand.calls().is_empty())
            .await;
        rig.session_end.cancel();
        let at = Instant::now();
        ended.push(rig.ends(End::SessionEnd).await);
        assert_eq!(Instant::now(), at, "at once");
        for (s, state) in &ended {
            let end = state.outcome();
            assert_eq!(state.paced_at(), None, "{end:?}: the pacer never went on");
            let wrote = (state.written(), s.sends.load(Ordering::SeqCst));
            assert_eq!(wrote, (0, 0), "{end:?}");
            assert_eq!(state.facts().snapshot, None, "{end:?}");
            assert_eq!(s.calls().len(), 1, "{end:?}: the snapshot's call alone");
        }
        let (s, state) = start(stand(Path::Instant))
            .ends(End::Stopped(Stop::Budget))
            .await;
        let calls = s.calls();
        let snapshots = calls.iter().filter(|c| c.asked == Asked::Snapshot);
        assert_eq!(snapshots.count(), 1, "one snapshot");
        assert_eq!(calls[0].asked, Asked::Snapshot, "before any other call");
        let found = state.facts().snapshot;
        assert_eq!(found, Some(SNAP), "before the first write grew the window");
    }

    /// `cwnd_at_handoff`, the window the first frame meets at its release:
    /// with the pacer on at the hand-off, the window at the exit's `off`,
    /// which its lowering left; with the pacer off, the seam's own read; and
    /// none without a hand-off before the task's end, after which a hand-off
    /// records nothing. Beside it, the losses from the stop to the span's
    /// end, and the span.
    #[tokio::test(start_paused = true)]
    async fn the_window_at_the_release_is_recorded() {
        {
            let rig = start(Stand {
                inflight: AtomicU64::new(5 * MSG),
                ..stand(Path::Silent)
            });
            rig.until("the first write", rig.first_write()).await;
            rig.state.handoff();
            let handed = rig.state.handed().expect("handed");
            assert!(handed.capped.is_some(), "the pacer was on");
            let (_, state) = rig.ends(End::Stopped(Stop::Ready)).await;
            let facts = state.facts();
            let lowered = Lowered {
                before: GROWN,
                after: 5 * MSG as u32,
            };
            assert_eq!(facts.exit_lowering, Some(Ok(lowered)));
            let at_off = Some(lowered.after);
            assert_eq!(facts.cwnd_at_handoff, at_off, "the window at the off");
            let stop = facts.stop.expect("the stop").at;
            assert!(handed.at <= stop, "the frame came first");
            let first_frame = Some(Offset::between(stop, handed.at));
            assert_eq!(facts.first_frame_after, first_frame);
        }
        {
            let rig = start(stand(Path::Instant));
            rig.until("the restore", |r| r.state.facts().restored_at.is_some())
                .await;
            // The window moved after the restore: the seam reads it as it is.
            rig.stand.cwnd.store(7_777, Ordering::SeqCst);
            rig.state.handoff();
            let (_, state) = rig.ends(End::Stopped(Stop::Budget)).await;
            assert_eq!(state.facts().cwnd_at_handoff, Some(7_777));
            assert_eq!(state.handed().map(|h| h.capped), Some(None));
        }
        let rig = start(stand(Path::Silent));
        rig.until("the exit", |r| r.state.outcome().is_some()).await;
        rig.stand.fast_retransmits.fetch_add(2, Ordering::SeqCst);
        rig.stand.t3_expiries.fetch_add(1, Ordering::SeqCst);
        let (_, state) = rig.ends(End::Stopped(Stop::Deadline)).await;
        let facts = state.facts();
        assert_eq!(facts.reset, Some(Reset::Restored));
        assert_eq!(facts.cwnd_at_handoff, None, "no hand-off");
        assert_eq!(facts.first_frame_after, None);
        assert_eq!(facts.losses_after_stop, Some((2, 1)), "from the stop on");
        assert_eq!(facts.span, Some(SPAN), "the span's bound");
        state.handoff();
        let facts = state.facts();
        let after_end = (facts.cwnd_at_handoff, facts.first_frame_after);
        assert_eq!(after_end, (None, None), "a hand-off after the end");
    }

    /// The line reads the task's state as the task recorded it (4b-4). A
    /// `budget` stop with bytes out, then a hand-off after the stop: a ran
    /// line whose end, `reset`, refusal, window at the release, bytes written
    /// and first frame after the stop are the state's. A `ready` stop: the
    /// frame came first, and the line counts what the task wrote, not what
    /// the train asked for. A `first_frame_first` end: a skip line.
    #[tokio::test(start_paused = true)]
    async fn the_line_reads_the_state_as_recorded() {
        use super::line_tests::{ctx, fields, one};
        let value = |got: &[(String, String)], name: &str| -> String {
            let field = got.iter().find(|(n, _)| n == name);
            field
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {name}"))
        };
        {
            let rig = start(Stand {
                inflight: AtomicU64::new(3 * MSG),
                ..stand(Path::Instant)
            });
            rig.until("ten tries", |r| r.stand.restores().len() >= 10)
                .await;
            rig.state.handoff();
            let (_, state) = rig.ends(End::Stopped(Stop::Budget)).await;
            let facts = state.facts();
            let got = fields(&one(&TrainLine::of(ctx(), &state).expect("an outcome")));
            assert_eq!(value(&got, "ran"), "true");
            assert_eq!(value(&got, "end"), "stopped");
            assert_eq!(value(&got, "stop"), "budget");
            assert_eq!(facts.reset, Some(Reset::Lowered));
            assert_eq!(value(&got, "reset"), "lowered");
            assert_eq!(facts.reset_refusal, Some(RestoreRefusal::InFlight));
            assert_eq!(value(&got, "reset_refusal"), "inflight");
            let cwnd = facts.cwnd_at_handoff.expect("the window at the release");
            assert_eq!(value(&got, "cwnd_at_handoff"), cwnd.to_string());
            assert!(state.written() > 0);
            assert_eq!(value(&got, "written"), state.written().to_string());
            let Some(Offset::After(after)) = facts.first_frame_after else {
                panic!("{:?}: the frame after the stop", facts.first_frame_after);
            };
            assert!(after >= TICK, "{after:?}");
            let after_ms = value(&got, "first_frame_after_ms");
            assert_eq!(after_ms, after.as_millis().to_string());
        }
        {
            let (_, state) = start_handing_at(stand(Path::Instant), 4)
                .ends(End::Stopped(Stop::Ready))
                .await;
            let asked = state.reading().expect("the stop's reading").written_bytes;
            let got = fields(&one(&TrainLine::of(ctx(), &state).expect("an outcome")));
            assert_eq!(value(&got, "stop"), "ready");
            let ms: i64 = value(&got, "first_frame_after_ms")
                .parse()
                .expect("a number");
            assert!(ms <= 0, "the frame came first: {ms}");
            let written = state.written();
            assert!(written < asked, "the last step's bytes were never written");
            assert_eq!(value(&got, "written"), written.to_string());
        }
        let (_, state) = start_handing_at(stand(Path::Instant), 2)
            .ends(End::FirstFrameFirst)
            .await;
        let line = TrainLine::of(ctx(), &state).expect("an outcome");
        let skipped = TrainLine::skipped(ctx(), Why::Ended(End::FirstFrameFirst));
        assert_eq!(line, skipped);
        let got = fields(&one(&line));
        assert_eq!(value(&got, "ran"), "false");
        assert_eq!(value(&got, "why"), "first_frame_first");
    }

    pub(super) async fn peer() -> Arc<RTCPeerConnection> {
        Arc::new(
            // #4500 — loopback only.
            crate::test_net::api()
                .new_peer_connection(RTCConfiguration::default())
                .await
                .expect("a peer connection"),
        )
    }

    /// Closes both peers, as a session's end does, then drops them.
    pub(super) async fn close(viewer: Arc<RTCPeerConnection>, device: Arc<RTCPeerConnection>) {
        let _ = viewer.close().await;
        let _ = device.close().await;
    }

    /// A viewer and a device in this process, connected as `peer.rs`'s
    /// `Pair` connects them (every candidate in the SDP) and the viewer's
    /// `video` channel open. The viewer's end of each channel the device
    /// opens comes on the receiver.
    pub(super) async fn connected() -> (
        Arc<RTCPeerConnection>,
        Arc<RTCPeerConnection>,
        mpsc::UnboundedReceiver<Arc<RTCDataChannel>>,
    ) {
        let (viewer, device) = (peer().await, peer().await);
        let video = viewer
            .create_data_channel("video", None)
            .await
            .expect("a data channel");
        let (opened_tx, opened) = mpsc::unbounded_channel();
        viewer.on_data_channel(Box::new(move |dc| {
            let _ = opened_tx.send(dc);
            Box::pin(async {})
        }));
        let offer = viewer.create_offer(None).await.expect("an offer");
        let mut gathered = viewer.gathering_complete_promise().await;
        viewer
            .set_local_description(offer)
            .await
            .expect("the offer");
        let _ = gathered.recv().await;
        let offer = viewer.local_description().await.expect("a local offer");
        device
            .set_remote_description(offer)
            .await
            .expect("the offer");
        let answer = device.create_answer(None).await.expect("an answer");
        let mut gathered = device.gathering_complete_promise().await;
        device
            .set_local_description(answer)
            .await
            .expect("the answer");
        let _ = gathered.recv().await;
        let answer = device.local_description().await.expect("a local answer");
        viewer
            .set_remote_description(answer)
            .await
            .expect("the answer");
        let by = Instant::now() + Duration::from_secs(30);
        while video.ready_state() != RTCDataChannelState::Open {
            assert!(Instant::now() < by, "the pair never connected");
            tokio::time::sleep(ms(10)).await;
        }
        (viewer, device, opened)
    }

    /// The session's link, its probe channel's third write parked at a gate
    /// the cell opens.
    struct Gated {
        link: PeerLink,
        gate: Arc<watch::Sender<bool>>,
        parked: Arc<AtomicBool>,
    }

    struct GatedWriter {
        probe: Arc<RTCDataChannel>,
        gate: Arc<watch::Sender<bool>>,
        parked: Arc<AtomicBool>,
        writes: AtomicU32,
    }

    impl Link for Gated {
        type Writer = GatedWriter;
        type Windows = WindowHandle;
        type Control = RTCDataChannel;

        fn handles(&self) -> Reach<Handles<WindowHandle>> {
            self.link.handles()
        }

        async fn open_probe(&self) -> Result<GatedWriter, Unopened> {
            Ok(GatedWriter {
                probe: self.link.open_probe().await?,
                gate: Arc::clone(&self.gate),
                parked: Arc::clone(&self.parked),
                writes: AtomicU32::new(0),
            })
        }

        fn alive(&self) -> bool {
            self.link.alive()
        }

        fn control(&self) -> Option<Weak<RTCDataChannel>> {
            self.link.control()
        }

        async fn pair(&self) -> Option<RTCIceCandidatePair> {
            self.link.pair().await
        }
    }

    impl ProbeWriter for GatedWriter {
        async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
            if self.writes.fetch_add(1, Ordering::SeqCst) == 2 {
                let mut open = self.gate.subscribe();
                self.parked.store(true, Ordering::SeqCst);
                let _ = open.wait_for(|open| *open).await;
            }
            self.probe.send_within(message, bound).await
        }

        async fn buffered(&self) -> usize {
            self.probe.buffered().await
        }
    }

    /// R11: the session's connection closes and drops while the task runs,
    /// and the task held nothing that kept it alive. Waiting for an
    /// association (the pair never connects), it ends `gone` at its next
    /// tick. In a write (the third, parked at a gate), it ends `send_failed`:
    /// a peer's `close()` closes its data channels first, so the write fails
    /// before the task's next tick could find the peer gone.
    /// It takes 4a's turn: no timed cell may run beside its peers.
    #[tokio::test]
    async fn the_task_holds_no_strong_peer() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let (viewer, device) = (peer().await, peer().await);
        let state = Arc::new(ProbeState::default());
        let session_end = CancellationToken::new();
        let (life, _guard) = Lifetime::new(&session_end);
        let task = tokio::spawn(run(PeerLink::new(&device), Arc::clone(&state), life));
        tokio::time::sleep(ms(50)).await;
        let weak = Arc::downgrade(&device);
        close(viewer, device).await;
        assert!(
            weak.upgrade().is_none(),
            "the session's drop freed the peer"
        );
        assert!(!task.is_finished(), "while the task still waited");
        let end = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the task ended")
            .expect("the task did not panic");
        assert_eq!(end, End::Gone);
        assert_eq!(state.paced_at(), None);

        let (viewer, device, _opened) = connected().await;
        let gate = Arc::new(watch::channel(false).0);
        let parked = Arc::new(AtomicBool::new(false));
        let state = Arc::new(ProbeState::default());
        let (life, _guard) = Lifetime::new(&session_end);
        let link = Gated {
            link: PeerLink::new(&device),
            gate: Arc::clone(&gate),
            parked: Arc::clone(&parked),
        };
        let task = tokio::spawn(run(link, Arc::clone(&state), life));
        let by = Instant::now() + Duration::from_secs(30);
        while !parked.load(Ordering::SeqCst) {
            assert!(Instant::now() < by, "the train never wrote a third message");
            tokio::time::sleep(ms(5)).await;
        }
        let pacer = device.sctp().pacer().expect("the association's pacer");
        assert!(pacer.is_on(), "the train paces");
        let weak = Arc::downgrade(&device);
        close(viewer, device).await;
        assert!(
            weak.upgrade().is_none(),
            "the session's drop freed the peer"
        );
        assert!(!task.is_finished(), "while the task still wrote");
        gate.send_replace(true);
        let end = tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the task ended")
            .expect("the task did not panic");
        assert_eq!(end, End::SendFailed);
        assert!(!pacer.is_on());
        assert_eq!(state.outcome(), Some(End::SendFailed));
    }

    /// D34: `rc-probe` is ordered and reliable at both ends, and every
    /// message the task's writer writes arrives once, in the order written.
    /// It takes 4a's turn: no timed cell may run beside its peers.
    #[tokio::test]
    async fn the_probe_channel_is_ordered_and_reliable() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let (viewer, device, mut opened) = connected().await;
        let probe =
            tokio::time::timeout(Duration::from_secs(10), PeerLink::new(&device).open_probe())
                .await
                .expect("opened in time")
                .expect("opened");
        let far = tokio::time::timeout(Duration::from_secs(10), opened.recv())
            .await
            .expect("the viewer heard of it in time")
            .expect("the viewer's end");
        for (end, dc) in [("the device", &probe), ("the viewer", &far)] {
            assert_eq!(dc.label(), PROBE_LABEL, "{end}");
            assert!(dc.ordered(), "{end}: ordered");
            assert_eq!(
                (dc.max_retransmits(), dc.max_packet_lifetime()),
                (None, None),
                "{end}: reliable"
            );
        }
        let (heard_tx, mut heard) = mpsc::unbounded_channel();
        far.on_message(Box::new(move |m| {
            let _ = heard_tx.send(m.data.to_vec());
            Box::pin(async {})
        }));
        for i in 0..200u32 {
            let message = Bytes::from(i.to_be_bytes().to_vec());
            probe
                .send_within(&message, Duration::from_secs(5))
                .await
                .expect("written");
        }
        for i in 0..200u32 {
            let m = tokio::time::timeout(Duration::from_secs(10), heard.recv())
                .await
                .expect("in time")
                .expect("a message");
            assert_eq!(m, i.to_be_bytes(), "message {i}");
        }
        let by = Instant::now() + Duration::from_secs(10);
        while probe.buffered().await > 0 {
            assert!(Instant::now() < by, "never acknowledged");
            tokio::time::sleep(ms(5)).await;
        }
        close(viewer, device).await;
    }

    /// The file as the pins read it.
    fn source() -> String {
        include_str!("media_probe.rs").replace("\r\n", "\n")
    }

    /// Whether `src` calls a function named `name`.
    fn calls(src: &str, name: &str) -> bool {
        let call = format!("{name}(");
        src.match_indices(&call)
            .any(|(i, _)| !src[..i].ends_with(|c: char| c.is_alphanumeric() || c == '_'))
    }

    /// R9: the task never creates a session's counters. A session's
    /// telemetry creates them where they are asked for, and only its `peek`
    /// creates nothing; 4b-3 asks for none at all. (Each needle is built from
    /// parts, so this file never spells it.)
    #[test]
    fn the_task_never_creates_session_counters() {
        let src = source();
        let name = ["count", "ers"].concat();
        for needle in [
            ["session_telemetry::", &name].concat(),
            [&name, " as"].concat(),
        ] {
            assert!(!src.contains(&needle), "{needle}");
        }
        assert!(!calls(&src, &name), "a call of {name}");
    }

    /// R17, ruling Q12: the task polls the probe's buffered amount, and
    /// registers no buffered-amount-low handler, nor a threshold for one, on
    /// any channel.
    #[test]
    fn the_probe_registers_no_buffered_amount_low_handler() {
        let src = source();
        for needle in [
            ["on_buffered", "_amount_low"].concat(),
            ["buffered_amount", "_low_threshold"].concat(),
        ] {
            assert!(!src.contains(&needle), "{needle}");
        }
    }

    /// R35, ruling Q14: the task's constants live in code and none is a
    /// knob. The file's one environment read is its switch's (4b-7): once,
    /// in `mode`, and never in another function, a comment or a test.
    #[test]
    fn media_probe_reads_no_env_but_its_switch() {
        let src = source();
        let read = ["node", "_env("].concat();
        let body = &src[src
            .find("\npub fn mode() -> Mode {\n")
            .expect("the switch's reader")..];
        let body = &body[..body.find("\n}\n").expect("its end")];
        assert!(body.contains(&read), "{read} in mode");
        assert_eq!(
            src.matches(&read).count(),
            1,
            "{read}: the switch's one read"
        );
        for needle in [
            ["node", "_env_os("].concat(),
            ["env::", "flag("].concat(),
            ["env::", "var("].concat(),
            ["env::", "var_os("].concat(),
            ["env::", "vars("].concat(),
            ["env", "!("].concat(),
        ] {
            assert!(!src.contains(&needle), "{needle}");
        }
    }

    /// The measurement (D44): the task, on `shaped_link`, on 4a's runner's
    /// cells.
    mod beside_4a {
        use std::sync::atomic::AtomicU32;

        use webrtc::sctp::association::Association;
        use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
        use webrtc::sctp::stream::Stream;

        use super::*;
        use crate::media_delivery::shaped_link::{self, HostStall, OpenPath, StallSlot};

        /// 4a's host stall (`media_train::cells::STALL`).
        const STALL: Duration = Duration::from_millis(crate::media_train::cells::STALL);

        /// One of 4a's cells (`media_train::cells::Cell`), without its noise.
        #[derive(Debug, Clone, Copy)]
        struct Cell {
            bps: u64,
            rtt: Duration,
            queue: Duration,
            path: OpenPath,
            window: u32,
            ready_after: Option<Duration>,
            stall_at: Option<Duration>,
        }

        impl Cell {
            fn grid(bps: u64, rtt_ms: u64, path: OpenPath) -> Self {
                Self {
                    bps,
                    rtt: ms(rtt_ms),
                    queue: Duration::from_secs(1),
                    path,
                    window: 0,
                    ready_after: None,
                    stall_at: None,
                }
            }

            fn shallow(path: OpenPath) -> Self {
                Self {
                    queue: ms(20),
                    ..Self::grid(8_000_000, 80, path)
                }
            }

            fn peer_window(path: OpenPath) -> Self {
                Self {
                    window: 64 * 1024,
                    ..Self::grid(50_000_000, 80, path)
                }
            }

            fn ready_early(rtt_ms: u64, path: OpenPath) -> Self {
                Self {
                    ready_after: Some(ms(300)),
                    ..Self::grid(8_000_000, rtt_ms, path)
                }
            }

            fn stalled(self, at_ms: u64) -> Self {
                Self {
                    stall_at: Some(ms(at_ms)),
                    ..self
                }
            }

            fn payload_bps(&self) -> u64 {
                self.bps * 1_200 / 1_228
            }
        }

        /// What the task read on a cell, and what the link saw.
        struct Measured {
            end: End,
            reading: Option<Reading>,
            written: u64,
            peak_queue: Duration,
            tail_drops: u64,
            drained: bool,
            window: u32,
            cwnd: u32,
            span: Option<(Duration, SpanEnd)>,
        }

        /// The association's clock and gauges, counting the steps a window
        /// held the sender at, as 4a's runner counts them.
        struct Counted {
            meters: SctpMeters,
            takes: AtomicU32,
            window: AtomicU32,
            cwnd: AtomicU32,
        }

        impl Meters for Counted {
            fn delivery(&self) -> Delivery {
                self.meters.delivery()
            }

            fn acks(&self) -> Acks {
                self.meters.acks()
            }

            fn take(&self) -> Gauges {
                let g = self.meters.take();
                let msg = u64::from(g.max_payload);
                if self.takes.fetch_add(1, Ordering::SeqCst) > 0 {
                    if g.inflight_bytes > 0
                        && u64::from(g.rwnd) < msg
                        && u64::from(g.cwnd) >= g.inflight_bytes + msg
                    {
                        self.window.fetch_add(1, Ordering::SeqCst);
                    }
                    if u64::from(g.cwnd) < g.inflight_bytes + msg {
                        self.cwnd.fetch_add(1, Ordering::SeqCst);
                    }
                }
                g
            }

            fn peek(&self) -> Gauges {
                self.meters.peek()
            }

            fn take_span(&self) -> Option<AckSample> {
                self.meters.take_span()
            }
        }

        struct Shaped {
            agent: Arc<Association>,
            meters: Arc<Counted>,
            stall: Option<(Arc<StallSlot>, Duration)>,
        }

        /// `shaped_link`'s raw stream, the measurement's writer: it arms the
        /// cell's stall at the train's first write, as 4a's runner arms it
        /// at its first step.
        struct ShapedProbe {
            stream: Arc<Stream>,
            stall: Option<(Arc<StallSlot>, Duration)>,
            armed: AtomicBool,
        }

        impl Link for Shaped {
            type Writer = ShapedProbe;
            type Windows = WindowHandle;
            type Control = RTCDataChannel;

            fn handles(&self) -> Reach<Handles<WindowHandle>> {
                Reach::Ready(Handles {
                    meters: Arc::clone(&self.meters) as Arc<dyn Meters>,
                    pacer: self.agent.pacer(),
                    windows: self.agent.windows(),
                })
            }

            async fn open_probe(&self) -> Result<ShapedProbe, Unopened> {
                let stream = self
                    .agent
                    .open_stream(1, PayloadProtocolIdentifier::Binary)
                    .await
                    .map_err(|_| Unopened::Refused)?;
                Ok(ShapedProbe {
                    stream,
                    stall: self.stall.clone(),
                    armed: AtomicBool::new(false),
                })
            }

            fn alive(&self) -> bool {
                true
            }
        }

        impl ProbeWriter for ShapedProbe {
            async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
                if let Some((slot, at)) = &self.stall
                    && !self.armed.swap(true, Ordering::SeqCst)
                {
                    slot.arm(HostStall {
                        from: std::time::Instant::now() + *at,
                        len: STALL,
                    });
                }
                match tokio::time::timeout(bound, self.stream.write(message)).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(_)) => Err(Unsent::Failed),
                    Err(_) => Err(Unsent::Timeout),
                }
            }

            async fn buffered(&self) -> usize {
                self.stream.buffered_amount()
            }
        }

        async fn measure(cell: &Cell) -> Measured {
            let _turn = crate::media_train::cells::TURN.lock().await;
            #[cfg(target_os = "windows")]
            crate::media_train::cells::keep_timer_resolution();
            #[cfg(target_os = "windows")]
            let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
            let slot = Arc::new(StallSlot::default());
            let (a, b) = match cell.stall_at {
                Some(_) => shaped_link::shaped_stalled(
                    cell.bps,
                    cell.rtt / 2,
                    cell.queue,
                    Arc::clone(&slot),
                ),
                None => shaped_link::shaped(cell.bps, cell.rtt / 2, cell.queue),
            };
            let a = Arc::new(a);
            let taken = Arc::new(AtomicU64::new(0));
            let (agent, viewer) =
                shaped_link::pair_opened(a.clone(), Arc::new(b), cell.window, cell.path, taken)
                    .await;
            let agent = Arc::new(agent);
            let clock = agent.delivery_clock();
            let acked_before = clock.read().acked_bytes;
            let meters = Arc::new(Counted {
                meters: SctpMeters::new(agent.delivery_clock(), agent.gauges()),
                takes: AtomicU32::new(0),
                window: AtomicU32::new(0),
                cwnd: AtomicU32::new(0),
            });
            let link = Shaped {
                agent: Arc::clone(&agent),
                meters: Arc::clone(&meters),
                stall: cell.stall_at.map(|at| (Arc::clone(&slot), at)),
            };
            let state = Arc::new(ProbeState::default());
            // The first frame, `ready_after` from the train's first write:
            // the seam's hand-off.
            let handing = cell.ready_after.map(|after| {
                let state = Arc::clone(&state);
                tokio::spawn(async move {
                    loop {
                        if let Some(first) = state.first_write() {
                            tokio::time::sleep_until(first + after).await;
                            state.handoff();
                            return;
                        }
                        tokio::time::sleep(TICK).await;
                    }
                })
            });
            let session_end = CancellationToken::new();
            let (life, _guard) = Lifetime::new(&session_end);
            let end = run(link, Arc::clone(&state), life).await;
            if let Some(h) = handing {
                h.abort();
            }
            let reading = state.reading();
            let written = reading
                .as_ref()
                .map_or(state.written(), |r| r.written_bytes);
            let stopped = std::time::Instant::now();
            let mut drained = false;
            while stopped.elapsed() < Duration::from_secs(30) {
                if clock.read().acked_bytes - acked_before >= written {
                    drained = true;
                    break;
                }
                tokio::time::sleep(ms(5)).await;
            }
            let span = match (state.first_write(), state.span_end()) {
                (Some(first), Some((at, how))) => Some((at.duration_since(first), how)),
                _ => None,
            };
            let measured = Measured {
                end,
                reading,
                written: state.written(),
                peak_queue: a.peak_wait(),
                tail_drops: a.tail_drops(),
                drained,
                window: meters.window.load(Ordering::SeqCst),
                cwnd: meters.cwnd.load(Ordering::SeqCst),
                span,
            };
            let _ = agent.close().await;
            let _ = viewer.close().await;
            measured
        }

        /// 4a's runner's properties (`media_train::cells::broken`).
        fn broken(cell: &Cell, m: &Measured) -> Vec<&'static str> {
            let Some(r) = &m.reading else {
                return vec!["no reading"];
            };
            let p = cell.payload_bps();
            let mut out = Vec::new();
            if r.stop.is_push_back() && r.low_bps.abs_diff(p) > p / 5 {
                out.push("P-a");
            }
            if matches!(r.stop, Stop::Budget | Stop::Deadline | Stop::Ready)
                && (!r.floor_only || r.low_bps > p + p / 5)
            {
                out.push("P-b");
            }
            if r.high_bps.is_some_and(|h| h < r.low_bps) {
                out.push("P-c");
            }
            if r.stop == Stop::Delay && m.peak_queue < ms(10) {
                out.push("P-d");
            }
            if m.peak_queue > cell.rtt.max(ms(50)) {
                out.push("P-e: queue");
            }
            if r.written_bytes > BUDGET {
                out.push("P-e: bytes");
            }
            if r.duration > DEADLINE {
                out.push("P-e: time");
            }
            if !m.drained {
                out.push("P-e: not drained");
            }
            if cell.bps == 400_000 && r.written_bytes > 64_000 {
                out.push("P-f");
            }
            if r.floor_only == r.stop.is_push_back() {
                out.push("floor-only is not the stop's");
            }
            match cell.path {
                OpenPath::CookieEcho if r.ssthresh_at_start != 0 => {
                    out.push("path C: ssthresh at the first write");
                }
                OpenPath::InitAck if r.ssthresh_at_start == 0 => {
                    out.push("path I: ssthresh at the first write");
                }
                _ => {}
            }
            out
        }

        type Extra = fn(&Cell, &Measured) -> Vec<&'static str>;

        fn none(_: &Cell, _: &Measured) -> Vec<&'static str> {
            Vec::new()
        }

        fn stops_on_loss(_: &Cell, m: &Measured) -> Vec<&'static str> {
            let Some(r) = &m.reading else {
                return vec!["no reading"];
            };
            let mut out = Vec::new();
            if r.stop != Stop::Loss {
                out.push("shallow: not a loss stop");
            }
            if r.high_bps.is_some_and(|h| h > 2 * r.low_bps) {
                out.push("shallow: high above twice low");
            }
            out
        }

        fn floor_or_loss(cell: &Cell, m: &Measured) -> Vec<&'static str> {
            match &m.reading {
                Some(r) if r.stop == Stop::Loss => stops_on_loss(cell, m),
                Some(r) if r.floor_only => Vec::new(),
                _ => vec!["shallow: push-back that is not a loss"],
            }
        }

        fn window_is_a_floor(_: &Cell, m: &Measured) -> Vec<&'static str> {
            let mut out = Vec::new();
            if m.reading
                .as_ref()
                .is_none_or(|r| !r.floor_only || r.high_bps.is_some())
            {
                out.push("window: read as push-back");
            }
            if m.window == 0 {
                out.push("window: the sender was never window-limited");
            }
            out
        }

        fn room_is_not_push_back(_: &Cell, m: &Measured) -> Vec<&'static str> {
            match m.reading.as_ref().map(|r| r.stop) {
                Some(Stop::Budget | Stop::Deadline) => Vec::new(),
                _ => vec!["P-d: a link with room did not end on budget or deadline"],
            }
        }

        fn ready_is_a_floor(_: &Cell, m: &Measured) -> Vec<&'static str> {
            let mut out = Vec::new();
            match &m.reading {
                Some(r) if r.stop == Stop::Ready && r.floor_only => {
                    if r.duration > ms(300) + 10 * TICK {
                        out.push("P-g: ran past the window");
                    }
                }
                _ => out.push("P-g: not a ready floor"),
            }
            out
        }

        fn describe(name: &str, cell: &Cell, m: &Measured) -> String {
            let span = m.span.map_or("-".to_owned(), |(d, how)| {
                format!("{} ms {how:?}", d.as_millis())
            });
            let Some(r) = &m.reading else {
                return format!(
                    "session {name}: end {} written {}; no reading; span {span}",
                    m.end.as_str(),
                    m.written
                );
            };
            let mbps = |b: u64| b as f64 / 1e6;
            format!(
                "session {name}: {} low {:.3} ({:.2}) high {} floor_only {} rounds {} \
                 written {} (sent {}) min_rtt {:?} ss0 {} fr {} t3 {} t {} ms; \
                 peak queue {:.1} ms, tail drops {}, drained {}, limited by window {} cwnd {}; \
                 end {}, span {span}",
                r.stop.as_str(),
                mbps(r.low_bps),
                r.low_bps as f64 / cell.payload_bps() as f64,
                r.high_bps
                    .map_or("-".to_owned(), |h| format!("{:.3}", mbps(h))),
                r.floor_only,
                r.rounds,
                r.written_bytes,
                m.written,
                r.min_rtt,
                r.ssthresh_at_start,
                r.fast_retransmits,
                r.t3_expiries,
                r.duration.as_millis(),
                m.peak_queue.as_secs_f64() * 1e3,
                m.tail_drops,
                m.drained,
                m.window,
                m.cwnd,
                m.end.as_str(),
            )
        }

        /// The session's runner, this task, reads what 4a's runner reads on
        /// the same cells: 4a's nine named cells and, after ruling Q19, its
        /// three stall placements that fail before any trial. Each prints its
        /// line; run 4a's cells in the same invocation to set the lines side
        /// by side (docs/rate-control.md, "In a session (4b)"). A measurement
        /// (D44): it does not gate.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn the_session_runner_reads_what_4as_runner_reads() {
            use OpenPath::{CookieEcho as C, InitAck as I};
            let cells: [(&str, Cell, Extra); 12] = [
                (
                    "path_c_a_shallow_buffer_reads_a_floor_or_stops_on_loss",
                    Cell::shallow(C),
                    floor_or_loss,
                ),
                (
                    "path_i_a_peer_window_limit_is_a_floor",
                    Cell::peer_window(I),
                    window_is_a_floor,
                ),
                (
                    "path_c_a_peer_window_limit_is_a_floor",
                    Cell::peer_window(C),
                    window_is_a_floor,
                ),
                (
                    "path_i_a_link_with_room_ends_on_budget_or_deadline",
                    Cell::grid(50_000_000, 250, I),
                    room_is_not_push_back,
                ),
                (
                    "path_c_a_link_with_room_ends_on_budget_or_deadline",
                    Cell::grid(50_000_000, 250, C),
                    room_is_not_push_back,
                ),
                (
                    "path_i_a_window_of_0_3_s_at_80_ms_reads_a_floor",
                    Cell::ready_early(80, I),
                    ready_is_a_floor,
                ),
                (
                    "path_i_a_window_of_0_3_s_at_250_ms_reads_a_floor",
                    Cell::ready_early(250, I),
                    ready_is_a_floor,
                ),
                (
                    "path_c_a_window_of_0_3_s_at_80_ms_reads_a_floor",
                    Cell::ready_early(80, C),
                    ready_is_a_floor,
                ),
                (
                    "path_c_a_window_of_0_3_s_at_250_ms_reads_a_floor",
                    Cell::ready_early(250, C),
                    ready_is_a_floor,
                ),
                (
                    "path_i_8_mbps_20_ms_stalls_before_the_cap",
                    Cell::grid(8_000_000, 20, I).stalled(250),
                    none,
                ),
                (
                    "path_i_a_shallow_buffer_stalls_before_the_cap",
                    Cell::shallow(I).stalled(1_100),
                    stops_on_loss,
                ),
                (
                    "path_c_a_peer_window_stalls_in_the_first_round",
                    Cell::peer_window(C).stalled(300),
                    window_is_a_floor,
                ),
            ];
            let mut broke = Vec::new();
            for (name, cell, extra) in cells {
                let m = measure(&cell).await;
                let mut b = broken(&cell, &m);
                b.extend(extra(&cell, &m));
                println!("{}", describe(name, &cell, &m));
                if !b.is_empty() {
                    broke.push(format!("{name}: {b:?}"));
                }
            }
            assert!(broke.is_empty(), "{broke:?}");
        }

        fn counted(agent: &Association) -> Arc<Counted> {
            Arc::new(Counted {
                meters: SctpMeters::new(agent.delivery_clock(), agent.gauges()),
                takes: AtomicU32::new(0),
                window: AtomicU32::new(0),
                cwnd: AtomicU32::new(0),
            })
        }

        /// Ruling C4 on a real association, short: the first frame is handed
        /// over while the train has bytes out, so the train stops `ready`,
        /// and the exit lowers the window to what is in flight then, never
        /// raising it, before the pacer goes off: `lowered`. The viewer's
        /// acknowledgements are held from 30 ms before the hand-off on (a
        /// stall on the agent's host), so the agent's reader is waiting from
        /// before the stop, and the link's record of that wait, read after
        /// the gauges (`ShapedConn::parked_since`), proves that no
        /// acknowledgement reached the association from before the stop to
        /// the cell's read. Only then are the exact checks made, from the
        /// stop's own gauges. Where the pacer had no more out at the stop
        /// than the snapshot's window (three chunks, not four, in some runs),
        /// the window goes to the snapshot's, whose room may send: that run
        /// makes every exact check but the in-flight one, and says so. What
        /// the exit's own records prove is checked on every run that stopped
        /// `ready`. A run whose train did not stop `ready` (a late SACK on a
        /// busy runner can end it on `delay` first), or whose reader the
        /// record does not show waiting, prints why and returns: it never
        /// fails on timing. Its assertions are outcomes, never wall-clock
        /// bounds. It takes 4a's turn: no timed cell may run beside its
        /// peers.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn a_ready_stop_with_bytes_out_is_lowered() {
            /// How long before the hand-off the stall begins: what was due
            /// to reach the agent before it is handled long before the stop.
            const QUIET: Duration = Duration::from_millis(30);
            let _turn = crate::media_train::cells::TURN.lock().await;
            #[cfg(target_os = "windows")]
            crate::media_train::cells::keep_timer_resolution();
            #[cfg(target_os = "windows")]
            let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
            let cell = Cell::ready_early(80, OpenPath::InitAck);
            let slot = Arc::new(StallSlot::default());
            let (a, b) =
                shaped_link::shaped_stalled(cell.bps, cell.rtt / 2, cell.queue, Arc::clone(&slot));
            let a = Arc::new(a);
            let taken = Arc::new(AtomicU64::new(0));
            let (agent, viewer) =
                shaped_link::pair_opened(a.clone(), Arc::new(b), cell.window, cell.path, taken)
                    .await;
            let agent = Arc::new(agent);
            let link = Shaped {
                agent: Arc::clone(&agent),
                meters: counted(&agent),
                stall: None,
            };
            let state = Arc::new(ProbeState::default());
            let session_end = CancellationToken::new();
            let (life, _guard) = Lifetime::new(&session_end);
            let task = tokio::spawn(run(link, Arc::clone(&state), life));
            let first = loop {
                if let Some(first) = state.first_write() {
                    break first;
                }
                tokio::time::sleep(TICK).await;
            };
            let ready = first + cell.ready_after.expect("a first frame");
            tokio::time::sleep_until(ready - QUIET).await;
            slot.arm(HostStall {
                from: std::time::Instant::now(),
                len: ms(500),
            });
            tokio::time::sleep_until(ready).await;
            state.handoff();
            while state.outcome().is_none() {
                tokio::time::sleep(TICK).await;
            }
            let held = agent.gauges().peek();
            let parked = a.parked_since();
            let end = tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .expect("the task ended")
                .expect("the task did not panic");
            let facts = state.facts();
            let _ = agent.close().await;
            let _ = viewer.close().await;
            if end != End::Stopped(Stop::Ready) {
                println!(
                    "a_ready_stop_with_bytes_out_is_lowered: the train ended {} ({}) before \
                     the hand-off's step, not `ready`: not this cell's case, nothing checked",
                    end.as_str(),
                    state.reading().map_or("-", |reading| reading.stop.as_str()),
                );
                return;
            }
            // What the exit's own records prove, on every run that stopped
            // `ready`.
            let snap = facts.snapshot.expect("the snapshot");
            let stop = facts.stop.expect("the stop");
            let at_stop = stop.gauges.expect("the gauges at the stop");
            let Some(Ok(lowered)) = facts.exit_lowering else {
                panic!("the exit's lowering: {:?}", facts.exit_lowering);
            };
            assert!(lowered.after <= lowered.before, "never raised: {lowered:?}");
            assert!(
                lowered.after >= lowered.before.min(snap.cwnd.max(MTU)),
                "never below the snapshot's window: {lowered:?} {snap:?}"
            );
            assert!(facts.cwnd_at_handoff.is_some(), "the window at the off");
            assert_eq!(
                (facts.reset, facts.reset_refusal),
                (Some(Reset::Lowered), None)
            );
            let raised = (facts.lowerings, facts.restored_at);
            assert_eq!(raised, (1, None), "the exit's lowering alone, no restore");
            // The exact checks, once the link's record shows the agent's
            // reader waiting from before the stop until after the read: no
            // acknowledgement moved in flight or the window since, and with
            // the window at what is in flight nothing more was sent.
            let stopped = stop.at.into_std();
            let waited = match parked {
                Some(since) if since < stopped => None,
                Some(since) => Some(format!(
                    "waiting only since {} us after the stop",
                    since.duration_since(stopped).as_micros()
                )),
                None => Some("handling a packet".to_owned()),
            };
            if let Some(why) = waited {
                println!(
                    "a_ready_stop_with_bytes_out_is_lowered: the agent's reader was {why} at the \
                     read: the exact checks are not made on this run"
                );
                return;
            }
            assert_eq!(lowered.before, at_stop.cwnd, "the window the stop read");
            let inflight = u32::try_from(at_stop.inflight_bytes).unwrap_or(u32::MAX);
            let bound = snap.cwnd.max(inflight).max(MTU);
            assert_eq!(
                lowered.after,
                bound.min(lowered.before),
                "{lowered:?} {at_stop:?}"
            );
            assert_eq!(held.cwnd, lowered.after, "nothing moved the window since");
            let at_off = Some(lowered.after);
            assert_eq!(facts.cwnd_at_handoff, at_off, "the window at the off");
            // The cell's case: bytes out past the window the train found, so
            // the window went to what was in flight and let nothing out. Where
            // the pacer's phase at 0.3 s left less out, the window went to the
            // snapshot's, and the room it left may send.
            if at_stop.inflight_bytes <= u64::from(snap.cwnd) {
                println!(
                    "a_ready_stop_with_bytes_out_is_lowered: {} bytes in flight at the stop, \
                     not past the snapshot's window of {}: lowered to it, and the room it left \
                     may send, so the in-flight check is not made on this run",
                    at_stop.inflight_bytes, snap.cwnd,
                );
                return;
            }
            assert_eq!(
                held.inflight_bytes, at_stop.inflight_bytes,
                "nothing acknowledged or sent since the stop: {held:?}"
            );
        }

        /// The restore on a cell, as the line will read it: the task's end,
        /// its facts, and the association's window read again after the
        /// restore. The first frame comes 100 ms after the restore.
        async fn restore_on(name: &str, cell: &Cell) -> (End, Facts, Option<Windows>) {
            let _turn = crate::media_train::cells::TURN.lock().await;
            #[cfg(target_os = "windows")]
            crate::media_train::cells::keep_timer_resolution();
            #[cfg(target_os = "windows")]
            let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
            let (a, b) = shaped_link::shaped(cell.bps, cell.rtt / 2, cell.queue);
            let taken = Arc::new(AtomicU64::new(0));
            let (agent, viewer) =
                shaped_link::pair_opened(Arc::new(a), Arc::new(b), cell.window, cell.path, taken)
                    .await;
            let agent = Arc::new(agent);
            let link = Shaped {
                agent: Arc::clone(&agent),
                meters: counted(&agent),
                stall: None,
            };
            let state = Arc::new(ProbeState::default());
            let again = {
                let state = Arc::clone(&state);
                let windows = agent.windows();
                tokio::spawn(async move {
                    loop {
                        if let Some(at) = state.facts().restored_at {
                            let again = windows.snapshot().await;
                            tokio::time::sleep_until(at + ms(100)).await;
                            state.handoff();
                            return again;
                        }
                        tokio::time::sleep(TICK).await;
                    }
                })
            };
            let session_end = CancellationToken::new();
            let (life, _guard) = Lifetime::new(&session_end);
            let end = run(link, Arc::clone(&state), life).await;
            let facts = state.facts();
            let again = if facts.restored_at.is_some() {
                let read = tokio::time::timeout(Duration::from_secs(5), again).await;
                read.ok().and_then(Result::ok).flatten()
            } else {
                again.abort();
                None
            };
            let stop = facts.stop.map(|stop| stop.at);
            let after_stop = |at: Option<Instant>| match (stop, at) {
                (Some(stop), Some(at)) => format!("{} ms", at.duration_since(stop).as_millis()),
                _ => "-".to_owned(),
            };
            let at_stop = facts.stop.and_then(|stop| stop.gauges);
            println!(
                "restore {name}: end {} ({}) reset {} refusal {} lowerings {} exit {:?}; \
                 inflight_at_stop {} pending_at_stop {}; restored {} and the pacer off {} \
                 after the stop; first frame after {:?}, cwnd_at_handoff {:?}; \
                 snapshot {:?}, read again {:?}; losses_after_stop {:?}, span {:?}",
                end.as_str(),
                state.reading().map_or("-", |reading| reading.stop.as_str()),
                facts.reset.map_or("-", Reset::as_str),
                facts.reset_refusal.map_or("-", |r| r.as_str()),
                facts.lowerings,
                facts.exit_lowering,
                at_stop.map_or(0, |g| g.inflight_bytes),
                at_stop.map_or(0, |g| g.pending_bytes),
                after_stop(facts.restored_at),
                after_stop(facts.unpaced_at),
                facts.first_frame_after,
                facts.cwnd_at_handoff,
                facts.snapshot,
                again,
                facts.losses_after_stop,
                facts.span,
            );
            let _ = agent.close().await;
            let _ = viewer.close().await;
            (end, facts, again)
        }

        /// D35's case, measured (D44): a train that ends before the first
        /// frame and drains is restored, and the association's window,
        /// threshold and `partial_bytes_acked`, read again, are the
        /// snapshot's.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_train_that_ends_first_and_drains_is_restored() {
            let cell = Cell::grid(8_000_000, 80, OpenPath::InitAck);
            let (end, facts, again) = restore_on("8 Mbit/s 80 ms path I", &cell).await;
            assert!(
                matches!(end, End::Stopped(stop) if stop != Stop::Ready),
                "{end:?}"
            );
            assert_eq!(facts.reset, Some(Reset::Restored));
            assert!(again.is_some(), "read again");
            assert_eq!(again, facts.snapshot, "the snapshot, written back");
        }

        /// A `budget` stop with a window out: what is in flight at the stop
        /// drains, the window lowered as it does, and the restore writes the
        /// snapshot back once nothing is out (D44, measured).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_budget_stop_with_a_window_out_is_restored_after_it_drains() {
            let cell = Cell::grid(50_000_000, 80, OpenPath::InitAck);
            let (end, facts, again) = restore_on("50 Mbit/s 80 ms path I", &cell).await;
            assert_eq!(end, End::Stopped(Stop::Budget));
            let at_stop = facts.stop.and_then(|stop| stop.gauges);
            let out = at_stop.map_or(0, |g| g.inflight_bytes);
            assert!(out > 0, "a window out at the stop");
            assert_eq!(facts.reset, Some(Reset::Restored));
            assert!(again.is_some(), "read again");
            assert_eq!(again, facts.snapshot, "the snapshot, written back");
        }
    }

    /// FR-148 P0 step 4b-4, measured (D44): the first frame after a train,
    /// meeting the window the train left (`off`), the window the exit lowered
    /// (`lowered`), or the snapshot the restore wrote back (`restored`): at
    /// the train's own stop on a short queue and behind a policer, and at a
    /// `ready` stop 0.3 s in on a deep queue. Only the link's `Windows`
    /// changes between the arms: the task, the pacer and both ends are the
    /// real ones, the vendored SCTP over `shaped_link`.
    /// docs/rate-control.md, "The first frame after a train, measured".
    mod first_frame {
        use std::collections::BTreeMap;

        use webrtc::sctp::association::Association;
        use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
        use webrtc::sctp::stream::Stream;

        use super::*;
        use crate::media_delivery::shaped_link::{self, FromMark, OpenPath, ShapedConn};

        /// The FFmpeg pump's message (`peer.rs`, `SCTP_CHUNK_SIZE`).
        const MESSAGE: usize = 16 * 1024;
        /// A key frame's worth, in the pump's messages.
        const FRAME: usize = 4 * MESSAGE;
        /// The frame's stream, beside `rc-probe`'s 1: reliable and ordered,
        /// as the pump's `video-bytes` is.
        const FRAME_STREAM: u16 = 2;
        /// The hand-off in the `off` and `lowered` arms on the deep queue,
        /// from the train's first write: `Cell::ready_early`'s.
        const EARLY: Duration = Duration::from_millis(300);
        /// The longest a run waits for the frame's last byte to be
        /// acknowledged.
        const DELIVER_WITHIN: Duration = Duration::from_secs(30);
        /// The runs a cell takes of each arm.
        const RUNS: usize = 5;

        /// The link a run is on. The agent's direction is the one read.
        #[derive(Debug, Clone, Copy)]
        enum Pipe {
            /// `shaped(2 Mbit/s, 40 ms, 128 ms)`: a 32 KB queue, whose tail
            /// drops stand in for a policer's.
            Short,
            /// A token bucket filled at 2 Mbit/s and 32 KB deep, ahead of a
            /// 50 Mbit/s wire whose queue (1 s) never fills.
            Policed,
            /// `shaped(8 Mbit/s, 40 ms, 1 s)`: deep, so nothing drops
            /// (`Cell::ready_early(80, …)`'s link).
            Deep,
        }

        impl Pipe {
            /// The agent's end and the viewer's.
            fn ends(self) -> (ShapedConn, ShapedConn) {
                match self {
                    Self::Short => shaped_link::shaped(2_000_000, ms(40), ms(128)),
                    Self::Policed => {
                        let (agent, viewer) =
                            shaped_link::shaped(50_000_000, ms(40), Duration::from_secs(1));
                        (agent.with_policer(2_000_000, 32_000), viewer)
                    }
                    Self::Deep => shaped_link::shaped(8_000_000, ms(40), Duration::from_secs(1)),
                }
            }

            /// When the `off` and `lowered` arms hand the frame over, from
            /// the train's first write. `None`: at the train's own stop, on
            /// the short queue and behind the policer, where the train
            /// leaves the window D66 describes, up to four pipes over its
            /// flight. On the deep queue, [`EARLY`] in: a `ready` stop.
            fn early(self) -> Option<Duration> {
                match self {
                    Self::Short | Self::Policed => None,
                    Self::Deep => Some(EARLY),
                }
            }
        }

        /// The window the first frame meets.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Arm {
            /// The window the train left: [`ArmWindows`] writes nothing.
            Off,
            /// A's code, the frame handed at the train's stop or before it,
            /// so no restore can run: the exit's lowering.
            Lowered,
            /// A's code, the frame handed once the restore is written: the
            /// snapshot.
            Restored,
        }

        impl Arm {
            const ALL: [Self; 3] = [Self::Off, Self::Lowered, Self::Restored];

            fn as_str(self) -> &'static str {
                match self {
                    Self::Off => "off",
                    Self::Lowered => "lowered",
                    Self::Restored => "restored",
                }
            }
        }

        /// The association's window as an arm has it. `off` takes the real
        /// snapshot and answers every lowering and restore `FastRecovery`,
        /// writing nothing: the exit's work ends at once, and the pacer goes
        /// off with the train's window. The other arms are the real handle.
        struct ArmWindows {
            handle: WindowHandle,
            arm: Arm,
        }

        impl WindowCalls for ArmWindows {
            fn snapshot(&self) -> impl Future<Output = Option<Windows>> + Send {
                self.handle.snapshot()
            }

            fn try_restore(
                &self,
                to: &Windows,
                may: impl FnOnce() -> bool,
            ) -> Result<(), RestoreRefusal> {
                match self.arm {
                    Arm::Off => Err(RestoreRefusal::FastRecovery),
                    Arm::Lowered | Arm::Restored => self.handle.try_restore(to, may),
                }
            }

            fn try_lower(&self, to: &Windows) -> Result<Lowered, RestoreRefusal> {
                match self.arm {
                    Arm::Off => Err(RestoreRefusal::FastRecovery),
                    Arm::Lowered | Arm::Restored => self.handle.try_lower(to),
                }
            }
        }

        /// The real association's handles, with the arm's window.
        struct ArmLink {
            agent: Arc<Association>,
            meters: Arc<SctpMeters>,
            arm: Arm,
        }

        /// `rc-probe`: the agent association's raw stream 1.
        struct RawProbe(Arc<Stream>);

        impl Link for ArmLink {
            type Writer = RawProbe;
            type Windows = ArmWindows;
            type Control = RTCDataChannel;

            fn handles(&self) -> Reach<Handles<ArmWindows>> {
                Reach::Ready(Handles {
                    meters: Arc::clone(&self.meters) as Arc<dyn Meters>,
                    pacer: self.agent.pacer(),
                    windows: ArmWindows {
                        handle: self.agent.windows(),
                        arm: self.arm,
                    },
                })
            }

            async fn open_probe(&self) -> Result<RawProbe, Unopened> {
                self.agent
                    .open_stream(1, PayloadProtocolIdentifier::Binary)
                    .await
                    .map(RawProbe)
                    .map_err(|_| Unopened::Refused)
            }

            fn alive(&self) -> bool {
                true
            }
        }

        impl ProbeWriter for RawProbe {
            async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
                match tokio::time::timeout(bound, self.0.write(message)).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(_)) => Err(Unsent::Failed),
                    Err(_) => Err(Unsent::Timeout),
                }
            }

            async fn buffered(&self) -> usize {
                self.0.buffered_amount()
            }
        }

        /// How the first frame was handed over.
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        enum Handed {
            /// [`EARLY`] into the train, before its stop.
            Early,
            /// At the train's own stop.
            AtStop,
            /// Once the restore was written.
            AfterRestore,
            /// The task ended with no restore written.
            NoRestore,
        }

        impl Handed {
            fn as_str(self) -> &'static str {
                match self {
                    Self::Early => "0.3 s in",
                    Self::AtStop => "at its stop",
                    Self::AfterRestore => "after the restore",
                    Self::NoRestore => "with no restore",
                }
            }
        }

        /// What one run read.
        struct Run {
            arm: Arm,
            end: End,
            reset: Option<Reset>,
            refusal: Option<RestoreRefusal>,
            exit: Option<Result<Lowered, RestoreRefusal>>,
            handed: Handed,
            /// From the train's first write to the hand-off.
            handed_after: Duration,
            /// In flight at the hand-off, where the seam capped the pacer.
            capped_at: Option<u64>,
            /// The gauges at the train's stop.
            at_stop: Option<Gauges>,
            cwnd_at_handoff: Option<u32>,
            /// The gauges at the release.
            release: Gauges,
            /// The link's drops before the release: the train's.
            train_drops: (u64, u64),
            /// What the agent put on the link from the release on.
            link: FromMark,
            fast_retransmits: u64,
            t3_expiries: u64,
            /// From the release until the frame's last byte was acknowledged.
            deliver: Option<Duration>,
            written: usize,
            /// Why the run does not count for its arm, if it does not.
            uncounted: Option<&'static str>,
        }

        impl Run {
            /// The room the window left at the release, `cwnd_at_handoff`
            /// less in flight, and one MTU: what the first gather may be in
            /// the `lowered` arm (ruling C4).
            fn room_and_mtu(&self) -> u64 {
                let cwnd = self.cwnd_at_handoff.unwrap_or(self.release.cwnd);
                u64::from(cwnd).saturating_sub(self.release.inflight_bytes) + u64::from(MTU)
            }

            fn line(&self, name: &str, i: usize) -> String {
                let exit = match self.exit {
                    Some(Ok(lowered)) => format!("{}->{}", lowered.before, lowered.after),
                    Some(Err(refusal)) => refusal.as_str().to_owned(),
                    None => "-".to_owned(),
                };
                let gauges = |g: Option<Gauges>| {
                    g.map_or("-".to_owned(), |g| {
                        format!("in flight {} pending {}", g.inflight_bytes, g.pending_bytes)
                    })
                };
                format!(
                    "first frame {name} {} {i}/{RUNS}: end {} reset {} ({}) exit {exit}; \
                     handed {} ms after the first write, {}, in flight then {}; at the stop \
                     {}; the train's drops tail {} policer {}; at the release cwnd_at_handoff \
                     {} cwnd {} in flight {} pending {} (room+MTU {}); first gather {} B, at \
                     once {} B; queue peak {:.1} ms {} B; drops tail {} policer {}; fr {} t3 \
                     {}; deliver {}; sent {} B in {} packets{}",
                    self.arm.as_str(),
                    stop_of(self.end),
                    self.reset.map_or("-", Reset::as_str),
                    self.refusal.map_or("-", |refusal| refusal.as_str()),
                    self.handed_after.as_millis(),
                    self.handed.as_str(),
                    self.capped_at
                        .map_or("- (the pacer was off)".to_owned(), |b| b.to_string()),
                    gauges(self.at_stop),
                    self.train_drops.0,
                    self.train_drops.1,
                    self.cwnd_at_handoff
                        .map_or("-".to_owned(), |cwnd| cwnd.to_string()),
                    self.release.cwnd,
                    self.release.inflight_bytes,
                    self.release.pending_bytes,
                    self.room_and_mtu(),
                    self.link.gather,
                    self.link.at_once,
                    self.link.peak_wait.as_secs_f64() * 1e3,
                    self.link.peak_bytes,
                    self.link.tail_drops,
                    self.link.policed,
                    self.fast_retransmits,
                    self.t3_expiries,
                    self.deliver.map_or("none within 30 s".to_owned(), |d| {
                        format!("{} ms", d.as_millis())
                    }),
                    self.link.bytes,
                    self.link.packets,
                    self.uncounted
                        .map_or(String::new(), |why| format!("; not counted: {why}")),
                )
            }
        }

        /// The train's stop, or its end where it did not stop.
        fn stop_of(end: End) -> &'static str {
            match end {
                End::Stopped(stop) => stop.as_str(),
                other => other.as_str(),
            }
        }

        /// One run: a train on `pipe`, then the first frame, handed as `arm`
        /// hands it, written at its release in the pump's messages on its
        /// own stream, and read until its last byte is acknowledged.
        async fn one_run(pipe: Pipe, arm: Arm) -> Run {
            let (a, b) = pipe.ends();
            let a = Arc::new(a);
            let taken = Arc::new(AtomicU64::new(0));
            let (agent, viewer) =
                shaped_link::pair_opened(a.clone(), Arc::new(b), 0, OpenPath::InitAck, taken).await;
            let agent = Arc::new(agent);
            let frame = agent
                .open_stream(FRAME_STREAM, PayloadProtocolIdentifier::Binary)
                .await
                .expect("the frame's stream");
            let link = ArmLink {
                meters: Arc::new(SctpMeters::new(agent.delivery_clock(), agent.gauges())),
                agent: Arc::clone(&agent),
                arm,
            };
            let state = Arc::new(ProbeState::default());
            let session_end = CancellationToken::new();
            let (life, _guard) = Lifetime::new(&session_end);
            let task = tokio::spawn(run(link, Arc::clone(&state), life));
            let first = loop {
                if let Some(first) = state.first_write() {
                    break first;
                }
                assert!(
                    !task.is_finished(),
                    "the train ended before its first write"
                );
                tokio::time::sleep(TICK).await;
            };
            let handed = match arm {
                Arm::Off | Arm::Lowered => {
                    // At the train's stop or before it, so no restore can
                    // run: at its own stop, read each tick, or the pipe's
                    // early hand-off where it has one and that comes first.
                    let early = pipe.early().map(|early| first + early);
                    let handed = loop {
                        if state.facts().stop.is_some() {
                            break Handed::AtStop;
                        }
                        let now = Instant::now();
                        if early.is_some_and(|early| now >= early) {
                            break Handed::Early;
                        }
                        assert!(!task.is_finished(), "the train ended with no stop");
                        let next = now + TICK;
                        tokio::time::sleep_until(early.map_or(next, |early| early.min(next))).await;
                    };
                    state.handoff();
                    // The release: the task's off, after the hand-off.
                    let bound = Instant::now() + Duration::from_secs(5);
                    while state.facts().unpaced_at.is_none() {
                        assert!(Instant::now() < bound, "the pacer never went off");
                        tokio::task::yield_now().await;
                    }
                    handed
                }
                Arm::Restored => {
                    // Once the restore is written, within its bound: the
                    // restore loop then waits for the hand-off, and the task
                    // ends `restored` on it.
                    while state.facts().restored_at.is_none() && !task.is_finished() {
                        tokio::time::sleep(TICK).await;
                    }
                    let handed = if state.facts().restored_at.is_some() {
                        Handed::AfterRestore
                    } else {
                        Handed::NoRestore
                    };
                    state.handoff();
                    handed
                }
            };
            // The release, and the frame written there.
            a.mark();
            let released = Instant::now();
            let release = agent.gauges().peek();
            let train_drops = (a.tail_drops(), a.policed());
            let message = Bytes::from(vec![0xa5; MESSAGE]);
            let mut written = 0;
            for _ in 0..FRAME / MESSAGE {
                written += frame.write(&message).await.unwrap_or(0);
            }
            let deliver = loop {
                if frame.buffered_amount() == 0 {
                    break Some(released.elapsed());
                }
                if released.elapsed() > DELIVER_WITHIN {
                    break None;
                }
                tokio::time::sleep(TICK).await;
            };
            let link = a.since_mark().expect("the mark");
            let after = agent.gauges().peek();
            let end = tokio::time::timeout(Duration::from_secs(30), task)
                .await
                .expect("the task ended")
                .expect("the task did not panic");
            let facts = state.facts();
            let _ = agent.close().await;
            let _ = viewer.close().await;
            let uncounted = if written != FRAME {
                Some("the frame was not written whole")
            } else if deliver.is_none() {
                Some("not acknowledged within 30 s")
            } else {
                match arm {
                    Arm::Off | Arm::Lowered if facts.restored_at.is_some() => {
                        Some("a restore ran before the hand-off")
                    }
                    Arm::Restored if facts.reset != Some(Reset::Restored) => {
                        Some("it read no restored")
                    }
                    _ => None,
                }
            };
            Run {
                arm,
                end,
                reset: facts.reset,
                refusal: facts.reset_refusal,
                exit: facts.exit_lowering,
                handed,
                handed_after: state
                    .handed()
                    .map_or(Duration::ZERO, |handoff| handoff.at.duration_since(first)),
                capped_at: state
                    .handed()
                    .and_then(|handoff| handoff.capped)
                    .map(|capped| capped.inflight),
                at_stop: facts.stop.and_then(|stop| stop.gauges),
                cwnd_at_handoff: facts.cwnd_at_handoff,
                release,
                train_drops,
                link,
                fast_retransmits: after
                    .fast_retransmits
                    .saturating_sub(release.fast_retransmits),
                t3_expiries: after.t3_expiries.saturating_sub(release.t3_expiries),
                deliver,
                written,
                uncounted,
            }
        }

        /// `mean [least, most]`.
        fn spread(values: &[f64]) -> String {
            if values.is_empty() {
                return "-".to_owned();
            }
            let mean = values.iter().sum::<f64>() / values.len() as f64;
            let least = values.iter().copied().fold(f64::INFINITY, f64::min);
            let most = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
            format!("{mean:.1} [{least:.1}, {most:.1}]")
        }

        /// An arm's counted runs: each reading's mean, least and most.
        fn summary(name: &str, arm: Arm, runs: &[Run]) -> String {
            let all: Vec<&Run> = runs.iter().filter(|run| run.arm == arm).collect();
            let counted: Vec<&Run> = all
                .iter()
                .copied()
                .filter(|run| run.uncounted.is_none())
                .collect();
            let read = |reading: fn(&Run) -> f64| {
                let values: Vec<f64> = counted.iter().map(|&run| reading(run)).collect();
                spread(&values)
            };
            let mut stops = BTreeMap::new();
            for run in &counted {
                *stops.entry(stop_of(run.end)).or_insert(0) += 1;
            }
            format!(
                "first frame {name} {}: {} of {} runs counted, stops {stops:?}; drops tail {} \
                 policer {}; deliver ms {}; first gather B {}; at once B {}; queue peak ms {} \
                 B {}; fr {}; t3 {}; cwnd_at_handoff B {}; in flight at the release B {}",
                arm.as_str(),
                counted.len(),
                all.len(),
                read(|run| run.link.tail_drops as f64),
                read(|run| run.link.policed as f64),
                read(|run| run.deliver.map_or(0.0, |d| d.as_secs_f64() * 1e3)),
                read(|run| run.link.gather as f64),
                read(|run| run.link.at_once as f64),
                read(|run| run.link.peak_wait.as_secs_f64() * 1e3),
                read(|run| run.link.peak_bytes as f64),
                read(|run| run.fast_retransmits as f64),
                read(|run| run.t3_expiries as f64),
                read(|run| f64::from(run.cwnd_at_handoff.unwrap_or(0))),
                read(|run| run.release.inflight_bytes as f64),
            )
        }

        /// Each arm [`RUNS`] times on `pipe`, the arms in turn, one line a
        /// run, then each arm's means with their least and most. It takes 4a's
        /// turn: no timed cell runs beside it.
        async fn measure(name: &str, pipe: Pipe) -> Vec<Run> {
            let _turn = crate::media_train::cells::TURN.lock().await;
            #[cfg(target_os = "windows")]
            crate::media_train::cells::keep_timer_resolution();
            #[cfg(target_os = "windows")]
            let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
            let mut runs = Vec::new();
            for i in 1..=RUNS {
                for arm in Arm::ALL {
                    let run = one_run(pipe, arm).await;
                    println!("{}", run.line(name, i));
                    runs.push(run);
                }
            }
            for arm in Arm::ALL {
                println!("{}", summary(name, arm, &runs));
            }
            for run in &runs {
                let arm = run.arm.as_str();
                assert_eq!(
                    run.written, FRAME,
                    "the frame written whole ({name}, {arm})"
                );
                assert!(
                    run.deliver.is_some(),
                    "the frame acknowledged within 30 s ({name}, {arm})"
                );
            }
            runs
        }

        /// The three arms on the short queue: 2 Mbit/s, 40 ms one way, a
        /// 32 KB queue, the frame handed at the train's own stop. A train on a
        /// queue this short can stop on `loss`, with the window in fast
        /// recovery, and the exit's lowering is then refused. Measured (D44):
        /// it asserts only that each frame was written whole and acknowledged
        /// within 30 s.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn the_first_frame_on_a_short_queue() {
            measure("short queue", Pipe::Short).await;
        }

        /// The three arms behind a policer: a token bucket filled at
        /// 2 Mbit/s and 32 KB deep, ahead of a 50 Mbit/s wire, 40 ms one way,
        /// the frame handed at the train's own stop. Measured (D44), as the
        /// short queue's cell.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn the_first_frame_behind_a_policer() {
            measure("policer", Pipe::Policed).await;
        }

        /// Ruling C4's measured cell: on a deep queue, 8 Mbit/s and 80 ms,
        /// where nothing drops, the frame is handed at a `ready` stop 0.3 s in
        /// with the train's bytes out. In the `lowered` arm its first gather
        /// is at most the room the window left at the release,
        /// `cwnd_at_handoff` less in flight, and one MTU; the queue's peak is
        /// read against the `restored` and `off` arms. Each run's property is
        /// printed, the first gather's and the bytes that left before any
        /// acknowledgement reached the agent. Measured (D44), as the short
        /// queue's cell.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_ready_stop_leaves_no_line_rate_burst() {
            let runs = measure("ready stop", Pipe::Deep).await;
            for arm in Arm::ALL {
                for (i, run) in runs.iter().filter(|run| run.arm == arm).enumerate() {
                    let room = run.room_and_mtu();
                    let verdict = |bytes: u64| if bytes <= room { "holds" } else { "breaks" };
                    println!(
                        "first frame ready stop {} {}/{RUNS}: stop {}; first gather {} B against \
                         room+MTU {room} B: {}; at once {} B: {}",
                        arm.as_str(),
                        i + 1,
                        stop_of(run.end),
                        run.link.gather,
                        verdict(run.link.gather),
                        run.link.at_once,
                        verdict(run.link.at_once),
                    );
                }
            }
        }
    }

    /// FR-148 P0 step 4b-5: what the train counts in a session. The adapter
    /// and the yield's rule, pure; the pair, each read's bound and each field
    /// the line now fills, on the stand-in; another stream's bytes and the
    /// open path on a real association, short; and three measurements (D44).
    /// docs/rate-control.md, "What the train counts in a session".
    mod counts {
        use webrtc::ice_transport::ice_candidate::RTCIceCandidate;
        use webrtc::sctp::association::Association;
        use webrtc::sctp::chunk::chunk_payload_data::PayloadProtocolIdentifier;
        use webrtc::sctp::stream::Stream;

        use super::*;
        use crate::media_delivery::OpenedBy;
        use crate::media_delivery::shaped_link::{
            self, HostStall, OpenPath, ShapedConn, StallSlot,
        };
        use crate::media_probe::line_tests::{ctx, fields, logged_async, one};

        /// The line the task's state gives, as its `name=value` fields.
        fn line_of(state: &ProbeState) -> Vec<(String, String)> {
            fields(&one(&TrainLine::of(ctx(), state).expect("an outcome")))
        }

        fn value(got: &[(String, String)], name: &str) -> String {
            let field = got.iter().find(|(n, _)| n == name);
            field
                .map(|(_, v)| v.clone())
                .unwrap_or_else(|| panic!("no {name}"))
        }

        /// A pair of candidates told apart by their ports.
        fn pair(port: u16) -> RTCIceCandidatePair {
            let candidate = |port| RTCIceCandidate {
                port,
                ..RTCIceCandidate::default()
            };
            RTCIceCandidatePair::new(candidate(port), candidate(port + 1))
        }

        /// C2, ruling 2: with the train the only writer, the adapter hands
        /// the machine the association's own readings, step for step, and a
        /// machine fed either answers alike, so 4a's cells read what they
        /// read. The association is a model the cell drives: its window lets
        /// out what is pending, and each step it acknowledges a share of what
        /// is in flight; one model loses a packet.
        #[test]
        fn own_counts_equal_the_associations_when_only_the_train_writes() {
            const CWND: u32 = 24 * 1_200;
            // What a step acknowledges, in messages, and the step from which
            // the gauges count a fast retransmission.
            for (name, acks, loss_from) in [
                ("everything", u64::MAX, None),
                ("two a step", 2, None),
                ("one a step", 1, None),
                ("nothing", 0, None),
                ("a loss", 3, Some(40)),
            ] {
                let (mut raw, mut own) = (Train::new(1_200), Train::new(1_200));
                let msg = raw.message_len() as u64;
                let (mut written, mut sent, mut acked) = (0u64, 0u64, 0u64);
                let mut stopped = false;
                for step in 0..3_000u64 {
                    let delivery = Delivery {
                        acked_bytes: acked,
                        ..Delivery::default()
                    };
                    let gauges = Gauges {
                        max_payload: 1_200,
                        cwnd: CWND,
                        ssthresh: 1 << 20,
                        rwnd: 1 << 20,
                        inflight_bytes: sent - acked,
                        pending_bytes: written - sent,
                        ack_delay_min: Some(ms(20)),
                        fast_retransmits: u64::from(loss_from.is_some_and(|n| step >= n)),
                        ..Gauges::default()
                    };
                    // The probe's buffered amount, with no other writer: what
                    // it wrote less what came back.
                    let adapted = own_counts(written, written - acked, &delivery, &gauges);
                    assert_eq!(adapted, (delivery, gauges), "{name}, step {step}");
                    let at = ms(step);
                    let read = raw.step(at, &delivery, &gauges, false);
                    let fed = own.step(at, &adapted.0, &adapted.1, false);
                    assert_eq!(fed, read, "{name}, step {step}");
                    match read {
                        Step::Write(n) => written += n,
                        Step::Stopped(_) => {
                            stopped = true;
                            break;
                        }
                    }
                    sent = written.min(acked + u64::from(CWND));
                    acked = sent.min(acked.saturating_add(acks.saturating_mul(msg)));
                }
                assert!(stopped, "{name}: the train stopped");
            }
        }

        /// C3, ruling 3: the yield's rule on control's buffered amount, read
        /// each step. An amount that stands above 0 without falling for
        /// longer than `YIELD_AFTER` and the least round trip is a message
        /// stuck: it yields at the first read past that, and the messages
        /// written behind it do not restart its wait. One that falls once a
        /// round trip is a busy stream, however much it holds, and never
        /// yields; one that empties starts over. With no least round trip yet
        /// nothing yields. A read that does not answer within its bound is a
        /// message stuck that long at least. The longest stand is
        /// `control_wait_max`, and a session with no control channel has none.
        #[test]
        fn the_yield_rule_reads_a_stuck_message_not_a_busy_stream() {
            let least = Some(ms(80));
            let past = YIELD_AFTER + ms(80);
            // Stuck: a message from 10 ms, two more behind it at 50 and 90 ms,
            // none acknowledged: 10 ms and 180 ms, and the read after it.
            let mut waits = Waits::default();
            let mut yielded = None;
            for t in 0..1_000u64 {
                let amount =
                    64 * (usize::from(t >= 10) + usize::from(t >= 50) + usize::from(t >= 90));
                if waits.read(ms(t), Ok(amount), least) {
                    yielded = Some(t);
                    break;
                }
            }
            assert_eq!(yielded, Some(191), "the first read past the bound");
            assert_eq!(waits.most, Some(past + ms(1)));
            // Busy: never empty, and falling once each round trip.
            let mut waits = Waits::default();
            for t in 0..10_000u64 {
                let amount = 1_000 + usize::try_from(t % 80).unwrap() * 10;
                assert!(
                    !waits.read(ms(t), Ok(amount), least),
                    "a busy stream yielded at {t} ms"
                );
            }
            assert_eq!(waits.most, Some(ms(79)));
            // Emptied at 170 ms: the wait starts over at the next message.
            let mut waits = Waits::default();
            for t in 0..300u64 {
                let amount = if t == 170 { 0 } else { 64 };
                assert!(!waits.read(ms(t), Ok(amount), least), "{t} ms");
            }
            assert_eq!(waits.most, Some(ms(169)));
            // No least round trip yet: a first window on a long path is in
            // flight, not stuck.
            let mut waits = Waits::default();
            for t in 0..1_000u64 {
                assert!(!waits.read(ms(t), Ok(64), None), "{t} ms");
            }
            assert_eq!(waits.most, Some(ms(999)));
            // A read that never answered: stuck, its bound the stand.
            let mut waits = Waits::default();
            assert!(!waits.read(ms(0), Ok(64), least));
            assert!(waits.read(ms(5), Err(past), least));
            assert_eq!(waits.most, Some(past));
            // No control channel: no yield, and no wait.
            let mut none = Tally::new(MSG, false, Acks::default(), &Gauges::default());
            assert!(!none.control(ms(500), Err(past)));
            assert_eq!(none.control_wait_max(), None);
        }

        /// 4b-7: the least that bounds control's longest stand. A step takes
        /// a lower delay before the rule judges with it, so the step whose
        /// SACK lowers the least can declare a stand that the step before,
        /// under the least it held, did not: that stand is at most
        /// `YIELD_AFTER`, the least of the step before and one step's gap, and
        /// the tally keeps that least for the read that saw the longest
        /// stand. A message stands from 0 ms; a SACK at 50 ms sets the least
        /// at 120 ms, and one at 200 ms lowers it to 80 ms, and that step
        /// declares the stand of 200 ms, past 180 ms: the least kept is
        /// 120 ms. A shorter stand after it keeps it.
        #[test]
        fn the_longest_stand_keeps_the_least_of_the_step_before_it() {
            let own = |acked| Delivery {
                acked_bytes: acked,
                ..Delivery::default()
            };
            let sampled = |delay| Gauges {
                ack_delay_min: Some(delay),
                ..Gauges::default()
            };
            let none = Gauges::default();
            let step = |tally: &mut Tally, t, acked, gauges: &Gauges, amount| {
                tally.step(ms(t), Acks::default(), &own(acked), &own(acked), gauges);
                tally.control(ms(t), Ok(amount))
            };
            let mut tally = Tally::new(MSG, true, Acks::default(), &none);
            assert!(!step(&mut tally, 0, 0, &none, 64));
            assert!(!step(&mut tally, 50, 2 * MSG, &sampled(ms(120)), 64));
            assert!(!step(&mut tally, 150, 2 * MSG, &none, 64));
            assert_eq!(tally.wait_least, Some(ms(120)));
            assert!(step(&mut tally, 200, 4 * MSG, &sampled(ms(80)), 64));
            assert_eq!(tally.least, Some(ms(80)), "the declaring step lowered it");
            assert_eq!(tally.control_wait_max(), Some(ms(200)));
            assert_eq!(tally.wait_least, Some(ms(120)), "the step before's");
            assert!(ms(200) > YIELD_AFTER + ms(80), "past the run's least");
            let gap = tally.step_gap_max.expect("a gap");
            assert!(ms(200) <= YIELD_AFTER + ms(120) + gap);
            // Emptied, then a shorter stand: the longest stand's least stays.
            assert!(!step(&mut tally, 210, 4 * MSG, &none, 0));
            assert!(!step(&mut tally, 220, 4 * MSG, &none, 64));
            assert!(!step(&mut tally, 300, 4 * MSG, &none, 64));
            assert_eq!(tally.control_wait_max(), Some(ms(200)));
            assert_eq!(tally.wait_least, Some(ms(120)), "the longest stand's");
        }

        /// D31, R13: the selected pair, read at the train's start and at its
        /// stop. A new pair at the stop ends `path_changed`, and the reading
        /// is kept: the line prints the machine's stop and its numbers beside
        /// the end. The same pair, a first pair at the stop, and no pair at
        /// the stop are no change: the line prints the stop's own end.
        #[tokio::test(start_paused = true)]
        async fn a_new_pair_at_the_end_is_path_changed() {
            let (old, new) = (Some(pair(5_000)), Some(pair(6_000)));
            let budget = End::Stopped(Stop::Budget);
            for (name, first, last, want) in [
                ("a new pair", &old, &new, End::PathChanged),
                ("the same pair", &old, &old, budget),
                ("no pair at the start", &None, &new, budget),
                ("no pair at the stop", &old, &None, budget),
            ] {
                let reads = VecDeque::from([
                    PairAs::Is(Box::new(first.clone())),
                    PairAs::Is(Box::new(last.clone())),
                ]);
                let s = Stand {
                    pairs: Mutex::new(reads),
                    ..stand(Path::Instant)
                };
                let (s, state) = start(s).ends(want).await;
                assert_eq!(s.pair_reads.load(Ordering::SeqCst), 2, "{name}: two reads");
                let reading = state.reading().expect("the reading is kept");
                assert_eq!(reading.stop, Stop::Budget, "{name}");
                let got = line_of(&state);
                assert_eq!(value(&got, "end"), want.as_str(), "{name}");
                assert_eq!(value(&got, "stop"), "budget", "{name}");
                assert_eq!(value(&got, "low_bps"), reading.low_bps.to_string());
            }
        }

        /// R10 and C8: each read 4b-5 adds has its bound. `rc-probe`'s
        /// buffered amount at a step waits as a write does, until what is
        /// left of D38's 2.5 s: `send_timeout`. Control's waits `YIELD_AFTER`
        /// and the least round trip, past which its message is stuck:
        /// `yield`. A pair read waits [`PAIR_READ`] and then finds no pair,
        /// which is no change, at the start and at the stop.
        #[tokio::test(start_paused = true)]
        async fn each_count_read_ends_at_its_bound() {
            let from = Instant::now();
            let rig = start(Stand {
                step_read_hangs: true,
                ..stand(Path::Instant)
            });
            let (s, state) = rig.ends(End::SendTimeout).await;
            let took = from.elapsed();
            assert!((DEADLINE..=DEADLINE + TICK).contains(&took), "{took:?}");
            assert_eq!(s.step_reads.load(Ordering::SeqCst), 1);
            assert_eq!((s.sends.load(Ordering::SeqCst), state.written()), (0, 0));

            let control = Arc::new(StandControl::default());
            control.hangs.store(true, Ordering::SeqCst);
            let rig = start(Stand {
                control: holding(&control),
                ..stand(Path::Instant)
            });
            let (_, state) = rig.ends(End::Yield).await;
            assert_eq!(control.reads.load(Ordering::SeqCst), 2, "a read a step");
            assert_eq!(state.facts().control_wait_max, Some(YIELD_AFTER));
            let reading = state.reading().expect("the reading");
            assert_eq!((reading.stop, reading.floor_only), (Stop::Ready, true));

            for (name, reads, waited) in [
                (
                    "at the start",
                    [PairAs::Never, PairAs::Is(Box::new(Some(pair(5_000))))],
                    0,
                ),
                (
                    "at the stop",
                    [PairAs::Is(Box::new(Some(pair(5_000)))), PairAs::Never],
                    1,
                ),
            ] {
                let from = Instant::now();
                let rig = start(Stand {
                    pairs: Mutex::new(VecDeque::from(reads)),
                    ..stand(Path::Instant)
                });
                let (s, state) = rig.ends(End::Stopped(Stop::Budget)).await;
                assert_eq!(s.pair_reads.load(Ordering::SeqCst), 2, "{name}");
                let snapshot = s.calls()[0];
                assert_eq!(snapshot.asked, Asked::Snapshot, "{name}");
                let to_snapshot = snapshot.at.duration_since(from);
                let reading = state.reading().expect("the reading");
                let paced = state.paced_at().expect("paced");
                let stop = state.facts().stop.expect("the stop").at;
                let to_exit = stop.duration_since(paced + reading.duration);
                let bound = [PAIR_READ * (1 - waited), PAIR_READ * waited];
                assert_eq!([to_snapshot, to_exit], bound, "{name}");
            }
        }

        /// Cancelled at each read 4b-5 adds, by the session's end, the task
        /// returns within a tick: `rc-probe`'s buffered amount at a step,
        /// control's, and the pair at the train's start and at its stop.
        #[tokio::test(start_paused = true)]
        async fn a_cancel_at_any_count_read_returns_within_a_tick() {
            for wait in [
                "the probe's read",
                "control's read",
                "the pair at the start",
                "the pair at the stop",
            ] {
                let control = Arc::new(StandControl::default());
                control.hangs.store(true, Ordering::SeqCst);
                let s = match wait {
                    "the probe's read" => Stand {
                        step_read_hangs: true,
                        ..stand(Path::Instant)
                    },
                    "control's read" => Stand {
                        control: holding(&control),
                        ..stand(Path::Instant)
                    },
                    "the pair at the start" => Stand {
                        pairs: Mutex::new(VecDeque::from([PairAs::Never])),
                        ..stand(Path::Instant)
                    },
                    _ => Stand {
                        pairs: Mutex::new(VecDeque::from([
                            PairAs::Is(Box::new(None)),
                            PairAs::Never,
                        ])),
                        ..stand(Path::Instant)
                    },
                };
                let rig = start(s);
                rig.until(wait, |r| match wait {
                    "the probe's read" => r.stand.step_reads.load(Ordering::SeqCst) >= 1,
                    "control's read" => control.reads.load(Ordering::SeqCst) >= 1,
                    "the pair at the start" => r.stand.pair_reads.load(Ordering::SeqCst) >= 1,
                    _ => r.stand.pair_reads.load(Ordering::SeqCst) >= 2,
                })
                .await;
                let at = Instant::now();
                rig.session_end.cancel();
                rig.ends(End::SessionEnd).await;
                let took = at.elapsed();
                assert!(
                    took <= TICK + ms(10),
                    "cancelled at {wait}: returned after {took:?}"
                );
            }
        }

        /// The line's `rwnd_min`: the least of the peer's window over the
        /// steps, beside `rwnd_start`, the snapshot's read.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_rwnd_min_as_the_least_over_the_steps() {
            let (_, state) = start(Stand {
                rwnd_from: Some((6, 600_000)),
                ..stand(Path::Instant)
            })
            .ends(End::Stopped(Stop::Budget))
            .await;
            assert_eq!(state.facts().rwnd_min, Some(600_000));
            let got = line_of(&state);
            assert_eq!(value(&got, "rwnd_start"), (1u32 << 20).to_string());
            assert_eq!(value(&got, "rwnd_min"), "600000");
        }

        /// 4b-5b: the peer's window counts once a SACK has said it. The side
        /// of a new association that holds 0 until its first SACK: no SACK
        /// before the train, and the first comes inside the 5th step's take,
        /// after that step read the count, so that step's reading, 0, taken
        /// with the count at 0, is left out with the 0s before it; the next
        /// step reads the count, then the window the SACK said. `rwnd_start`,
        /// read with no SACK yet, is `none`. A step that read the gauges
        /// before the count would keep that 0. Then a SACK's own 0 window
        /// counts.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_the_peers_window_once_a_sack_said_it() {
            let rig = start(Stand {
                rwnd_open: 0,
                rwnd_from: Some((7, 600_000)),
                sacks: Mutex::default(),
                ..stand(Path::Instant)
            });
            let peer = Arc::clone(&rig.stand);
            *rig.stand.at_take.lock().unwrap() = Some((6, Box::new(move || peer.sack())));
            let (_, state) = rig.ends(End::Stopped(Stop::Budget)).await;
            let facts = state.facts();
            assert_eq!((facts.rwnd_start, facts.rwnd_min), (None, Some(600_000)));
            assert_eq!(facts.start.map(|start| start.rwnd), Some(0));
            let got = line_of(&state);
            assert_eq!(value(&got, "rwnd_start"), "none");
            assert_eq!(value(&got, "rwnd_min"), "600000");

            let (_, state) = start(Stand {
                rwnd_from: Some((5, 0)),
                ..stand(Path::Instant)
            })
            .ends(End::Stopped(Stop::Budget))
            .await;
            let facts = state.facts();
            assert_eq!((facts.rwnd_start, facts.rwnd_min), (Some(1 << 20), Some(0)));
            assert_eq!(value(&line_of(&state), "rwnd_min"), "0");
        }

        /// The line's `others_bytes`: what the association acknowledged over
        /// the train beside the probe's own (C2), here another stream's 5,000
        /// bytes acknowledged mid-train. The machine never read them: its
        /// reading is the reading of the same train with no other writer.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_others_bytes_beside_the_probes_own() {
            let rig = start(stand(Path::Instant));
            rig.until("the first write", rig.first_write()).await;
            rig.stand.others.store(5_000, Ordering::SeqCst);
            let (_, state) = rig.ends(End::Stopped(Stop::Budget)).await;
            assert_eq!(state.facts().others_bytes, Some(5_000));
            assert_eq!(value(&line_of(&state), "others_bytes"), "5000");
            let (_, alone) = start(stand(Path::Instant))
                .ends(End::Stopped(Stop::Budget))
                .await;
            assert_eq!(state.reading(), alone.reading(), "the probe's own counts");
            assert_eq!(value(&line_of(&alone), "others_bytes"), "0");
        }

        /// 4b-5b: the line's `acks`, the SACKs from the train's first write to
        /// its stop. One came before the task, one between the snapshot and
        /// the first write (inside the take that sizes the train), and three
        /// 1.5, 3.5 and 4.5 ms after the first write, inside the span, which
        /// the hand-off ends 6 ms after it, on a path that acknowledges no
        /// data: 3. A span from the snapshot would count 4, and the count
        /// from the association's start 5.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_acks_inside_the_span() {
            let at = Instant::now();
            let half = Duration::from_micros(500);
            let mut sacks = vec![at];
            sacks.extend([1, 3, 4].map(|n| at + ms(n) + half));
            let rig = start(Stand {
                sacks: Mutex::new(sacks),
                ..stand(Path::Silent)
            });
            let peer = Arc::clone(&rig.stand);
            *rig.stand.at_take.lock().unwrap() = Some((1, Box::new(move || peer.sack())));
            rig.until("6 ms after the first write", |_| {
                Instant::now() >= at + ms(6)
            })
            .await;
            rig.state.handoff();
            let (_, state) = rig.ends(End::Stopped(Stop::Ready)).await;
            assert_eq!(state.facts().acks, Some(3));
            assert_eq!(value(&line_of(&state), "acks"), "3");
        }

        /// The line's `control_wait_max_ms`: a control message waiting from
        /// the train's first write, never acknowledged, yields at the first
        /// step its stand passes `YIELD_AFTER` and the least round trip (20
        /// ms here): `end=yield`, `stop=ready`, a floor, and the stand. A
        /// session with no control channel prints `none`.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_control_wait_max_as_the_longest_stand() {
            let control = Arc::new(StandControl::default());
            let rig = start(Stand {
                control: holding(&control),
                ..stand(Path::StallAfter(2 * MSG))
            });
            rig.until("the first write", rig.first_write()).await;
            control.set(64);
            let (_, state) = rig.ends(End::Yield).await;
            let reading = state.reading().expect("the reading");
            assert_eq!((reading.stop, reading.floor_only), (Stop::Ready, true));
            let past = YIELD_AFTER + reading.min_rtt.expect("a least round trip");
            let stood = state.facts().control_wait_max.expect("a stand");
            assert!(stood > past && stood <= past + TICK, "{stood:?}");
            let got = line_of(&state);
            assert_eq!(value(&got, "end"), "yield");
            assert_eq!(
                value(&got, "control_wait_max_ms"),
                whole_ms(stood).to_string()
            );
            let (_, state) = start(stand(Path::Instant))
                .ends(End::Stopped(Stop::Budget))
                .await;
            assert_eq!(value(&line_of(&state), "control_wait_max_ms"), "none");
        }

        /// 4b-10: a control channel that reaches the session's slot after the
        /// train's start is read from the step that finds it. The slot is
        /// empty at the start, and the cell fills it once the train has
        /// written, with a message standing in it, on a path that
        /// acknowledges nothing after two messages. Every ask before the fill
        /// found none, the first after it found the channel, and none came
        /// after that one: its step starts the yield's rule, and the train
        /// yields at the first step the stand passes `YIELD_AFTER` and the
        /// least round trip: `end=yield`, `stop=ready`, a floor, and
        /// `control_found` the finding ask's time. Read once at the start, the
        /// channel is never read, and the train stops on its own `stall`.
        #[tokio::test(start_paused = true)]
        async fn a_control_channel_found_after_the_start_is_read_from_its_step() {
            let control = Arc::new(StandControl::default());
            control.set(64);
            let rig = start(stand(Path::StallAfter(2 * MSG)));
            rig.until("the first write", rig.first_write()).await;
            rig.stand.fill(Some(&control));
            let filled = Instant::now();
            let (s, state) = rig.ends(End::Yield).await;
            let reading = state.reading().expect("the reading");
            assert_eq!((reading.stop, reading.floor_only), (Stop::Ready, true));
            let asks = s.asks();
            let (&(found_at, found), before) = asks.split_last().expect("an ask");
            assert!(found && found_at >= filled, "{asks:?}");
            assert!(before.iter().all(|&(_, found)| !found), "{asks:?}");
            let t0 = state.paced_at().expect("paced");
            let facts = state.facts();
            assert_eq!(facts.control_found, Some(found_at.duration_since(t0)));
            let past = YIELD_AFTER + reading.min_rtt.expect("a least round trip");
            let stood = facts.control_wait_max.expect("a stand");
            assert!(stood > past && stood <= past + TICK, "{stood:?}");
            let got = line_of(&state);
            assert_eq!(value(&got, "end"), "yield");
            assert_eq!(
                value(&got, "control_wait_max_ms"),
                whole_ms(stood).to_string()
            );
        }

        /// 4b-10: the line's `control_found_ms`, when the train first held the
        /// control channel, on the clock its steps read. A slot filled before
        /// the train's start: `0`, and one ask, the start's. One the cell
        /// fills once the train has written: the time of the ask that found
        /// it, with no ask at the steps after it, though the cell then empties
        /// the slot, drops the channel and fills the slot with another, which
        /// is never read. One that stays empty: `none`, with an ask at the
        /// start and one at each step.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_control_found_as_when_the_train_first_held_it() {
            let control = Arc::new(StandControl::default());
            let (s, state) = start(Stand {
                control: holding(&control),
                ..stand(Path::Instant)
            })
            .ends(End::Stopped(Stop::Budget))
            .await;
            assert_eq!(state.facts().control_found, Some(Duration::ZERO));
            assert_eq!(value(&line_of(&state), "control_found_ms"), "0");
            let asks = s.asks();
            assert!(asks.len() == 1 && asks[0].1, "the start's: {asks:?}");

            let control = Arc::new(StandControl::default());
            let rig = start(stand(Path::Instant));
            rig.until("the first write", rig.first_write()).await;
            rig.stand.fill(Some(&control));
            rig.until("a read", |_| control.reads.load(Ordering::SeqCst) > 0)
                .await;
            rig.stand.fill(None);
            drop(control);
            let other = Arc::new(StandControl::default());
            rig.stand.fill(Some(&other));
            let (s, state) = rig.ends(End::Stopped(Stop::Budget)).await;
            let asks = s.asks();
            let (&(found_at, found), before) = asks.split_last().expect("an ask");
            assert!(found && before.iter().all(|&(_, found)| !found), "{asks:?}");
            let steps = s.step_reads.load(Ordering::SeqCst) as usize;
            assert!(asks.len() < 1 + steps, "steps after the find: {asks:?}");
            let first = state.first_write().expect("the first write");
            assert!(found_at > first, "found after the first write");
            let at = found_at.duration_since(state.paced_at().expect("paced"));
            assert_eq!(state.facts().control_found, Some(at));
            let got = line_of(&state);
            assert_eq!(value(&got, "control_found_ms"), whole_ms(at).to_string());
            assert_eq!(other.reads.load(Ordering::SeqCst), 0, "never asked again");

            let (s, state) = start(stand(Path::Instant))
                .ends(End::Stopped(Stop::Budget))
                .await;
            assert_eq!(state.facts().control_found, None);
            let got = line_of(&state);
            assert_eq!(value(&got, "control_found_ms"), "none");
            assert_eq!(value(&got, "control_wait_max_ms"), "none");
            let asks = s.asks();
            let steps = s.step_reads.load(Ordering::SeqCst) as usize;
            assert_eq!(asks.len(), 1 + steps, "the start's, and each step's");
            assert!(asks.iter().all(|&(_, found)| !found), "{asks:?}");
        }

        /// 4b-10: the line's `control_wait_least_ms`, the least the yield's
        /// rule held at the step before the one that read the longest stand
        /// (`Facts::control_wait_least`). A yield on the stand-in: 20 ms, the
        /// least every SACK gives. A message standing from the train's start
        /// on a path that acknowledges nothing: no SACK sets a least, so
        /// nothing yields, the deadline ends the train with the stand on the
        /// line, and `control_wait_least_ms=none`: no bar judges that stand
        /// (O29's first-round case).
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_control_wait_least_as_the_facts_hold_it() {
            let control = Arc::new(StandControl::default());
            let rig = start(Stand {
                control: holding(&control),
                ..stand(Path::StallAfter(2 * MSG))
            });
            rig.until("the first write", rig.first_write()).await;
            control.set(64);
            let (_, state) = rig.ends(End::Yield).await;
            let least = state.facts().control_wait_least;
            assert_eq!(least, Some(ms(20)), "the least before the stand");
            let got = line_of(&state);
            assert_eq!(value(&got, "control_wait_least_ms"), "20");

            let control = Arc::new(StandControl::default());
            control.set(64);
            let (_, state) = start(Stand {
                control: holding(&control),
                ..stand(Path::Silent)
            })
            .ends(End::Stopped(Stop::Deadline))
            .await;
            let facts = state.facts();
            assert_eq!(facts.control_wait_least, None, "no least was set");
            let stood = facts.control_wait_max.expect("a stand");
            assert!(stood > YIELD_AFTER, "{stood:?}");
            let got = line_of(&state);
            assert_eq!(value(&got, "control_wait_least_ms"), "none");
            assert_eq!(
                value(&got, "control_wait_max_ms"),
                whole_ms(stood).to_string()
            );
        }

        /// 4b-10: the line's `first_write_ago_ms`, from the train's first
        /// write to the line's own write, which places the span back from
        /// the line's time. On the task's own path, [`train_then_line`], on
        /// the stand-in: the line, written once `run` has returned, reads the
        /// time from the first write to that write, exact on the paused
        /// clock, and longer than the time to the stop. Built again 1,234 ms
        /// later, it reads that much more.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_first_write_ago_to_its_own_write() {
            let state = Arc::new(ProbeState::default());
            let session_end = CancellationToken::new();
            let (life, _pump) = Lifetime::new(&session_end);
            let link = StandLink(Arc::new(stand(Path::Instant)));
            let task = train_then_line(link, Arc::clone(&state), life, ctx(), true, false);
            let ((), out) = logged_async(task).await;
            let first = state.first_write().expect("the first write");
            let ago = first.elapsed();
            let stop = state.facts().stop.expect("the stop").at;
            assert!(ago > stop.duration_since(first), "{ago:?}");
            assert_eq!(out.lines().count(), 1, "one line: {out:?}");
            let got = fields(&out);
            assert_eq!(value(&got, "first_write_ago_ms"), whole_ms(ago).to_string());
            tokio::time::sleep(ms(1_234)).await;
            let line = TrainLine::of(ctx(), &state).expect("an outcome");
            let Form::Ran(ran) = line.form else {
                panic!("a ran line")
            };
            assert_eq!(ran.first_write_ago, Some(ago + ms(1_234)));
        }

        /// The line's `step_gap_max_ms`: the longest gap between two steps
        /// (C12), here a write that took 7 ms in a step's writes: 8 ms with
        /// the tick.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_step_gap_max_as_the_longest_gap() {
            let (_, state) = start(Stand {
                slow_at: Some((5, ms(7))),
                ..stand(Path::Instant)
            })
            .ends(End::Stopped(Stop::Budget))
            .await;
            assert_eq!(state.facts().step_gap_max, Some(ms(8)));
            assert_eq!(value(&line_of(&state), "step_gap_max_ms"), "8");
        }

        /// 4b-5b: the line's `ack_gap_max_ms`, read at the steps from the
        /// last SACK's instant, a SACK before the task and the train, on a
        /// path that acknowledges no data, handed over 9 ms after its first
        /// write. SACKs 1.9, 4.1 and 6.5 ms after
        /// it, the count moving by one a step: exactly the longest gap, 2.4
        /// ms. SACKs 1.5, 4.2 and 4.8 ms after it, the last two between the
        /// same two steps: 3.3 ms, an upper bound on the longest gap, 2.7 ms,
        /// high by less than the gap between those steps. One SACK inside the
        /// span, or none: `none`, the gap from the SACK before the task left
        /// out.
        #[tokio::test(start_paused = true)]
        async fn the_line_reads_ack_gap_max_between_two_sacks_inside_the_span() {
            // A row: its name, the SACKs' microseconds after the first write,
            // the gap the line reads and the longest gap between two of them.
            type Row = (&'static str, &'static [u64], Option<u64>, Option<u64>);
            let us = Duration::from_micros;
            let rows: [Row; 4] = [
                (
                    "one a step",
                    &[1_900, 4_100, 6_500],
                    Some(2_400),
                    Some(2_400),
                ),
                (
                    "two in a step",
                    &[1_500, 4_200, 4_800],
                    Some(3_300),
                    Some(2_700),
                ),
                ("one", &[2_500], None, None),
                ("none", &[], None, None),
            ];
            for (name, after, gap, longest) in rows {
                let at = Instant::now();
                let mut sacks = vec![at];
                sacks.extend(after.iter().map(|&n| at + us(n)));
                let (_, state) = start_handing_at(
                    Stand {
                        sacks: Mutex::new(sacks),
                        ..stand(Path::Silent)
                    },
                    11,
                )
                .ends(End::Stopped(Stop::Ready))
                .await;
                let facts = state.facts();
                assert_eq!(facts.ack_gap_max, gap.map(us), "{name}");
                if let (Some(gap), Some(longest)) = (facts.ack_gap_max, longest.map(us)) {
                    let step = facts.step_gap_max.expect("a gap between steps");
                    assert!(gap >= longest && gap <= longest + step, "{name}: {gap:?}");
                }
                let want = gap.map_or("none".to_owned(), |gap| whole_ms(us(gap)).to_string());
                assert_eq!(value(&line_of(&state), "ack_gap_max_ms"), want, "{name}");
                assert_eq!(facts.acks, Some(after.len() as u64), "{name}");
            }
        }

        /// A raw stream, as a channel the task writes or watches.
        impl ProbeWriter for Stream {
            async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
                match tokio::time::timeout(bound, self.write(message)).await {
                    Ok(Ok(_)) => Ok(()),
                    Ok(Err(_)) => Err(Unsent::Failed),
                    Err(_) => Err(Unsent::Timeout),
                }
            }

            async fn buffered(&self) -> usize {
                self.buffered_amount()
            }
        }

        /// What a real-association cell watches: the order of the gauges'
        /// first peek and the probe's first write, one counter numbering
        /// both, and the instant of each read of the probe's buffered amount.
        #[derive(Default)]
        struct Watch {
            next: AtomicU64,
            first_peek: Mutex<Option<(u64, Gauges)>>,
            first_send: Mutex<Option<u64>>,
            reads: Mutex<Vec<std::time::Instant>>,
        }

        impl Watch {
            fn number(&self) -> u64 {
                self.next.fetch_add(1, Ordering::SeqCst)
            }

            /// The last read of the probe's buffered amount at or before
            /// `by`: the last step's, for `by` the stop.
            fn read_by(&self, by: std::time::Instant) -> Option<std::time::Instant> {
                let reads = self.reads.lock().unwrap();
                reads.iter().rev().find(|&&read| read <= by).copied()
            }
        }

        /// The association's clock and gauges, the first peek numbered.
        struct Watched {
            meters: SctpMeters,
            watch: Arc<Watch>,
        }

        impl Meters for Watched {
            fn delivery(&self) -> Delivery {
                self.meters.delivery()
            }

            fn acks(&self) -> Acks {
                self.meters.acks()
            }

            fn take(&self) -> Gauges {
                self.meters.take()
            }

            fn peek(&self) -> Gauges {
                let gauges = self.meters.peek();
                let mut first = self.watch.first_peek.lock().unwrap();
                if first.is_none() {
                    *first = Some((self.watch.number(), gauges));
                }
                gauges
            }

            fn take_span(&self) -> Option<AckSample> {
                self.meters.take_span()
            }
        }

        /// `shaped_link`'s raw association as a session's link: `rc-probe`
        /// is its stream 1, which arms the cell's stall at its first write
        /// where the cell gives one, and the session's control channel, a
        /// stream the cell holds, in a slot the cell can fill at any time, as
        /// the session's is (4b-10), here a `Weak` (R11).
        struct Raw {
            agent: Arc<Association>,
            meters: Arc<Watched>,
            watch: Arc<Watch>,
            stall: Option<Arc<StallSlot>>,
            control: Weak<tokio::sync::Mutex<Option<Arc<Stream>>>>,
        }

        struct WatchedProbe {
            stream: Arc<Stream>,
            watch: Arc<Watch>,
            stall: Option<Arc<StallSlot>>,
        }

        impl Link for Raw {
            type Writer = WatchedProbe;
            type Windows = WindowHandle;
            type Control = Stream;

            fn handles(&self) -> Reach<Handles<WindowHandle>> {
                Reach::Ready(Handles {
                    meters: Arc::clone(&self.meters) as Arc<dyn Meters>,
                    pacer: self.agent.pacer(),
                    windows: self.agent.windows(),
                })
            }

            async fn open_probe(&self) -> Result<WatchedProbe, Unopened> {
                let stream = self
                    .agent
                    .open_stream(1, PayloadProtocolIdentifier::Binary)
                    .await
                    .map_err(|_| Unopened::Refused)?;
                Ok(WatchedProbe {
                    stream,
                    watch: Arc::clone(&self.watch),
                    stall: self.stall.clone(),
                })
            }

            fn alive(&self) -> bool {
                true
            }

            fn control(&self) -> Option<Weak<Stream>> {
                channel_in(&self.control)
            }
        }

        impl ProbeWriter for WatchedProbe {
            async fn send_within(&self, message: &Bytes, bound: Duration) -> Result<(), Unsent> {
                let first = {
                    let mut first = self.watch.first_send.lock().unwrap();
                    let none = first.is_none();
                    if none {
                        *first = Some(self.watch.number());
                    }
                    none
                };
                if first && let Some(slot) = &self.stall {
                    slot.arm(HostStall {
                        from: std::time::Instant::now(),
                        len: Duration::from_millis(crate::media_train::cells::STALL),
                    });
                }
                self.stream.send_within(message, bound).await
            }

            async fn buffered(&self) -> usize {
                self.watch
                    .reads
                    .lock()
                    .unwrap()
                    .push(std::time::Instant::now());
                self.stream.buffered_amount()
            }
        }

        /// The task on `shaped_link`'s association, with the session's other
        /// streams opened before it, as a session's channels open before its
        /// video: control on stream 0, a frame's on stream 2. And the
        /// session's control slot, which the task asks for control's stream.
        struct Live {
            conn: Arc<ShapedConn>,
            agent: Arc<Association>,
            viewer: Arc<Association>,
            taken: Arc<AtomicU64>,
            control: Arc<Stream>,
            slot: Arc<tokio::sync::Mutex<Option<Arc<Stream>>>>,
            other: Arc<Stream>,
            watch: Arc<Watch>,
            state: Arc<ProbeState>,
            _guard: DropGuard,
            task: tokio::task::JoinHandle<End>,
        }

        /// What a cell gives the task beside `rc-probe`.
        struct Given {
            /// The viewer's window (0: the vendored default, 1 MiB).
            rwnd: u32,
            path: OpenPath,
            /// Whether control's stream is in the session's slot at the
            /// task's start: the task reads its buffered amount from there.
            /// Otherwise the slot is empty until the cell fills it (4b-10).
            control: bool,
            /// The stall `rc-probe`'s first write arms.
            stall: Option<Arc<StallSlot>>,
        }

        impl Given {
            fn plain(path: OpenPath) -> Self {
                Self {
                    rwnd: 0,
                    path,
                    control: false,
                    stall: None,
                }
            }
        }

        /// Takes 4a's turn first: no timed cell may run beside its peers.
        async fn live((a, b): (ShapedConn, ShapedConn), given: Given) -> Live {
            let conn = Arc::new(a);
            let taken = Arc::new(AtomicU64::new(0));
            let (agent, viewer) = shaped_link::pair_opened(
                conn.clone(),
                Arc::new(b),
                given.rwnd,
                given.path,
                Arc::clone(&taken),
            )
            .await;
            let agent = Arc::new(agent);
            let open = |id| agent.open_stream(id, PayloadProtocolIdentifier::Binary);
            let control = open(0).await.expect("control's stream");
            let other = open(2).await.expect("the other stream");
            let watch = Arc::new(Watch::default());
            let held = given.control.then(|| Arc::clone(&control));
            let slot = Arc::new(tokio::sync::Mutex::new(held));
            let link = Raw {
                agent: Arc::clone(&agent),
                meters: Arc::new(Watched {
                    meters: SctpMeters::new(agent.delivery_clock(), agent.gauges()),
                    watch: Arc::clone(&watch),
                }),
                watch: Arc::clone(&watch),
                stall: given.stall,
                control: Arc::downgrade(&slot),
            };
            let state = Arc::new(ProbeState::default());
            let session_end = CancellationToken::new();
            let (life, guard) = Lifetime::new(&session_end);
            let task = tokio::spawn(run(link, Arc::clone(&state), life));
            Live {
                conn,
                agent,
                viewer,
                taken,
                control,
                slot,
                other,
                watch,
                state,
                _guard: guard,
                task,
            }
        }

        impl Live {
            /// Waits, a tick at a time, until `done` holds.
            async fn until(&self, what: &str, done: impl Fn() -> bool) {
                let by = Instant::now() + Duration::from_secs(60);
                while !done() {
                    assert!(Instant::now() < by, "never: {what}");
                    tokio::time::sleep(TICK).await;
                }
            }

            async fn first_write(&self) -> Instant {
                self.until("the first write", || self.state.first_write().is_some())
                    .await;
                self.state.first_write().expect("the first write")
            }

            /// The task's end, its state and the cell's watch, both ends
            /// closed.
            async fn end(self) -> (End, Arc<ProbeState>, Arc<Watch>) {
                let end = tokio::time::timeout(Duration::from_secs(60), self.task)
                    .await
                    .expect("the task ended")
                    .expect("the task did not panic");
                let _ = self.agent.close().await;
                let _ = self.viewer.close().await;
                (end, self.state, self.watch)
            }
        }

        /// Windows takes the timer out of power throttling's hands for the
        /// timed cells, as 4a's do.
        macro_rules! timed {
            () => {
                #[cfg(target_os = "windows")]
                crate::media_train::cells::keep_timer_resolution();
                #[cfg(target_os = "windows")]
                let _timer = crate::win_timer::TimerResolutionGuard::request_1ms();
            };
        }

        /// C2 on a real association, short: 10,000 bytes written on another
        /// stream while the train runs, and acknowledged, give
        /// `others_bytes=10000`. 8 Mbit/s at 80 ms, path I. Once they are
        /// acknowledged the viewer's acknowledgements are held (a stall on the
        /// agent's host) and the first frame is handed over 30 ms later, so
        /// the train's last step reads `rc-probe`'s buffered amount and then
        /// the clock with no SACK handled between the two: the link's record
        /// (`ShapedConn::parked_since`) shows the agent's reader waiting from
        /// before that step's read to after the task's exit. A run whose
        /// record does not show it, or whose train stopped before the
        /// hand-off, says why and the cell runs again, three runs at most.
        /// It takes 4a's turn: no timed cell may run beside its peers.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn others_bytes_counts_another_streams_bytes_exactly() {
            const OTHERS: usize = 10_000;
            const QUIET: Duration = Duration::from_millis(30);
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            for attempt in 1..=3 {
                let slot = Arc::new(StallSlot::default());
                let pipe = shaped_link::shaped_stalled(
                    8_000_000,
                    ms(40),
                    Duration::from_secs(1),
                    Arc::clone(&slot),
                );
                let live = live(pipe, Given::plain(OpenPath::InitAck)).await;
                live.first_write().await;
                let others = Bytes::from(vec![0x33; OTHERS]);
                live.other.write(&others).await.expect("written");
                live.until("the other stream's acknowledgement", || {
                    live.other.buffered_amount() == 0
                })
                .await;
                slot.arm(HostStall {
                    from: std::time::Instant::now(),
                    len: ms(500),
                });
                tokio::time::sleep(QUIET).await;
                live.state.handoff();
                live.until("the exit", || live.state.outcome().is_some())
                    .await;
                let parked = live.conn.parked_since();
                let (end, state, watch) = live.end().await;
                let facts = state.facts();
                let stop = facts.stop.expect("the stop").at.into_std();
                let why = match (end, parked, watch.read_by(stop)) {
                    (End::Stopped(Stop::Ready), Some(since), Some(read)) if since < read => None,
                    (End::Stopped(Stop::Ready), Some(since), _) => Some(format!(
                        "the agent's reader waited only from {} us before the stop",
                        stop.saturating_duration_since(since).as_micros()
                    )),
                    (End::Stopped(Stop::Ready), None, _) => {
                        Some("the agent's reader was handling a packet".to_owned())
                    }
                    (end, ..) => Some(format!(
                        "the train ended {} ({}) before the hand-off's step",
                        end.as_str(),
                        state.reading().map_or("-", |reading| reading.stop.as_str()),
                    )),
                };
                if let Some(why) = why {
                    println!(
                        "others_bytes_counts_another_streams_bytes_exactly, run {attempt}: {why}"
                    );
                    continue;
                }
                let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
                println!("{}", line.trim_end());
                assert_eq!(facts.others_bytes, Some(OTHERS as u64), "{line}");
                assert_eq!(value(&fields(&line), "others_bytes"), OTHERS.to_string());
                return;
            }
            panic!("no run of three held the agent's reader across the last step");
        }

        /// O10's open path is read before the train's first write, on a real
        /// association (`shaped_link`'s `OpenPath`, 8 Mbit/s at 80 ms, as
        /// O10's cells): the gauges the line's `open_path` reads
        /// (`Facts::start`) are the first peek's, taken before the probe's
        /// first write began, with nothing of the train's in flight or
        /// pending, and they read `cookie_echo` on path C and `init_ack` on
        /// path I. It takes 4a's turn: no timed cell may run beside its peers.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_open_path_is_read_before_the_first_write() {
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            for (path, word) in [
                (OpenPath::CookieEcho, "cookie_echo"),
                (OpenPath::InitAck, "init_ack"),
            ] {
                let pipe = shaped_link::shaped(8_000_000, ms(40), Duration::from_secs(1));
                let live = live(pipe, Given::plain(path)).await;
                live.first_write().await;
                live.state.handoff();
                let (_, state, watch) = live.end().await;
                let start = state.facts().start.expect("the gauges at the start");
                let (peeked, gauges) = (*watch.first_peek.lock().unwrap()).expect("a peek");
                let sent = (*watch.first_send.lock().unwrap()).expect("a write");
                assert!(peeked < sent, "{word}: read after the first write began");
                assert_eq!(start, gauges, "{word}: the line reads the first peek");
                let out = (start.inflight_bytes, start.pending_bytes);
                assert_eq!(out, (0, 0), "{word}: nothing of the train's out");
                assert_eq!(OpenedBy::of(Some(&start)).word(), word);
                let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
                println!("{}", line.trim_end());
                assert_eq!(value(&fields(&line), "open_path"), word);
            }
        }

        /// 4b-5b, the case 4b-5 found on a real association: the agent on
        /// path C, whose association the viewer's COOKIE ECHO established,
        /// holds the peer's window at 0 until its first SACK, and 4b-5 read
        /// `rwnd_min=0` there. The train hands over once a SACK has come:
        /// `rwnd_start` is `none`, the snapshot read before any SACK, and
        /// `rwnd_min` is the viewer's window less what is in flight, above 0;
        /// `acks` counts the SACKs since the first write, above 0. 8 Mbit/s
        /// at 80 ms. It takes 4a's turn: no timed cell may run beside its
        /// peers.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        async fn the_side_that_starts_at_0_reads_the_peers_window_after_a_sack() {
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            let pipe = shaped_link::shaped(8_000_000, ms(40), Duration::from_secs(1));
            let live = live(pipe, Given::plain(OpenPath::CookieEcho)).await;
            let clock = live.agent.delivery_clock();
            live.first_write().await;
            live.until("the first SACK", || clock.acks().count > 0)
                .await;
            live.state.handoff();
            let (_, state, _) = live.end().await;
            let facts = state.facts();
            let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
            println!("{}", line.trim_end());
            let start = facts.start.expect("the gauges at the start");
            assert_eq!(start.rwnd, 0, "the side that holds 0 until its first SACK");
            assert_eq!(facts.rwnd_start, None, "{line}");
            let least = facts.rwnd_min.expect("a window a SACK said");
            assert!(least > 0, "{line}");
            let acks = facts.acks.expect("the SACKs in the span");
            assert!(acks > 0, "{line}");
            let got = fields(&line);
            assert_eq!(value(&got, "rwnd_start"), "none");
            assert_eq!(value(&got, "rwnd_min"), least.to_string());
            assert_eq!(value(&got, "acks"), acks.to_string());
        }

        /// C3 on a real association, measured (D44): a control message written
        /// while the viewer's acknowledgements are held (a stall on the
        /// agent's host, from 300 ms after the train's first write) waits, and
        /// the train yields: `end=yield`, `stop=ready`, a floor. 8 Mbit/s at
        /// 80 ms, path I. The steps read control's amount, so each bar takes
        /// the longest gap between two of them, the same run's `step_gap_max`.
        /// Timed from the cell's write, the stop comes within `YIELD_AFTER`,
        /// the least round trip and two gaps: one until a step first reads the
        /// message, one more until a step reads its stand past the bound. The
        /// stand as the train read it, `control_wait_max`, takes one gap over
        /// `YIELD_AFTER` and the least the rule held at the step before the
        /// one that declared it (`Facts::control_wait_least`): here the run's
        /// least, as the stall holds every SACK from the write to the stop.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_control_message_waiting_past_the_bound_yields() {
            const AFTER: Duration = Duration::from_millis(300);
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            let slot = Arc::new(StallSlot::default());
            let pipe = shaped_link::shaped_stalled(
                8_000_000,
                ms(40),
                Duration::from_secs(1),
                Arc::clone(&slot),
            );
            let live = live(
                pipe,
                Given {
                    control: true,
                    ..Given::plain(OpenPath::InitAck)
                },
            )
            .await;
            let first = live.first_write().await;
            tokio::time::sleep_until(first + AFTER).await;
            slot.arm(HostStall {
                from: std::time::Instant::now(),
                len: Duration::from_secs(1),
            });
            let wrote = Instant::now();
            let message = Bytes::from_static(&[0x63; 64]);
            live.control.write(&message).await.expect("written");
            live.until("the exit", || live.state.outcome().is_some())
                .await;
            live.state.handoff();
            let (end, state, _) = live.end().await;
            let facts = state.facts();
            let reading = state.reading().expect("a reading");
            let least = reading.min_rtt.expect("a least round trip");
            let step_gap_max = facts.step_gap_max.expect("a gap between steps");
            // The stand, as the steps read it: the bound the rule held at the
            // step before the one that declared it, and one step's gap.
            let before = facts.control_wait_least.expect("a least before the stand");
            let bound = YIELD_AFTER + before;
            let bar = bound + step_gap_max;
            // From the cell's own write: a gap more, until a step first reads
            // the message.
            let stop_bar = YIELD_AFTER + least + 2 * step_gap_max;
            let took = facts.stop.expect("the stop").at.duration_since(wrote);
            let stood = facts.control_wait_max;
            println!(
                "a_control_message_waiting_past_the_bound_yields: end {}, stop {}, floor_only {}; \
                 least {least:?}, the step before the stand's {before:?}, step_gap_max \
                 {step_gap_max:?}; bar {stop_bar:?} on the stop; bound {bound:?} and bar \
                 {bar:?} on the stand; from the write to the stop {took:?}; control_wait_max \
                 {stood:?}",
                end.as_str(),
                reading.stop.as_str(),
                reading.floor_only,
            );
            let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
            println!("{}", line.trim_end());
            assert_eq!(end, End::Yield);
            assert_eq!((reading.stop, reading.floor_only), (Stop::Ready, true));
            assert!(
                took <= stop_bar,
                "the stop {took:?} after the write, past {stop_bar:?}"
            );
            assert!(
                stood.is_some_and(|stood| stood <= bar),
                "{stood:?} past {bar:?}"
            );
        }

        /// 4b-10 on a real association, measured (D44): the yield cell's case
        /// with the session's control channel reaching its slot late, as a
        /// viewer's channel whose open arrives after the train's start does.
        /// The slot is empty at the start; 300 ms after the train's first
        /// write the viewer's acknowledgements are held (a stall on the
        /// agent's host), and the cell fills the slot and writes a control
        /// message. The step that finds the channel reads it, and the train
        /// yields: `end=yield`, `stop=ready`, a floor, within the yield cell's
        /// two bars, with `control_found` no earlier than the fill. 8 Mbit/s
        /// at 80 ms, path I. Read once at the start, the channel is never
        /// read and the train stops on its own.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_control_channel_that_opens_late_is_read_and_yields() {
            const AFTER: Duration = Duration::from_millis(300);
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            let slot = Arc::new(StallSlot::default());
            let pipe = shaped_link::shaped_stalled(
                8_000_000,
                ms(40),
                Duration::from_secs(1),
                Arc::clone(&slot),
            );
            let live = live(pipe, Given::plain(OpenPath::InitAck)).await;
            let first = live.first_write().await;
            tokio::time::sleep_until(first + AFTER).await;
            slot.arm(HostStall {
                from: std::time::Instant::now(),
                len: Duration::from_secs(1),
            });
            let filling = Instant::now();
            *live.slot.lock().await = Some(Arc::clone(&live.control));
            let wrote = Instant::now();
            let message = Bytes::from_static(&[0x63; 64]);
            live.control.write(&message).await.expect("written");
            live.until("the exit", || live.state.outcome().is_some())
                .await;
            live.state.handoff();
            let (end, state, _) = live.end().await;
            let facts = state.facts();
            let reading = state.reading().expect("a reading");
            let least = reading.min_rtt.expect("a least round trip");
            let step_gap_max = facts.step_gap_max.expect("a gap between steps");
            let before = facts.control_wait_least.expect("a least before the stand");
            let bound = YIELD_AFTER + before;
            let bar = bound + step_gap_max;
            let stop_bar = YIELD_AFTER + least + 2 * step_gap_max;
            let took = facts.stop.expect("the stop").at.duration_since(wrote);
            let stood = facts.control_wait_max;
            // The train's clock starts at or before its first write, and the
            // ask that found the channel came after the fill began, so
            // `control_found` reads at least this.
            let filled = filling.duration_since(first);
            let found = facts.control_found;
            println!(
                "a_control_channel_that_opens_late_is_read_and_yields: end {}, stop {}, \
                 floor_only {}; the slot filled {filled:?} after the first write, control_found \
                 {found:?}; least {least:?}, the step before the stand's {before:?}, \
                 step_gap_max {step_gap_max:?}; bar {stop_bar:?} on the stop; bound {bound:?} \
                 and bar {bar:?} on the stand; from the write to the stop {took:?}; \
                 control_wait_max {stood:?}",
                end.as_str(),
                reading.stop.as_str(),
                reading.floor_only,
            );
            let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
            println!("{}", line.trim_end());
            assert_eq!(end, End::Yield);
            assert_eq!((reading.stop, reading.floor_only), (Stop::Ready, true));
            assert!(
                found.is_some_and(|found| found >= filled),
                "{found:?} before the fill, {filled:?}"
            );
            assert!(
                took <= stop_bar,
                "the stop {took:?} after the write, past {stop_bar:?}"
            );
            assert!(
                stood.is_some_and(|stood| stood <= bar),
                "{stood:?} past {bar:?}"
            );
        }

        /// D68's case with the session's control stream, measured (D44): a
        /// first-round stall at 50 Mbit/s and 80 ms, behind the viewer's 64
        /// KiB window, path I, which held a cap on trial of three messages
        /// for about 900 ms, and the control stream's chunks wait behind it
        /// in the one ordered FIFO (C3). The stall's SACKs set the least, and
        /// the next round's first sample, at the path's own round trip,
        /// engages a cap on trial. A control message every 20 ms from the
        /// step that engaged it, so that each waits under the cap on trial or
        /// after it: a cap engaged on trial (`trials` engaged above 0), as a
        /// run with none never reached D68's state, and the longest control's
        /// amount stood, `control_wait_max`, is at most `YIELD_AFTER`, the
        /// least the rule held at the step before the one that read it
        /// (`Facts::control_wait_least`) and the same run's `step_gap_max`.
        /// Written from the train's first write, control's first message
        /// mostly met the yield before that sample: it stood from the first
        /// write past `YIELD_AFTER` and the least the stall set, about 225 ms,
        /// and the next round's SACK mostly came later, about 235 ms in
        /// (docs/rate-control.md).
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_cap_on_trial_never_holds_control_past_the_bound() {
            const EVERY: Duration = Duration::from_millis(20);
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            let slot = Arc::new(StallSlot::default());
            let pipe = shaped_link::shaped_stalled(
                50_000_000,
                ms(40),
                Duration::from_secs(1),
                Arc::clone(&slot),
            );
            let live = live(
                pipe,
                Given {
                    rwnd: 64 * 1024,
                    control: true,
                    stall: Some(slot),
                    ..Given::plain(OpenPath::InitAck)
                },
            )
            .await;
            let first = live.first_write().await;
            live.until("a cap on trial, or the exit", || {
                live.state.outcome().is_some()
                    || live
                        .state
                        .facts()
                        .trials
                        .is_some_and(|trials| trials.engaged > 0)
            })
            .await;
            let from = first.elapsed();
            let writer = {
                let (control, state) = (Arc::clone(&live.control), Arc::clone(&live.state));
                tokio::spawn(async move {
                    let message = Bytes::from_static(&[0x63; 64]);
                    let mut n = 0u32;
                    while state.outcome().is_none() {
                        control.write(&message).await.expect("written");
                        n += 1;
                        tokio::time::sleep(EVERY).await;
                    }
                    n
                })
            };
            live.until("the exit", || live.state.outcome().is_some())
                .await;
            let messages = writer.await.expect("the writer");
            live.state.handoff();
            let (end, state, _) = live.end().await;
            let facts = state.facts();
            let reading = state.reading().expect("a reading");
            let step_gap_max = facts.step_gap_max.expect("a gap between steps");
            // The longest stand, as the steps read it: the bound the rule held
            // at the step before the one that read it, and one step's gap.
            let before = facts.control_wait_least;
            let bound = before.map(|before| YIELD_AFTER + before);
            let bar = bound.map(|bound| bound + step_gap_max);
            let stood = facts.control_wait_max;
            println!(
                "a_cap_on_trial_never_holds_control_past_the_bound: end {}, stop {}, trials {:?}; \
                 {messages} control messages from {from:?} after the first write; least {:?}, \
                 the step before the longest stand's {before:?}, step_gap_max {step_gap_max:?}; \
                 bound {bound:?} and bar {bar:?}; control_wait_max {stood:?}",
                end.as_str(),
                reading.stop.as_str(),
                facts.trials,
                reading.min_rtt,
            );
            let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
            println!("{}", line.trim_end());
            let engaged = facts.trials.map_or(0, |trials| trials.engaged);
            assert!(engaged > 0, "no cap engaged on trial: {:?}", facts.trials);
            let bar = bar.expect("a least at the step before the longest stand");
            assert!(
                stood.is_some_and(|stood| stood <= bar),
                "{stood:?} past {bar:?}"
            );
        }

        /// R61, measured (D44): over a TCP leg SCTP sees no loss, so only the
        /// train's other stops bound it. On a deep queue that drops nothing
        /// (60 s, at a 60 ms round trip, as `shaped_link::tcp_shape`'s cells
        /// use it), at 0.4, 2 and 8 Mbit/s, path I: no `loss` stop, the stop
        /// within D38's budget (512 KiB, 2.5 s), and (ruling 21) the first
        /// frame, handed at the stop and written at the release in the pump's
        /// 16 KiB messages on its own stream, reaches the viewer by the
        /// train's own stop bound, 2.5 s from its first write, and one drain:
        /// the time the link takes to carry what was out at the stop and the
        /// frame, and a round trip.
        #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
        #[ignore = "a real-time measurement, not a CI gate (FR-148 D44): see docs/rate-control.md"]
        async fn a_train_on_a_deep_lossless_queue_stops_within_its_budget() {
            const RTT: Duration = Duration::from_millis(60);
            const DEEP: Duration = Duration::from_secs(60);
            const MESSAGE: usize = 16 * 1024;
            const FRAME: usize = 4 * MESSAGE;
            let _turn = crate::media_train::cells::TURN.lock().await;
            timed!();
            let mut broke = Vec::new();
            for bps in [400_000u64, 2_000_000, 8_000_000] {
                let pipe = shaped_link::shaped(bps, RTT / 2, DEEP);
                let live = live(pipe, Given::plain(OpenPath::InitAck)).await;
                let first = live.first_write().await;
                live.until("the stop", || live.state.facts().stop.is_some())
                    .await;
                live.state.handoff();
                live.until("the release", || live.state.facts().unpaced_at.is_some())
                    .await;
                let released = Instant::now();
                let message = Bytes::from(vec![0x46; MESSAGE]);
                for _ in 0..FRAME / MESSAGE {
                    live.other.write(&message).await.expect("the frame");
                }
                let written = live.state.written();
                let read = written + FRAME as u64;
                live.until("the frame read", || {
                    live.taken.load(Ordering::SeqCst) >= read
                })
                .await;
                let arrived = Instant::now();
                live.until("the frame acknowledged", || {
                    live.other.buffered_amount() == 0
                })
                .await;
                let acked = Instant::now();
                let (end, state, _) = live.end().await;
                let facts = state.facts();
                let reading = state.reading().expect("a reading");
                let at_stop = facts
                    .stop
                    .and_then(|stop| stop.gauges)
                    .expect("the stop's gauges");
                let out = at_stop.inflight_bytes + at_stop.pending_bytes;
                // The link serialises packets: 1,228 bytes for 1,200 of payload.
                let wire = |bytes: u64| {
                    Duration::from_nanos(bytes * 1_228 / 1_200 * 8 * 1_000_000_000 / bps)
                };
                let drain = wire(out + FRAME as u64) + RTT;
                let bound = first + DEADLINE + drain;
                let stop = facts.stop.expect("the stop").at;
                println!(
                    "a_train_on_a_deep_lossless_queue_stops_within_its_budget {} kbit/s: end {}, \
                     stop {}, written {} B, duration {:?}, fast_retransmits {}, t3_expiries {}; \
                     out at the stop {out} B, drain {drain:?}; the frame read {:?} after the \
                     stop ({:?} after the release), acknowledged {:?} after the stop; bound {:?} \
                     after the stop",
                    bps / 1_000,
                    end.as_str(),
                    reading.stop.as_str(),
                    reading.written_bytes,
                    reading.duration,
                    reading.fast_retransmits,
                    reading.t3_expiries,
                    arrived.duration_since(stop),
                    arrived.duration_since(released),
                    acked.duration_since(stop),
                    bound.saturating_duration_since(stop),
                );
                let line = one(&TrainLine::of(ctx(), &state).expect("an outcome"));
                println!("{}", line.trim_end());
                if reading.stop == Stop::Loss {
                    broke.push(format!("{bps}: a loss stop"));
                }
                if reading.written_bytes > BUDGET || reading.duration > DEADLINE {
                    broke.push(format!("{bps}: past D38's budget"));
                }
                if arrived > bound {
                    broke.push(format!(
                        "{bps}: the frame past the stop bound and one drain"
                    ));
                }
            }
            assert!(broke.is_empty(), "{broke:?}");
        }
    }

    /// FR-148 P0 step 4b-6 — what the session's fences read of the task's
    /// state: whether the train met the first frame (D35, R18), and a whole
    /// session on the stand-in whose span and burst teach neither the shadow
    /// model nor the path memory (R53, D39).
    mod fences {
        use webrtc::ice_transport::ice_candidate::RTCIceCandidate;

        use crate::encode::governor::{GovernorFlags, RateGovernor, WindowSenderStats};
        use crate::encode::pipe::Ruled;
        use crate::encode::viewer_rate;
        use crate::media_delivery::DeliverySampler;

        use super::*;

        /// D35, R18: `overlapped` is true where the train and the first frame
        /// met: a `ready` stop (the yield's stop is `ready` too), the `yield`
        /// end, or a `lowered` or `skipped_busy` reset. It is false for a
        /// `restored` reset after any other stop, for every reset with no
        /// hand-off, and for a train that never wrote. A `path_changed` end
        /// reads as its stop and its reset say. One row per end and reset,
        /// each read from a task the stand-in ran to its end.
        #[tokio::test(start_paused = true)]
        async fn overlapped_is_true_for_ready_and_skipped_busy() {
            let read = |state: &ProbeState| (state.facts().reset, state.overlapped());
            let out = |s: Stand| Stand {
                inflight: AtomicU64::new(3 * MSG),
                ..s
            };
            let busy = |s: Stand| Stand {
                busy: AtomicU32::new(u32::MAX),
                ..s
            };
            let mut got = Vec::new();
            // The frame came at the third step's take: `ready`. The exit's
            // lowering was written, or found the lock held to its bound.
            let rig = start_handing_at(stand(Path::Instant), 4);
            let (_, state) = rig.ends(End::Stopped(Stop::Ready)).await;
            got.push(("ready, lowered", read(&state)));
            let rig = start_handing_at(busy(stand(Path::Instant)), 4);
            let (_, state) = rig.ends(End::Stopped(Stop::Ready)).await;
            got.push(("ready, skipped_busy", read(&state)));
            // Control's message stuck: `yield`, whose stop is `ready`. No
            // frame came, and the window was restored.
            let control = Arc::new(StandControl::default());
            control.hangs.store(true, Ordering::SeqCst);
            let rig = start(Stand {
                control: holding(&control),
                ..stand(Path::Instant)
            });
            let (_, state) = rig.ends(End::Yield).await;
            assert_eq!(state.reading().map(|r| r.stop), Some(Stop::Ready));
            got.push(("yield, restored", read(&state)));
            // A `budget` stop, and the frame after it: the restore refused
            // while bytes were out, the window lowered or the lock held.
            for (name, s) in [
                ("budget, lowered", out(stand(Path::Instant))),
                ("budget, skipped_busy", busy(stand(Path::Instant))),
            ] {
                let rig = start(s);
                rig.until("ten tries", |r| r.stand.restores().len() >= 10)
                    .await;
                rig.state.handoff();
                let (_, state) = rig.ends(End::Stopped(Stop::Budget)).await;
                got.push((name, read(&state)));
            }
            // Restored before the frame came.
            let rig = start(Stand {
                drain: MSG,
                ..out(stand(Path::Instant))
            });
            rig.until("the restore", |r| r.state.facts().restored_at.is_some())
                .await;
            rig.state.handoff();
            let (_, state) = rig.ends(End::Stopped(Stop::Budget)).await;
            got.push(("budget, restored", read(&state)));
            // The machine's other stops, restored, no frame.
            for (name, path, stop) in [
                ("deadline, restored", Path::Silent, Stop::Deadline),
                ("loss, restored", Path::LossAt(4), Stop::Loss),
                ("stall, restored", Path::StallAfter(2 * MSG), Stop::Stall),
            ] {
                let (_, state) = start(stand(path)).ends(End::Stopped(stop)).await;
                got.push((name, read(&state)));
            }
            // Bytes out to the restore's bound, and no frame.
            let (_, state) = start(out(stand(Path::Instant)))
                .ends(End::Stopped(Stop::Budget))
                .await;
            got.push(("budget, gave_up", read(&state)));
            // A new pair at the stop: `path_changed`, whose reading keeps the
            // machine's stop. It reads as that stop and its reset say: here a
            // `budget` stop, restored before any frame.
            let candidate = |port| RTCIceCandidate {
                port,
                ..RTCIceCandidate::default()
            };
            let pair = |port| {
                Some(RTCIceCandidatePair::new(
                    candidate(port),
                    candidate(port + 1),
                ))
            };
            let pairs = VecDeque::from([
                PairAs::Is(Box::new(pair(5_000))),
                PairAs::Is(Box::new(pair(6_000))),
            ]);
            let changed = Stand {
                pairs: Mutex::new(pairs),
                ..stand(Path::Instant)
            };
            let (_, state) = start(changed).ends(End::PathChanged).await;
            assert_eq!(state.reading().map(|r| r.stop), Some(Stop::Budget));
            got.push(("path_changed, restored", read(&state)));
            // Ends that cut the span: no loop ran.
            let rig = start(stand(Path::Silent));
            rig.until("the first write", rig.first_write()).await;
            rig.session_end.cancel();
            let (_, state) = rig.ends(End::SessionEnd).await;
            got.push(("session_end, not_tried", read(&state)));
            let mut rig = start(stand(Path::Silent));
            rig.until("the first write", rig.first_write()).await;
            drop(rig.guard.take());
            let (_, state) = rig.ends(End::PumpEnded).await;
            got.push(("pump_ended, not_tried", read(&state)));
            let failing = Stand {
                fail_at: Some(3),
                ..stand(Path::Instant)
            };
            let (_, state) = start(failing).ends(End::SendFailed).await;
            got.push(("send_failed, not_tried", read(&state)));
            // No byte written: the frame first, and a skip.
            let rig = start_handing_at(stand(Path::Instant), 2);
            let (_, state) = rig.ends(End::FirstFrameFirst).await;
            assert_eq!(state.written(), 0);
            got.push(("first_frame_first", read(&state)));
            let refused = Stand {
                open: OpenAs::Refused,
                ..stand(Path::Instant)
            };
            let (_, state) = start(refused).ends(End::NoChannel).await;
            got.push(("no_channel", read(&state)));
            let want = [
                ("ready, lowered", (Some(Reset::Lowered), true)),
                ("ready, skipped_busy", (Some(Reset::SkippedBusy), true)),
                ("yield, restored", (Some(Reset::Restored), true)),
                ("budget, lowered", (Some(Reset::Lowered), true)),
                ("budget, skipped_busy", (Some(Reset::SkippedBusy), true)),
                ("budget, restored", (Some(Reset::Restored), false)),
                ("deadline, restored", (Some(Reset::Restored), false)),
                ("loss, restored", (Some(Reset::Restored), false)),
                ("stall, restored", (Some(Reset::Restored), false)),
                ("budget, gave_up", (Some(Reset::GaveUp), false)),
                ("path_changed, restored", (Some(Reset::Restored), false)),
                ("session_end, not_tried", (Some(Reset::NotTried), false)),
                ("pump_ended, not_tried", (Some(Reset::NotTried), false)),
                ("send_failed, not_tried", (Some(Reset::NotTried), false)),
                ("first_frame_first", (None, false)),
                ("no_channel", (None, false)),
            ];
            assert_eq!(got, want);
        }

        /// The calm delivery of the session's windows away from the train.
        const CALM: u32 = 1_200_000;
        /// What a window the train's span overlaps delivers, and the burst's
        /// window after it: the train's bytes, and the first frame behind
        /// them.
        const SPAN_RX: u32 = 9_600_000;
        /// The session's viewer windows, a second each.
        const WINDOWS: u64 = 10;
        /// A Unix second the path memory's close reads.
        const NOW_UNIX: u64 = 1_795_000_000;

        /// What the session's governor holds at its end: the shadow model's
        /// floor, the path memory's best delivery, `Pipe`'s own floor, the
        /// windows the fence kept out, and the rule the `path model` line
        /// names.
        #[derive(Debug, PartialEq, Eq)]
        struct Held {
            model: Option<u32>,
            memory: Option<u32>,
            own: Option<u32>,
            fenced: u32,
            rule: Option<Ruled>,
        }

        /// One session of [`WINDOWS`] viewer windows beside the train `rig`
        /// runs from the session's open, as 4b-8 starts it before the first
        /// frame. The delivery sampler holds the train's state when `hold`
        /// says so, and at a pass every 10 ms hands its span to the governor
        /// as the pump's gate does; window `k` (from 1) delivers `rx(k)`. At
        /// `hand_at` ms the first frame is handed over. Returns what the
        /// governor holds, each window's bounds, and the train's state.
        async fn session(
            rig: Rig,
            hold: bool,
            hand_at: Option<u64>,
            rx: impl Fn(u64) -> u32,
            want: End,
        ) -> (Held, Vec<(Instant, Instant)>, Arc<ProbeState>) {
            let t0 = Instant::now();
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            let flags = GovernorFlags {
                measured_evidence: true,
                ..GovernorFlags::default()
            };
            let open = t0.into_std();
            let mut g = RateGovernor::new(30, 12, flags, 8_000_000, None, open);
            g.pre_encode_tick(3_000_000, crate::encode::MIN_BITRATE_BPS, true, 12, open);
            g.open_memory(None, NOW_UNIX, open);
            let mut sampler = DeliverySampler::new(true).with_budget();
            if hold {
                sampler.hold_probe(Arc::clone(&rig.state));
            }
            let mut windows = Vec::new();
            let mut sent = 0;
            for k in 1..=WINDOWS {
                for pass in 1..=100 {
                    let ms = (k - 1) * 1_000 + pass * 10;
                    tokio::time::sleep_until(at(ms)).await;
                    if hand_at == Some(ms) {
                        rig.state.handoff();
                    }
                    sampler.beside_train_at(&mut g, at(ms).into_std());
                }
                let now = at(k * 1_000).into_std();
                let bps = rx(k);
                sent += u64::from(bps) / 8;
                g.note_window_sender(WindowSenderStats {
                    inflight_bytes: 1_500,
                    budget_bytes: 128_000,
                    gate_skips: 0,
                    send_wait_max_ms: 1.0,
                    send_wait_avg_ms: Some(0.5),
                    frames_sent: 30,
                    stalled_passes: 0,
                    opening: false,
                });
                let w = g.tick_viewer_window(
                    now,
                    30,
                    || viewer_rate::pack_report(30, false),
                    || viewer_rate::pack_age_with_arrival(28, 17, 30, 26),
                    || viewer_rate::pack_link(bps, 0),
                    true,
                    |o| o,
                    sent,
                );
                assert!(w.is_some(), "window {k} is due");
                g.pre_encode_tick(3_000_000, crate::encode::MIN_BITRATE_BPS, true, 12, now);
                windows.push((at((k - 1) * 1_000), at(k * 1_000)));
            }
            let (_, state) = rig.ends(want).await;
            let end = at(WINDOWS * 1_000).into_std();
            let view = g.path_view(end, None);
            let held = Held {
                model: view.model_floor.map(|f| f.bps),
                memory: g.memory().closing(end, NOW_UNIX).best.map(|(bps, _)| bps),
                own: g.belief_bps(end).1,
                fenced: g.probe_windows(),
                rule: view.model_ruled.map(|(rule, _)| rule),
            };
            (held, windows, state)
        }

        /// The windows any part of which lay inside the span the task
        /// recorded: from its first write to its end.
        fn spanned(state: &ProbeState, windows: &[(Instant, Instant)]) -> u32 {
            let first = state.first_write().expect("the train wrote");
            let (end, _) = state.span_end().expect("the span closed");
            let n = windows
                .iter()
                .filter(|(from, to)| *from < end && *to > first)
                .count();
            u32::try_from(n).unwrap()
        }

        /// R53, D39: the train's bytes are the probe's provenance and never
        /// the floor. A whole session on the stand-in: the train runs from the
        /// open, the delivery sampler holds its state and hands its span to
        /// the governor at every pass, and the viewer windows the span
        /// overlaps, and the burst's after it, deliver 9.6 Mbit/s, the others
        /// 1.2. Neither the shadow model nor the path memory takes any of
        /// the span's, while `Pipe`'s own floor does; with no probe state the
        /// same session teaches both. Two trains: a `ready` stop whose reset,
        /// `lowered`, is known at the span's bound; and a `budget` stop whose
        /// frame comes 2.5 s in, after the drain, its `lowered` known then,
        /// the windows before it delivering nothing.
        #[tokio::test(start_paused = true)]
        async fn the_train_reaches_no_model_and_no_memory() {
            let ready = || start_handing_at(stand(Path::Silent), 4);
            let rx = |k: u64| if k <= 6 { SPAN_RX } else { CALM };
            let (held, windows, state) =
                session(ready(), true, None, rx, End::Stopped(Stop::Ready)).await;
            assert_eq!(state.facts().reset, Some(Reset::Lowered));
            let first = state.first_write().expect("the train wrote");
            assert_eq!(state.span_end(), Some((first + SPAN, SpanEnd::Bound)));
            let n = spanned(&state, &windows);
            assert!((5..=6).contains(&n), "{n} windows in the span");
            let fenced = Held {
                model: Some(CALM),
                memory: Some(CALM),
                own: Some(SPAN_RX),
                fenced: n + 1,
                rule: Some(Ruled::Probe),
            };
            assert_eq!(held, fenced, "ready");
            let (twin, _, _) = session(ready(), false, None, rx, End::Stopped(Stop::Ready)).await;
            let taught = Held {
                model: Some(SPAN_RX),
                memory: Some(SPAN_RX),
                own: Some(SPAN_RX),
                fenced: 0,
                rule: None,
            };
            assert_eq!(twin, taught, "with no probe state");

            let late = start(Stand {
                inflight: AtomicU64::new(3 * MSG),
                ..stand(Path::Instant)
            });
            let rx = |k: u64| match k {
                1 | 2 => 0,
                3 => SPAN_RX,
                _ => CALM,
            };
            let budget = End::Stopped(Stop::Budget);
            let (held, windows, state) = session(late, true, Some(2_500), rx, budget).await;
            assert_eq!(state.facts().reset, Some(Reset::Lowered));
            let (end, how) = state.span_end().expect("the span closed");
            assert_eq!(how, SpanEnd::Drained);
            let handed = state.handed().expect("the frame came").at;
            assert!(end < handed, "the frame came after the drain");
            assert_eq!(spanned(&state, &windows), 1);
            let fenced = Held {
                model: Some(CALM),
                memory: Some(CALM),
                own: Some(SPAN_RX),
                fenced: 2,
                rule: Some(Ruled::Probe),
            };
            assert_eq!(held, fenced, "a late frame");
        }
    }
}

/// FR-148 P0 step 4b-7's cells: the switch's words, the entry points' calls,
/// and their helper's line. The sampler's read beside the path model's is
/// `media_delivery::probe_switch`'s.
#[cfg(test)]
mod switch {
    use bson::oid::ObjectId;

    use super::line_tests::{BEFORE_THE_FIRST_WRITE, SKIPS, fields, logged};
    use super::*;
    use crate::media_delivery::Pump;

    /// D37 and R25: only `open` reads `open`, and FR-148 P3-3's `session`
    /// reads `session`. Unset, `off`, D37's retired `train`, the siblings'
    /// `on` and `shadow`, `OPEN`, `open` with a space beside it, and
    /// `follow`, which P3-4 adds with its first reader, each read `off`, as
    /// will a word a later build adds.
    #[test]
    fn mode_of_reads_only_off_open_and_session() {
        assert_eq!(mode_of(Some("open")), Mode::Open);
        assert_eq!(mode_of(Some("session")), Mode::Session);
        for value in [
            None,
            Some("off"),
            Some("train"),
            Some("on"),
            Some("shadow"),
            Some("OPEN"),
            Some("Open"),
            Some(" open"),
            Some("open "),
            Some("SESSION"),
            Some("session "),
            Some("follow"),
            Some(""),
            Some("1"),
        ] {
            assert_eq!(mode_of(value), Mode::Off, "{value:?}");
        }
        for mode in [Mode::Off, Mode::Open, Mode::Session] {
            assert_eq!(mode_of(Some(mode.word())), mode, "{mode:?}");
        }
        assert_eq!(
            [Mode::Off.word(), Mode::Open.word(), Mode::Session.word()],
            ["off", "open", "session"]
        );
        assert!(Mode::Session.probes() && !Mode::Open.probes() && !Mode::Off.probes());
    }

    /// FR-148 P3-3, R25: master's parser before P3-3, copied verbatim, reads
    /// `session` as `off`, the safe direction: an agent that has not taken
    /// this build runs no train and no probe where the key says `session`.
    #[test]
    fn an_older_mode_of_reads_session_as_off() {
        #[derive(Debug, PartialEq, Eq)]
        enum Older {
            Off,
            Open,
        }
        fn older_mode_of(value: Option<&str>) -> Older {
            match value {
                Some("open") => Older::Open,
                _ => Older::Off,
            }
        }
        assert_eq!(older_mode_of(Some("session")), Older::Off);
        assert_eq!(older_mode_of(Some("follow")), Older::Off);
        assert_eq!(older_mode_of(Some("open")), Older::Open);
        // The copy is master's: the build's own parser agrees on every word
        // master knew.
        for value in [None, Some("off"), Some("open"), Some("train"), Some("")] {
            let ours = match mode_of(value) {
                Mode::Open => Older::Open,
                Mode::Off | Mode::Session => Older::Off,
            };
            assert_eq!(ours, older_mode_of(value), "{value:?}");
        }
    }

    /// `src` with every space taken out, and a comma before a closing paren
    /// too, so a pin reads a call however it is wrapped.
    pub(super) fn squeezed(src: &str) -> String {
        let src: String = src.split_whitespace().collect();
        src.replace(",)", ")")
    }

    /// The body of `async fn <name>(` in `peer.rs` as compiled, to its closing
    /// brace at the start of a line.
    pub(super) fn peer_fn(name: &str) -> String {
        let src = include_str!("peer.rs").replace("\r\n", "\n");
        let head = format!("async fn {name}(");
        assert_eq!(src.matches(&head).count(), 1, "one {head:?} in peer.rs");
        let rest = &src[src.find(&head).unwrap()..];
        rest[..rest.find("\n}\n").expect("the fn's end")].to_owned()
    }

    /// C9, R34 and R19: each wrapper's one call into the helper, read from
    /// `peer.rs` as compiled, so this cell runs in every lane while the
    /// wrappers build only with their features. The FFmpeg wrapper calls it
    /// where `try_join` hands it a guard, before the guard's wait, with
    /// `follower` and the entry it tracks: `open` at the session's open, and
    /// `redispatch` once a pipeline it followed closed. The VP9-444 wrapper
    /// calls it once, before its loop, with `vp9_444` and `open`. The helper
    /// reads the switch first, and under `off` returns before any other read
    /// or write.
    #[test]
    fn every_entry_point_reads_the_switch() {
        const CALL: &str = "crate::media_probe::skip(";
        let follower = "crate::media_probe::skip(session_id,crate::media_delivery::Pump::FfmpegDc,\
                        entry,crate::media_probe::Why::Follower);";
        let ffmpeg = squeezed(&peer_fn("run_ffmpeg_dc_session"));
        assert_eq!(
            ffmpeg.matches(CALL).count(),
            1,
            "the FFmpeg wrapper's one call"
        );
        let tracked = "letmutentry=crate::media_probe::EntryKind::Open;loop{";
        let joined = "ifletSome(guard)=crate::media_share::try_join(";
        let waits = "matchguard.detached().await{";
        let [tracked, joined, called, waits] = [tracked, joined, follower, waits]
            .map(|text| ffmpeg.find(text).unwrap_or_else(|| panic!("{text}")));
        assert!(
            tracked < joined && joined < called && called < waits,
            "the follower's call sits where try_join hands the guard, before its wait"
        );
        let closed = &ffmpeg[ffmpeg.find("DetachReason::PipelineClosed=>{").unwrap()..];
        let closed = &closed[..closed.find("continue;").expect("the re-dispatch")];
        assert!(
            closed.contains("entry=crate::media_probe::EntryKind::Redispatch;"),
            "a re-dispatch joins again as `redispatch`: {closed}"
        );
        let vp9 = squeezed(&peer_fn("run_vp9_444_dc_session"));
        let once = "crate::media_probe::skip(session_id,crate::media_delivery::Pump::Vp9444Dc,\
                    crate::media_probe::EntryKind::Open,crate::media_probe::Why::Vp9444);loop{";
        assert_eq!(
            vp9.matches(CALL).count(),
            1,
            "the VP9-444 wrapper's one call"
        );
        assert!(vp9.contains(once), "once, before the loop: {vp9}");
        // The helper's own source, up to the first test module after it, so
        // these needles never find themselves.
        let own = include_str!("media_probe.rs").replace("\r\n", "\n");
        let own = &own[own.find("\npub fn skip(").expect("the helper")..];
        let own = squeezed(&own[..own.find("\n#[cfg(test)]").expect("the tests")]);
        assert!(own.contains("){skip_under(mode(),session_id,pump,entry,why);}"));
        let under = &own[own.find("fnskip_under(").expect("its body")..];
        let off = under
            .find("){ifmode==Mode::Off{return;}")
            .expect("off returns first");
        for read in [
            "letctx",
            "media_inflight::mode()",
            "media_deadline::mode()",
            "emit_train(",
        ] {
            assert!(
                under.find(read).is_some_and(|at| off < at),
                "{read} after off's return"
            );
        }
    }

    /// C9: under `open` the helper writes one skip line a call, naming the
    /// `why` it was given (each of the ten words, and each end before the
    /// first write), after the entry point's context: its session, pump and
    /// entry, `carrier=unknown`, and the two switches as it reads them.
    /// Under `off` it writes nothing at all.
    #[test]
    fn the_skip_helper_names_each_why() {
        let session = ObjectId::parse_str("65a1b2c3d4e5f60718293a4b").unwrap();
        let budget = crate::media_inflight::mode().word();
        let lane = crate::media_deadline::mode().word();
        let ended = BEFORE_THE_FIRST_WRITE.map(|(end, word)| (Why::Ended(end), word));
        let mut named = 0;
        for (why, word) in SKIPS.into_iter().chain(ended) {
            for (pump, entry) in [
                (Pump::FfmpegDc, EntryKind::Open),
                (Pump::FfmpegDc, EntryKind::Redispatch),
                (Pump::Vp9444Dc, EntryKind::Open),
            ] {
                let off = logged(|| skip_under(Mode::Off, session, pump, entry, why));
                assert_eq!(off, "", "{word}: off writes nothing");
                let out = logged(|| skip_under(Mode::Open, session, pump, entry, why));
                assert_eq!(out.lines().count(), 1, "{word}: one line: {out:?}");
                assert!(out.contains(" INFO "), "{word}: at INFO: {out:?}");
                let want = [
                    ("session_id", "65a1b2c3d4e5f60718293a4b"),
                    ("pump", pump.word()),
                    ("entry", entry.word()),
                    ("ran", "false"),
                    ("why", word),
                    ("carrier", "unknown"),
                    ("budget", budget),
                    ("lane", lane),
                ]
                .map(|(name, value)| (name.to_owned(), value.to_owned()));
                assert_eq!(fields(&out), want, "{out:?}");
                named += 1;
            }
        }
        assert_eq!(named, 3 * (SKIPS.len() + BEFORE_THE_FIRST_WRITE.len()));
    }
}

/// FR-148 P0 step 4b-8 — the leader pump's [`start`]: nothing at all under
/// `off`; under `open` each skip the leader decides, with its line, and the
/// train where none holds; the opener's write through the train's state; and
/// the pins that hold the pump's calls where the plan puts them, read from
/// `peer.rs` as compiled, so they run in every lane while the pump builds only
/// with `ffmpeg-encoder`.
#[cfg(test)]
mod leader {
    use bson::oid::ObjectId;

    use super::line_tests::{fields, logged, logged_async, one};
    use super::switch::{peer_fn, squeezed};
    use super::tests::{close, connected, peer};
    use super::*;
    use crate::media_deadline::{self, CarrierClass};
    use crate::media_delivery::{DeliverySampler, Pump};
    use crate::media_inflight;

    const SESSION: &str = "65a1b2c3d4e5f60718293a4b";

    /// An entry under a session's end of its own.
    fn entry(kind: EntryKind, stats_new: bool) -> Entry {
        Entry {
            session_end: CancellationToken::new(),
            session_id: ObjectId::parse_str(SESSION).unwrap(),
            kind,
            stats_new,
        }
    }

    /// A sampler as a pump that read `ROOMLERD_PATH_PROBE=open` builds it,
    /// the path model at its default (`shadow`) and both lanes `off`.
    fn open() -> DeliverySampler {
        DeliverySampler::new(true).with_path_probe(Mode::Open)
    }

    /// [`start`] on `pc` with an empty control slot: the probe it answers,
    /// and what it logged.
    async fn started(
        entry: Entry,
        pc: &Arc<RTCPeerConnection>,
        sampler: &mut DeliverySampler,
        constrained: bool,
    ) -> (Probe, String) {
        let control = Arc::new(tokio::sync::Mutex::new(None));
        logged_async(start(entry, pc, &control, sampler, constrained)).await
    }

    /// The train's first write, once it has made one: 10 s at most.
    async fn first_write(state: &ProbeState) {
        let by = Instant::now() + Duration::from_secs(10);
        while state.first_write().is_none() {
            assert!(Instant::now() < by, "the train never wrote");
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }

    /// The leader's line for `entry`, its fields in their order.
    fn skip_line(
        entry: EntryKind,
        why: &str,
        carrier: CarrierClass,
        budget: media_inflight::Mode,
        lane: media_deadline::Mode,
    ) -> Vec<(String, String)> {
        [
            ("session_id", SESSION),
            ("pump", "ffmpeg-dc"),
            ("entry", entry.word()),
            ("ran", "false"),
            ("why", why),
            ("carrier", carrier.word()),
            ("budget", budget.word()),
            ("lane", lane.word()),
        ]
        .map(|(name, value)| (name.to_owned(), value.to_owned()))
        .to_vec()
    }

    /// The fields of the one line `out` holds, at INFO.
    fn the_line(out: &str) -> Vec<(String, String)> {
        assert_eq!(out.lines().count(), 1, "one line: {out:?}");
        assert!(out.contains(" INFO "), "at INFO: {out:?}");
        fields(out)
    }

    /// A line context on `carrier`, both switches `off`.
    fn context(carrier: CarrierClass) -> LineContext {
        LineContext {
            session_id: ObjectId::parse_str(SESSION).unwrap(),
            pump: Pump::FfmpegDc,
            entry: EntryKind::Open,
            carrier,
            budget: media_inflight::Mode::Off,
            lane: media_deadline::Mode::Off,
        }
    }

    /// The task's outcome, once it has one: 10 s at most.
    async fn outcome(state: &ProbeState) -> End {
        let by = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(end) = state.outcome() {
                return end;
            }
            assert!(Instant::now() < by, "the task never ended");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }

    /// D37, R23: under `off`, the default, the leader's start returns before
    /// anything else: it writes no line, opens no channel, spawns no task and
    /// hands the sampler nothing. The positive controls, on the same pair: a
    /// start under `open` with `PATH_MODEL=off` writes its line in the same
    /// capture, and one with nothing to skip starts the train, whose
    /// `rc-probe` the viewer sees open, as it saw nothing open before.
    /// It takes 4a's turn: no timed cell may run beside its peers.
    #[tokio::test]
    async fn off_creates_no_channel_no_task_no_line() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let (viewer, device, mut opened) = connected().await;
        let control = Arc::new(tokio::sync::Mutex::new(None));
        let mut off = DeliverySampler::new(true).with_path_probe(Mode::Off);
        let mut forced = DeliverySampler::new(false).with_path_probe(Mode::Open);
        let ((quiet, written), out) = logged_async(async {
            let at_open = || entry(EntryKind::Open, true);
            let quiet = start(at_open(), &device, &control, &mut off, true).await;
            let written = start(at_open(), &device, &control, &mut forced, true).await;
            (quiet, written)
        })
        .await;
        roomler_log_capture::saw(&out, "why=path_model_off");
        assert_eq!(out.lines().count(), 1, "off wrote no line: {out:?}");
        assert!(quiet.state().is_none() && off.held_probe().is_none());
        assert!(written.state().is_none() && forced.held_probe().is_none());
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(opened.try_recv().is_err(), "off opened no channel");
        let mut on = open();
        let train = start(
            entry(EntryKind::Open, true),
            &device,
            &control,
            &mut on,
            false,
        )
        .await;
        let state = train.state().expect("the train started");
        assert!(on.held_probe().is_some_and(|held| Arc::ptr_eq(held, state)));
        let channel = tokio::time::timeout(Duration::from_secs(10), opened.recv())
            .await
            .expect("the train's channel within 10 s")
            .expect("a channel");
        assert_eq!(channel.label(), PROBE_LABEL);
        drop(train);
        close(viewer, device).await;
    }

    /// D40, ruling Q11: a pump that a spill or an owner's re-dispatch entered
    /// runs no train, and its leader writes `spilled` or `redispatch`, ahead
    /// of the stats path, the lane `on` and the budget `on` on a relay. The
    /// wrapper's spill arm sets the entry it hands the leader (4b-7 set the
    /// re-dispatch's).
    #[tokio::test]
    async fn a_spilled_or_redispatched_entry_writes_its_skip_line() {
        let pc = peer().await;
        let (budget_off, budget_on) = (media_inflight::Mode::Off, media_inflight::Mode::On);
        for (kind, why) in [
            (EntryKind::Spilled, "spilled"),
            (EntryKind::Redispatch, "redispatch"),
        ] {
            for (stats_new, lane, budget) in [
                (true, media_deadline::Mode::Off, budget_off),
                (false, media_deadline::Mode::On, budget_on),
            ] {
                let mut sampler = open().with_deadline(lane);
                if budget == budget_on {
                    sampler = sampler.with_budget_on();
                }
                let (probe, out) = started(entry(kind, stats_new), &pc, &mut sampler, true).await;
                assert!(probe.state().is_none() && sampler.held_probe().is_none());
                let want = skip_line(kind, why, CarrierClass::Unknown, budget, lane);
                assert_eq!(the_line(&out), want, "{why}, stats new {stats_new}");
            }
        }
        let wrapper = squeezed(&peer_fn("run_ffmpeg_dc_session"));
        let spill = &wrapper[wrapper
            .find("DetachReason::Spilled=>{")
            .expect("the spill arm")..];
        let spill = &spill[..spill.find('}').expect("its end")];
        assert!(
            spill.ends_with(";entry=crate::media_probe::EntryKind::Spilled;"),
            "{spill}"
        );
        let _ = pc.close().await;
    }

    /// D40, O8: the mesh relay runs no train, and the leader writes
    /// `mesh_relay` with the carrier it read; every other carrier the pick
    /// can read runs it, and one it cannot writes `carrier_unknown`. A mesh
    /// pair needs the overlay, so this reads the leader's skip on each
    /// carrier as `start` reads it, then the line it writes.
    #[test]
    fn the_mesh_relay_writes_its_skip_line() {
        for carrier in CarrierClass::ALL {
            let want = match carrier {
                CarrierClass::MeshRelay => Some(Why::MeshRelay),
                CarrierClass::Unknown => Some(Why::CarrierUnknown),
                _ => None,
            };
            for constrained in [false, true] {
                let ctx = context(carrier);
                assert_eq!(leader_skip(&ctx, true, constrained), want, "{carrier:?}");
            }
        }
        let ctx = context(CarrierClass::MeshRelay);
        let line = one(&TrainLine::skipped(ctx, Why::MeshRelay));
        let want = skip_line(
            EntryKind::Open,
            "mesh_relay",
            CarrierClass::MeshRelay,
            ctx.budget,
            ctx.lane,
        );
        assert_eq!(fields(&line), want);
    }

    /// Q10: a carrier the pick cannot read (no pair selected yet, or the far
    /// end's relay) may be the mesh relay, so the leader runs no train and
    /// writes `carrier_unknown`. The positive control: the same start on a
    /// connected pair reads `direct` and starts the train, and writes no
    /// line of its own: the task writes the train's once it ends.
    /// It takes 4a's turn: no timed cell may run beside its peers.
    #[tokio::test]
    async fn an_unknown_carrier_writes_its_skip_line() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let pc = peer().await;
        let mut sampler = open();
        let (probe, out) = started(entry(EntryKind::Open, true), &pc, &mut sampler, false).await;
        assert!(probe.state().is_none() && sampler.held_probe().is_none());
        let ctx = context(CarrierClass::Unknown);
        let want = skip_line(
            EntryKind::Open,
            "carrier_unknown",
            CarrierClass::Unknown,
            ctx.budget,
            ctx.lane,
        );
        assert_eq!(the_line(&out), want);
        let _ = pc.close().await;
        let (viewer, device, _opened) = connected().await;
        let (carrier, _) = media_deadline::class_now(&device).await;
        assert_eq!(carrier, CarrierClass::Direct);
        let mut sampler = open();
        let (probe, out) =
            started(entry(EntryKind::Open, true), &device, &mut sampler, false).await;
        assert_eq!(out, "", "the start writes no line where the train runs");
        let state = probe.state().expect("the train started");
        assert!(
            sampler
                .held_probe()
                .is_some_and(|held| Arc::ptr_eq(held, state))
        );
        drop(probe);
        close(viewer, device).await;
    }

    /// Ruling Q6: where the in-flight budget acts on the session, `on` on a
    /// relay (the pump's `constrained`, the read the budget acts on), the
    /// leader runs no train and writes `budget_on`. `on` on a session that is
    /// not constrained, and `shadow` or `off` on one that is, skip nothing:
    /// on a carrier that runs the train, the train runs.
    #[tokio::test]
    async fn budget_on_on_a_relay_writes_its_skip_line() {
        use media_inflight::Mode::{Off, On, Shadow};
        let pc = peer().await;
        let lane = media_deadline::Mode::Off;
        for (budget, constrained, why) in [
            (On, true, "budget_on"),
            (On, false, "carrier_unknown"),
            (Shadow, true, "carrier_unknown"),
            (Off, true, "carrier_unknown"),
        ] {
            let mut sampler = match budget {
                On => open().with_budget_on(),
                Shadow => open().with_budget(),
                Off => open(),
            };
            let (probe, out) =
                started(entry(EntryKind::Open, true), &pc, &mut sampler, constrained).await;
            assert!(probe.state().is_none(), "{budget:?}, {constrained}");
            let want = skip_line(EntryKind::Open, why, CarrierClass::Unknown, budget, lane);
            assert_eq!(the_line(&out), want, "{budget:?}, {constrained}");
        }
        let direct = context(CarrierClass::Direct);
        let on = LineContext {
            budget: On,
            ..direct
        };
        assert_eq!(leader_skip(&on, true, true), Some(Why::BudgetOn));
        assert_eq!(leader_skip(&on, true, false), None);
        for budget in [Shadow, Off] {
            let ctx = LineContext { budget, ..direct };
            assert_eq!(leader_skip(&ctx, true, true), None, "{budget:?}");
        }
        let _ = pc.close().await;
    }

    /// Ruling Q7: under the deadline lane `on` the leader runs no train, on
    /// any carrier, and writes `deadline_on`; `shadow` and `off` skip
    /// nothing.
    #[tokio::test]
    async fn deadline_on_writes_its_skip_line() {
        use media_deadline::Mode::{Off, On, Shadow};
        let pc = peer().await;
        let budget = media_inflight::Mode::Off;
        for (lane, why) in [
            (On, "deadline_on"),
            (Shadow, "carrier_unknown"),
            (Off, "carrier_unknown"),
        ] {
            let mut sampler = open().with_deadline(lane);
            let (probe, out) =
                started(entry(EntryKind::Open, true), &pc, &mut sampler, false).await;
            assert!(probe.state().is_none(), "{lane:?}");
            let want = skip_line(EntryKind::Open, why, CarrierClass::Unknown, budget, lane);
            assert_eq!(the_line(&out), want, "{lane:?}");
        }
        for carrier in CarrierClass::ALL {
            let on = LineContext {
                lane: On,
                ..context(carrier)
            };
            assert_eq!(
                leader_skip(&on, true, false),
                Some(Why::DeadlineOn),
                "{carrier:?}"
            );
            let shadow = LineContext { lane: Shadow, ..on };
            let skip = leader_skip(&shadow, true, false);
            assert_ne!(skip, Some(Why::DeadlineOn), "{carrier:?}");
        }
        let _ = pc.close().await;
    }

    /// Ruling Q8: `PATH_MODEL=off`, P0's kill switch, forces the probe off.
    /// A pump that read `open` beside it writes `path_model_off`, ahead of
    /// every other skip, and reads nothing more: its line says
    /// `carrier=unknown` on a pair whose carrier reads `direct`. A pump that
    /// read the probe `off` writes nothing, read from the same capture. The
    /// path model's `shadow` and `on` force nothing: the carrier is read.
    /// It takes 4a's turn: no timed cell may run beside its peers.
    #[tokio::test]
    async fn path_model_off_writes_its_skip_line() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let (viewer, device, _opened) = connected().await;
        let (carrier, _) = media_deadline::class_now(&device).await;
        assert_eq!(carrier, CarrierClass::Direct);
        let (lane, budget) = (media_deadline::Mode::On, media_inflight::Mode::On);
        let model_off = || {
            DeliverySampler::new(false)
                .with_deadline(lane)
                .with_budget_on()
        };
        let mut forced = model_off().with_path_probe(Mode::Open);
        let mut unset = model_off();
        let ((forced_probe, unset_probe), out) = logged_async(async {
            let control = Arc::new(tokio::sync::Mutex::new(None));
            let spilled = || entry(EntryKind::Spilled, false);
            let f = start(spilled(), &device, &control, &mut forced, true).await;
            let u = start(spilled(), &device, &control, &mut unset, true).await;
            (f, u)
        })
        .await;
        roomler_log_capture::saw(&out, "why=path_model_off");
        let want = skip_line(
            EntryKind::Spilled,
            "path_model_off",
            CarrierClass::Unknown,
            budget,
            lane,
        );
        assert_eq!(the_line(&out), want);
        assert!(forced_probe.state().is_none() && unset_probe.state().is_none());
        assert!(forced.held_probe().is_none() && unset.held_probe().is_none());
        assert_eq!(
            Mode::Open.beside(crate::media_delivery::Mode::On),
            Mode::Open
        );
        let mut shadow = open().with_deadline(lane);
        let (probe, out) = started(entry(EntryKind::Open, true), &device, &mut shadow, false).await;
        assert!(probe.state().is_none());
        let off = media_inflight::Mode::Off;
        let want = skip_line(
            EntryKind::Open,
            "deadline_on",
            CarrierClass::Direct,
            off,
            lane,
        );
        assert_eq!(the_line(&out), want);
        close(viewer, device).await;
    }

    /// R3, C9: the FFmpeg pump starts the train once, after it read the
    /// transport and its lanes read the session's carrier, and before
    /// capture opens: beside the session's open, with the `constrained` the
    /// budget acts on.
    #[test]
    fn the_train_starts_after_the_lanes_and_before_capture() {
        let pump = squeezed(&peer_fn("media_pump_ffmpeg_dc"));
        assert_eq!(pump.matches("media_probe::start(").count(), 1, "one start");
        let at = |text: &str| pump.find(text).unwrap_or_else(|| panic!("{text}"));
        let transport = at("letmutconstrained=detect_constrained_transport(&pc,session_id).await;");
        let lanes = at(
            "letlanes=crate::media_deadline::Pump::start(session_id,&pc,delivery.deadline()).await;",
        );
        let start = at(
            "letprobe=crate::media_probe::start(entry,&pc,&control_dc,&mutdelivery,constrained).await;",
        );
        let capture = at("letmutcapturer=capture::open_async(");
        assert!(
            transport < lanes && lanes < start && start < capture,
            "transport {transport}, lanes {lanes}, start {start}, capture {capture}"
        );
    }

    /// Ruling C4, D86: the pump's seam hands the first frame over before the
    /// frame reaches the send task. The sampler's `on_media_write` calls the
    /// train's `handoff` first, where it holds a state, and records it once;
    /// and the FFmpeg pump calls the seam before its `try_send`.
    #[tokio::test]
    async fn the_seam_precedes_the_handoff() {
        let pc = peer().await;
        let session_id = ObjectId::parse_str(SESSION).unwrap();
        let state = Arc::new(ProbeState::default());
        let mut sampler = DeliverySampler::new(true);
        sampler.on_media_write(&pc, session_id, Pump::FfmpegDc);
        sampler.hold_probe(Arc::clone(&state));
        assert!(!state.is_handed());
        sampler.on_media_write(&pc, session_id, Pump::FfmpegDc);
        assert!(state.is_handed(), "the seam hands the first frame over");
        let first = state.handed().expect("the hand-off").at;
        sampler.on_media_write(&pc, session_id, Pump::FfmpegDc);
        assert_eq!(state.handed().map(|h| h.at), Some(first), "once");
        let src = include_str!("media_delivery.rs").replace("\r\n", "\n");
        let body = &src[src.find("\n    pub fn on_media_write(").expect("the seam")..];
        let body = squeezed(&body[..body.find("\n    }\n").expect("its end")]);
        let first = "pump:Pump){ifletSome(probe)=self.probe.as_deref(){probe.handoff();}\
                     self.on_first_write(";
        assert!(body.contains(first), "the hand-off first: {body}");
        let pump = squeezed(&peer_fn("media_pump_ffmpeg_dc"));
        let seam = "delivery.on_media_write(&pc,session_id,crate::media_delivery::Pump::FfmpegDc);";
        assert_eq!(pump.matches(seam).count(), 1, "the pump's one seam");
        let after = &pump[pump.find(seam).unwrap() + seam.len()..];
        let send = after
            .find("send_tx.try_send(")
            .expect("the send task's hand-off");
        let between = &after[..send];
        assert!(
            !between.contains(';'),
            "the send is the seam's next statement: {between}"
        );
        let _ = pc.close().await;
    }

    /// C9, D36: the FFmpeg data-channel pump is the one that starts a train:
    /// one call in `peer.rs`, in its body, none in the dispatcher, the
    /// wrappers or the VP9-444 pump; and no pump hands a sampler a train's
    /// state but through it, or, since FR-148 P3-3, through the VP9-444 pump's
    /// `start_session`, which starts the session's probes with no train.
    #[test]
    fn only_the_ffmpeg_pump_starts_a_train() {
        let src = include_str!("peer.rs").replace("\r\n", "\n");
        let call = "media_probe::start(";
        assert_eq!(src.matches(call).count(), 1, "one start in peer.rs");
        assert_eq!(peer_fn("media_pump_ffmpeg_dc").matches(call).count(), 1);
        for name in [
            "media_pump",
            "run_ffmpeg_dc_session",
            "run_vp9_444_dc_session",
            "media_pump_vp9_444_dc",
        ] {
            assert!(!peer_fn(name).contains(call), "{name} starts a train");
        }
        let hold = "hold_probe(";
        assert_eq!(
            src.matches(hold).count(),
            0,
            "peer.rs hands a sampler no state"
        );
        let own = include_str!("media_probe.rs").replace("\r\n", "\n");
        let code = &own[..own
            .find("\n#[cfg(test)]\nmod line_tests")
            .expect("the tests")];
        // FR-148 P3-3: and the VP9-444 pump's probe task, with no train.
        assert_eq!(
            code.matches(hold).count(),
            2,
            "start's and start_session's hand-overs"
        );
        let vp9 = squeezed(&peer_fn("media_pump_vp9_444_dc"));
        assert_eq!(
            vp9.matches("crate::media_probe::start_session(").count(),
            1,
            "{vp9}"
        );
        let body = &code[code.find("\npub async fn start(").expect("start")..];
        let body = &body[..body.find("\n}\n").expect("its end")];
        assert!(body.contains("sampler.hold_probe(Arc::clone(&state));"));
    }

    /// D35, D86: the FR-35 opener's write goes through the train's state.
    /// With no train, or one that did not meet the first frame, it writes as
    /// before; where the train met it (a `lowered` or `skipped_busy` reset,
    /// or `yield`, after its first write) it writes nothing and answers
    /// `train`, which the opener line carries as `opener_skipped`. The field
    /// is an `Option` that records nothing when `None`, so the line is the
    /// base's wherever the opener wrote. The pump calls it in the write's
    /// one place, inside `if constrained`.
    #[test]
    fn the_opener_writes_through_the_probe() {
        let t0 = Instant::now();
        let drained = Some(t0 + Duration::from_millis(40));
        let spanned = |end: Option<Instant>, reset: Option<Reset>| {
            let state = ProbeState::default();
            state.set_span(t0, end, reset);
            Some(state)
        };
        let yielded = spanned(drained, Some(Reset::Restored));
        yielded.as_ref().unwrap().record(End::Yield, None);
        let before = ProbeState::default();
        before.record(End::Yield, None);
        let rows = [
            ("no train", None, true),
            ("no first write", Some(ProbeState::default()), true),
            ("a yield before the first write", Some(before), true),
            ("restored", spanned(drained, Some(Reset::Restored)), true),
            ("gave up", spanned(drained, Some(Reset::GaveUp)), true),
            ("not tried", spanned(drained, Some(Reset::NotTried)), true),
            ("its span open, no reset yet", spanned(None, None), true),
            ("lowered", spanned(drained, Some(Reset::Lowered)), false),
            (
                "skipped busy",
                spanned(None, Some(Reset::SkippedBusy)),
                false,
            ),
            ("yield", yielded, false),
        ];
        for (name, state, writes) in rows {
            let probe = Probe {
                state: state.map(Arc::new),
                _ends_with_the_pump: None,
            };
            let mut wrote = 0;
            let skipped = probe.opener(|| wrote += 1);
            assert_eq!(wrote, u32::from(writes), "{name}");
            assert_eq!(skipped, (!writes).then_some(OPENER_SKIPPED), "{name}");
        }
        for (skipped, field) in [
            (None, None),
            (Some(OPENER_SKIPPED), Some("opener_skipped=train")),
        ] {
            let out = logged(|| {
                tracing::info!(
                    grace_bp_skips = 0,
                    opener_skipped = skipped.map(tracing::field::display),
                    "opener"
                );
            });
            roomler_log_capture::saw(&out, "grace_bp_skips=0");
            assert_eq!(out.contains("opener_skipped"), field.is_some(), "{out}");
            assert!(field.is_none_or(|field| out.contains(field)), "{out}");
        }
        let own = include_str!("media_probe.rs").replace("\r\n", "\n");
        let body = &own[own
            .find("\npub fn opener_measured(")
            .expect("the opener's write")..];
        let body = squeezed(&body[..body.find("\n}\n").expect("its end")]);
        assert!(
            body.ends_with("->Option<&'staticstr>{probe.opener(||memory.opener_measured(bps))"),
            "{body}"
        );
        let pump = squeezed(&peer_fn("media_pump_ffmpeg_dc"));
        let write = "ifconstrained{letskipped=\
                     crate::media_probe::opener_measured(&probe,&pair_memory,target);info!(";
        assert_eq!(
            pump.matches(write).count(),
            1,
            "the write, through the probe"
        );
        assert!(
            !pump.contains("pair_memory.opener_measured("),
            "a write beside it"
        );
        let field = "grace_bp_skips,opener_skipped=skipped.map(tracing::field::display),\
                     \"FR-35openergraceover";
        assert!(pump.contains(field), "the opener line's field");
    }

    /// C8, ruling 13: the session's end reaches the leader's task as a
    /// parameter, through no map and no task-local: the spawn hands it to
    /// `media_pump`, the dispatcher to each of its four FFmpeg calls, the
    /// wrapper to the leader in its `Entry`, and `start` makes the task's
    /// lifetime a child of it. On a connected pair the session's end ends
    /// the task `session_end`, and the pump's end `pump_ended`; and the task
    /// writes its line once `run` has returned (D72).
    /// It takes 4a's turn: no timed cell may run beside its peers.
    #[tokio::test]
    async fn the_session_end_reaches_the_leader() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let (viewer, device, _opened) = connected().await;
        let ended = entry(EntryKind::Open, true);
        let session_end = ended.session_end.clone();
        let mut sampler = open();
        let (probe, _) = started(ended, &device, &mut sampler, false).await;
        let state = Arc::clone(probe.state().expect("the train started"));
        session_end.cancel();
        assert_eq!(outcome(&state).await, End::SessionEnd);
        drop(probe);
        let mut sampler = open();
        let (probe, _) = started(entry(EntryKind::Open, true), &device, &mut sampler, false).await;
        let state = Arc::clone(probe.state().expect("the train started"));
        drop(probe);
        assert_eq!(outcome(&state).await, End::PumpEnded);
        let session_end = CancellationToken::new();
        session_end.cancel();
        let (life, _pump) = Lifetime::new(&session_end);
        let state = Arc::new(ProbeState::default());
        let ctx = context(CarrierClass::Direct);
        let task = train_then_line(
            PeerLink::new(&device),
            Arc::clone(&state),
            life,
            ctx,
            true,
            false,
        );
        let ((), out) = logged_async(task).await;
        assert_eq!(state.outcome(), Some(End::SessionEnd));
        let want = skip_line(
            EntryKind::Open,
            "session_end",
            CarrierClass::Direct,
            ctx.budget,
            ctx.lane,
        );
        assert_eq!(the_line(&out), want);
        close(viewer, device).await;
        let src = squeezed(&include_str!("peer.rs").replace("\r\n", "\n"));
        let spawn = &src[src
            .find("letpump=tokio::spawn(media_pump(")
            .expect("the pump's spawn")..];
        let spawn = &spawn[..spawn.find("));").expect("its end")];
        assert!(spawn.ends_with("session_end.clone()"), "{spawn}");
        let dispatcher = squeezed(&peer_fn("media_pump"));
        assert!(dispatcher.contains(
            "media_paths:crate::media_paths::MediaPaths,\
             session_end:tokio_util::sync::CancellationToken){"
        ));
        let each = "media_paths.clone(),session_end).await;";
        assert_eq!(dispatcher.matches(each).count(), 4, "the four FFmpeg calls");
        let wrapper = squeezed(&peer_fn("run_ffmpeg_dc_session"));
        assert!(wrapper.contains("session_end:tokio_util::sync::CancellationToken){"));
        let leader = "letleader=crate::media_probe::Entry{session_end,session_id,kind:entry,\
                      stats_new:media_paths.is_new(crate::media_paths::MediaPath::Stats),};\
                      returnmedia_pump_ffmpeg_dc(";
        assert_eq!(wrapper.matches(leader).count(), 1, "{wrapper}");
        assert!(wrapper.contains("media_paths,leader).await;"));
        let pump = squeezed(&peer_fn("media_pump_ffmpeg_dc"));
        assert!(pump.contains(
            "media_paths:crate::media_paths::MediaPaths,entry:crate::media_probe::Entry){"
        ));
        let own = include_str!("media_probe.rs").replace("\r\n", "\n");
        let body = &own[own.find("\npub async fn start(").expect("start")..];
        let body = squeezed(&body[..body.find("\n}\n").expect("its end")]);
        assert!(body.contains(
            "let(life,guard)=Lifetime::new(&entry.session_end);\
             tokio::spawn(train_then_line(link,Arc::clone(&state),life,ctx,train,session));"
        ));
        let local = ["task", "_local!"].concat();
        assert!(
            !own.contains(&local) && !src.contains(&local),
            "a task-local"
        );
    }

    /// D91 (4b-10): the task reads the session's control slot at the train's
    /// start and at each step until it holds a channel, never waiting, and
    /// not at the leader's start. A channel the slot gets after `start`
    /// returned and before the train's start is held from the start:
    /// `control_found` 0, and the tally reads control at each step, as the
    /// yield does, so `control_wait_max` holds a reading. One the slot gets
    /// after the train's first write, and one behind a lock held through the
    /// train's start and let go after its first write, are found by a step
    /// after that: `control_found` no earlier, and a reading. Each train is
    /// handed the first frame once it has written and the slot was filled or
    /// let go, and read once it has ended. It takes 4a's turn: no timed cell
    /// may run beside its peers.
    #[tokio::test]
    async fn the_train_reads_the_control_slot_until_it_holds_a_channel() {
        let _turn = crate::media_train::cells::TURN.lock().await;
        let (viewer, device, _opened) = connected().await;
        let channel = device
            .create_data_channel("control", None)
            .await
            .expect("a control channel");
        let by = Instant::now() + Duration::from_secs(10);
        while channel.ready_state() != RTCDataChannelState::Open {
            assert!(Instant::now() < by, "control never opened");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let session_id = ObjectId::parse_str(SESSION).unwrap();
        let at_open = || entry(EntryKind::Open, true);
        // Found by a step after `from`, and read there.
        let found_after = |state: &ProbeState, from: Instant, case: &str| {
            let facts = state.facts();
            let first = state.first_write().expect("a first write");
            let found = facts.control_found.expect(case);
            assert!(found >= from.duration_since(first), "{case}: {found:?}");
            assert!(facts.control_wait_max.is_some(), "{case}: read");
        };

        // Empty at the leader's start, filled before the train's.
        let slot = Arc::new(tokio::sync::Mutex::new(None));
        let mut sampler = open();
        let probe = start(at_open(), &device, &slot, &mut sampler, false).await;
        let state = Arc::clone(probe.state().expect("the train started"));
        *slot.try_lock().expect("a free slot") = Some(Arc::clone(&channel));
        first_write(&state).await;
        sampler.on_media_write(&device, session_id, Pump::FfmpegDc);
        outcome(&state).await;
        let facts = state.facts();
        assert!(facts.control_wait_max.is_some(), "filled before: read");
        assert_eq!(facts.control_found, Some(Duration::ZERO), "from the start");
        drop(probe);

        // Empty at the train's start, filled after its first write.
        let slot = Arc::new(tokio::sync::Mutex::new(None));
        let mut sampler = open();
        let probe = start(at_open(), &device, &slot, &mut sampler, false).await;
        let state = Arc::clone(probe.state().expect("the train started"));
        first_write(&state).await;
        let filling = Instant::now();
        *slot.try_lock().expect("a free slot") = Some(Arc::clone(&channel));
        sampler.on_media_write(&device, session_id, Pump::FfmpegDc);
        outcome(&state).await;
        found_after(&state, filling, "filled after the train's first write");
        drop(probe);

        // Filled, its lock held through the train's start and let go after
        // its first write.
        let slot = Arc::new(tokio::sync::Mutex::new(Some(Arc::clone(&channel))));
        let held = slot.try_lock().expect("a free slot");
        let mut sampler = open();
        let probe = start(at_open(), &device, &slot, &mut sampler, false).await;
        let state = Arc::clone(probe.state().expect("the train started"));
        first_write(&state).await;
        let letting_go = Instant::now();
        drop(held);
        sampler.on_media_write(&device, session_id, Pump::FfmpegDc);
        outcome(&state).await;
        found_after(&state, letting_go, "held through the train's start");
        drop(probe);
        close(viewer, device).await;
    }
}
