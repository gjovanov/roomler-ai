// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! P8b stage 2 — the keyframe-force policy machine.
//!
//! The pending-force lifecycle used to live as five loose locals in
//! each DC pump (`kf_pending_since`, `last_force_rebuild`,
//! `kf_backstop_logged`, `resync_pending`, `was_locked_last_iter`),
//! with the ordering and the two field-regression guards (the rc.234
//! metronome, the rc.217 rebuild churn) enforced only by comment.
//! [`KeyframeGate`] owns that state behind intent-named transitions;
//! the pumps stay the executors (they hold the encoder and write the
//! logs — the gate never does either). Zero behavior change: every
//! method is a 1:1 relocation of a pump touch point, and the
//! regression guards are locked by the tests at the bottom instead of
//! tribal knowledge.
//!
//! FR-148 P4b-6 step 6f — the chain rule, the FFmpeg pump's
//! ([`KeyframeGate::on_shed`], [`KeyframeGate::chain_rule`]): a frame shed at
//! the owner's full send queue breaks the delta chain, and no frame goes to
//! that queue again until a key-flagged one. The key frame is asked at the
//! shed itself, and again at a withheld frame whenever no force is pending;
//! each ask arms the pending clock, so the force-ignored fallback bounds the
//! withholding ([`CHAIN_WITHHOLD_BOUND`]). It replaced 6c's resync, which
//! handed off the next frame whatever it was and asked once that frame was
//! queued. It acts in every `video_deadline` mode and has no switch: a delta
//! whose reference never reached the viewer is wrong in every mode.
//!
//! What deliberately did NOT move:
//! - the settle keyframe (`rate_profile::SettleKeyframeGate`) — already
//!   its own machine;
//! - the VP9 pump's lock handling — it substitutes an overlay FRAME and
//!   requests the IDR through the shared `keyframe_requested` atomic (a
//!   different shape from the ffmpeg pump's direct lock-edge force);
//! - the `keyframe_requested` atomic itself — shared session infra, the
//!   gate only sees its consumed value;
//! - the VP9 scene-change detector — packet-size heuristics, vp9-only.

use std::time::{Duration, Instant};

/// Unanswered-force retry window (rc.234 — was the rc.214 "freeze-wedge
/// backstop"). If a forced keyframe (`pending_since` armed) has gone
/// unanswered for this long, re-issue the force — insurance against a force
/// swallowed across an encoder-rebuild boundary. Honouring encoders answer
/// in <100 ms so this fires ~never; the force-ignored rebuild fallback
/// ([`KEYFRAME_FORCE_REBUILD_AFTER`]) remains the real net for vp9_qsv.
///
/// HISTORY — the rc.214 form fired UNCONDITIONALLY whenever 4 s passed
/// without a key-flagged frame while frames flowed. With the 60 ms idle
/// keepalive frames ALWAYS flow, so the "wedge insurance" was in practice a
/// 4-second IDR METRONOME on every DC session — and each metronome IDR
/// QP-starves under the maxrate cap, painting the field-reported "text
/// blurs every ~3 s then re-sharpens" pulse (2026-07-25, DEVBOX viewing
/// WINHOST-A/REGAL) on every codec. Wedge safety is preserved without the
/// metronome: rc:keyframe rides the RELIABLE control DC (can't be lost in
/// transit), every force arms `pending_since`, this retry covers a
/// swallowed force, and the rebuild fallback covers force-ignoring
/// encoders. Locked by `backstop_is_never_a_metronome`.
pub const KEYFRAME_BACKSTOP: Duration = Duration::from_secs(4);

/// Force-ignored fallback (2026-07-24 field, the 14.5 s freeze): `vp9_qsv`
/// ignores runtime keyframe forcing (`pict_type=I` on the input frame — the
/// rc.98 class of bug; NVENC needed `forced-idr=1`, `hevc_qsv` honours the
/// pict_type, `vp9_qsv` evidently does neither), so a browser resync request
/// AND the [`KEYFRAME_BACKSTOP`] both fire uselessly: no key-FLAGGED packet
/// ever comes out, the browser's keyframe gate keeps dropping every delta
/// (field trace: 296 deltas dropped over 14.5 s while the browser begged at
/// 4 req/s), and recovery only happened when an AIMD bitrate move rebuilt the
/// encoder — whose FIRST frame is a guaranteed flagged IDR. This fallback
/// makes that recovery deterministic: if a forced keyframe hasn't produced a
/// key-flagged packet within this window, REBUILD the encoder. Honouring
/// encoders (nvenc, hevc_qsv) deliver the flagged key in <100 ms and never
/// trip this; only force-ignoring encoders pay the ~10-50 ms rebuild.
///
/// Mirrored in the libvpx VP9-444 pump for parity — libvpx force flags are
/// synchronous (the next encode IS the keyframe) so it should never fire
/// there; the mirror just guarantees NO pump can wedge on an unanswered
/// force, whatever encoder quirk ships next.
/// rc.219 — widened 1 s → 2.5 s. Field-proven (rc.217 logs): vp9_qsv accepts
/// `forced_idr=1` but STILL never key-flags a runtime-forced frame — every
/// resync waited the full window and paid a rebuild (at the cooldown rate, a
/// hiccup every ~10 s under sustained struggle). rc.219 instead gives
/// vp9_qsv a SHORT natural GOP (60 frames — see
/// `encode::ffmpeg::VP9_QSV_KEYFRAME_INTERVAL`), so a natural key normally
/// answers the force well inside this window and the rebuild becomes a true
/// last resort. Honouring encoders answer in <100 ms, so the wider window
/// costs them nothing.
///
/// rc.234 — widened again 2.5 s → 6.5 s: the 60-frame vp9_qsv GOP is counted
/// in ENCODED frames, and the viewer-rate skip divisor stretches it — at the
/// 12 fps shed floor a natural key is up to ~5 s away, so 2.5 s ALWAYS
/// rebuilt before the natural key could answer (field 2026-07-25, REGAL:
/// "rebuilding to emit a guarantee" cycling every ~11-13 s with
/// pending_ms≈2500 — each rebuild an IDR + rate-control cold start = a blur
/// pulse). 6.5 s lets the natural key win; honouring encoders still answer
/// in <100 ms and never reach it.
pub const KEYFRAME_FORCE_REBUILD_AFTER: Duration = Duration::from_millis(6500);

/// rc.217 churn guard for the force-ignored rebuild. Field regression
/// (2026-07-24, vp9_qsv): every viewer backlog event requested an IDR, the
/// ignored force tripped a rebuild ~1 s later, and the rebuild's own big IDR
/// re-spiked the viewer's decoder → another backlog → another rebuild —
/// "freezes every ~2 s", worse than the original bug. At most ONE forced
/// rebuild per this window; while cooling down an unanswered force is
/// abandoned (the next request re-arms). The real fix is `forced_idr=1` on
/// the qsv option set (encoder.rs) making forces work without any rebuild;
/// this bounds the blast radius wherever that still fails. Locked by
/// `rebuild_cooldown_bounds_churn`.
pub const KEYFRAME_FORCE_REBUILD_COOLDOWN: Duration = Duration::from_secs(10);

/// FR-148 P4b-6 step 6f — the longest the chain rule withholds frames: from
/// the shed that broke the chain to the force-ignored fallback's rebuild, for
/// an encoder that ignores every force. The rebuilt encoder's first frame is a
/// key-flagged IDR, and it ends the withholding.
///
/// Derived from the two constants above, never typed. The rule's ask at the
/// shed arms the pending clock there (or finds one armed earlier, which only
/// brings the fallback sooner). A force-ignored rebuild is the only rebuild
/// that sets the churn clock, and it consumes the pending force, so the last
/// one was at or before the shed. The k-th fallback after the shed fires k ×
/// [`KEYFRAME_FORCE_REBUILD_AFTER`] after it; each earlier one reads
/// `CoolingDown`, abandons the force, and the next withheld frame asks again
/// and re-arms. It rebuilds once k × [`KEYFRAME_FORCE_REBUILD_AFTER`] reaches
/// [`KEYFRAME_FORCE_REBUILD_COOLDOWN`] counted from that last rebuild, and the
/// worst case is a rebuild just before the shed: k = 2, 13 s.
///
/// What it does not count: the time to the pump's next pass at each fallback
/// (the gate is asked once a pass), the rebuilt encoder's open and first
/// encode, and time in which the pump encodes nothing (its capacity gate
/// holding production, the display off): nothing is withheld then, since
/// nothing is made. Nor does it cover a backend that never key-flags a frame,
/// not even a fresh encoder's first one. Such a backend could not work today
/// either: the viewer's leading-delta gate waits for a key flag after every
/// configure, so its picture would never start.
///
/// Nothing reads it at run time: the two constants above enforce it, and the
/// tests hold the gate to it, so outside them it is unread.
#[cfg_attr(not(test), allow(dead_code))]
pub const CHAIN_WITHHOLD_BOUND: Duration = chain_withhold_bound();

/// [`CHAIN_WITHHOLD_BOUND`]: the fallbacks it takes, k = ⌈cooldown ÷ window⌉,
/// at least one, times the window.
const fn chain_withhold_bound() -> Duration {
    let window = KEYFRAME_FORCE_REBUILD_AFTER.as_nanos();
    let fallbacks = KEYFRAME_FORCE_REBUILD_COOLDOWN.as_nanos().div_ceil(window);
    let fallbacks = if fallbacks == 0 { 1 } else { fallbacks };
    Duration::from_nanos((fallbacks * window) as u64)
}

/// FR-148 P4b-6 step 6f — the chain rule's word on one packet on its way to
/// the owner's send queue ([`KeyframeGate::chain_rule`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Chain {
    /// Hand the packet to the send task. `false`: the packet is withheld,
    /// never reaches the send task, and so takes no `frame_seq`.
    pub hand_off: bool,
    /// Ask a key frame now (the pump's `request_keyframe`, counted in the
    /// media window as `IdrCause::Resync`).
    pub ask: bool,
}

/// The force-ignored fallback's verdict for this iteration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebuildVerdict {
    /// No force outstanding, or it hasn't aged past the window.
    NotDue,
    /// Rebuild the encoder NOW (the fresh encoder's first frame is a
    /// guaranteed key-flagged IDR). The pending force is consumed.
    Rebuild {
        /// How long the force went unanswered — for the pump's warn log.
        pending_ms: u64,
    },
    /// The force aged out but a rebuild happened within the cooldown —
    /// the force is ABANDONED (the next request re-arms). rc.217.
    CoolingDown,
}

/// FR-164 D1 — the lock readings the edge detector compares: the
/// lock-state monitor's two (`lock_state::Observed::readings`: the desktop
/// question, the console's lock), or a single one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockReadings([bool; 2]);

impl From<[bool; 2]> for LockReadings {
    fn from(readings: [bool; 2]) -> Self {
        Self(readings)
    }
}

impl From<bool> for LockReadings {
    fn from(locked: bool) -> Self {
        Self([locked, false])
    }
}

/// One per pump instance. See the module docs.
pub struct KeyframeGate {
    /// When the oldest unanswered forced keyframe was requested.
    pending_since: Option<Instant>,
    /// Last force-ignored rebuild — the churn-guard clock.
    last_force_rebuild: Option<Instant>,
    /// One-shot (per pump life) marker for the backstop-retry log.
    backstop_logged: bool,
    /// FR-148 P4b-6 6f — a frame was shed at the owner's full send queue and
    /// no key frame has been released since: the chain rule withholds every
    /// delta (FFmpeg pump only).
    chain_broken: bool,
    /// The frames the chain rule withheld since the pump started.
    chain_withheld: u64,
    /// Last observed lock readings, for the edge detector.
    was_locked: LockReadings,
}

impl KeyframeGate {
    /// `initially_locked`: the lock readings at the pump's start.
    pub fn new(initially_locked: impl Into<LockReadings>) -> Self {
        Self {
            pending_since: None,
            last_force_rebuild: None,
            backstop_logged: false,
            chain_broken: false,
            chain_withheld: 0,
            was_locked: initially_locked.into(),
        }
    }

    /// Lock-state edge detector (ffmpeg pump): true on ANY transition —
    /// the browser needs a clean refresh when the lock overlay paints or
    /// clears. The edge is CONSUMED even if the pump has no encoder to
    /// force this iteration (preserved pre-extraction semantics: a
    /// transition landing mid-rebuild loses its IDR; the viewer-request
    /// path covers the visible cases). FR-164 D1 — the pump passes the
    /// monitor's two readings: a move of either is an edge.
    pub fn lock_edge(&mut self, locked_now: impl Into<LockReadings>) -> bool {
        let locked_now = locked_now.into();
        let changed = locked_now != self.was_locked;
        self.was_locked = locked_now;
        changed
    }

    /// Unanswered-force retry — due ONLY while a force is armed (rc.234:
    /// gated on a real resync need, NOT wall-clock since the last IDR).
    pub fn backstop_due(&self, now: Instant) -> bool {
        self.pending_since
            .is_some_and(|t| now.duration_since(t) >= KEYFRAME_BACKSTOP)
    }

    /// One-shot per pump life: whether the backstop-retry log should be
    /// written this time.
    pub fn take_backstop_log(&mut self) -> bool {
        if self.backstop_logged {
            false
        } else {
            self.backstop_logged = true;
            true
        }
    }

    /// Arm the pending clock on the first unanswered force. Keeps the
    /// clock's ORIGIN (an already-armed clock is never reset), so the
    /// backstop retry never delays the rebuild fallback.
    pub fn arm_if_forced(&mut self, forced_this_iter: bool, now: Instant) {
        if forced_this_iter && self.pending_since.is_none() {
            self.pending_since = Some(now);
        }
    }

    /// Force-ignored fallback. On `Rebuild` the caller drops its encoder
    /// (dims too) so the next iteration reconstructs; either due branch
    /// consumes the pending force — the next request re-arms (rc.217:
    /// prevents the rebuild→IDR-burst→backlog→request→rebuild loop).
    pub fn rebuild_fallback(&mut self, now: Instant) -> RebuildVerdict {
        let Some(t) = self.pending_since else {
            return RebuildVerdict::NotDue;
        };
        let pending = now.duration_since(t);
        if pending < KEYFRAME_FORCE_REBUILD_AFTER {
            return RebuildVerdict::NotDue;
        }
        self.pending_since = None;
        let cooled = self
            .last_force_rebuild
            .is_none_or(|r| now.duration_since(r) >= KEYFRAME_FORCE_REBUILD_COOLDOWN);
        if cooled {
            self.last_force_rebuild = Some(now);
            RebuildVerdict::Rebuild {
                pending_ms: pending.as_millis() as u64,
            }
        } else {
            RebuildVerdict::CoolingDown
        }
    }

    /// A key-FLAGGED packet actually entered the send queue — every
    /// pending force is answered (backstop and rebuild stand down).
    pub fn on_key_frame_queued(&mut self) {
        self.pending_since = None;
    }

    /// FR-148 P4b-6 6f — a frame found the owner's send queue full and was
    /// shed (the FFmpeg pump's `Full` arm). The frames after it predict from
    /// it, so the chain is broken until a key frame, and the key frame is
    /// asked now, at the shed: always `true`, the pump's ask. The ask arms the
    /// pending clock and keeps an origin already armed, as
    /// [`Self::arm_if_forced`] does, so a run of sheds never pushes the
    /// force-ignored fallback out.
    pub fn on_shed(&mut self, now: Instant) -> bool {
        self.chain_broken = true;
        self.arm_if_forced(true, now);
        true
    }

    /// FR-148 P4b-6 6f — the chain rule, for one packet on its way to the
    /// owner's send queue: after the followers' fan-out, before the hand-off.
    /// With the chain whole the packet goes. With it broken, a key-flagged
    /// packet (`is_keyframe`, the flag bit 0 of its record carries) is
    /// released and goes, and the chain is whole again; if the queue sheds
    /// it, [`Self::on_shed`] breaks it again. A delta is withheld, counted in
    /// [`Self::chain_withheld`], and asks a key frame whenever no force is
    /// pending (the fallback's `CoolingDown` abandoned it), arming the clock
    /// again. The rule never asks with a packet it hands off.
    pub fn chain_rule(&mut self, is_keyframe: bool, now: Instant) -> Chain {
        if !self.chain_broken || is_keyframe {
            self.chain_broken = false;
            return Chain {
                hand_off: true,
                ask: false,
            };
        }
        self.chain_withheld += 1;
        let ask = self.pending_since.is_none();
        self.arm_if_forced(ask, now);
        Chain {
            hand_off: false,
            ask,
        }
    }

    /// The frames the chain rule withheld since the pump started: the
    /// heartbeat's `chain_withheld`, counted as `frames_dropped_backpressure`
    /// is.
    pub fn chain_withheld(&self) -> u64 {
        self.chain_withheld
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate() -> KeyframeGate {
        KeyframeGate::new(false)
    }

    /// rc.234 regression lock: with no force outstanding the backstop
    /// NEVER fires, no matter how long since the last IDR — the old
    /// unconditional form was a 4 s IDR metronome that QP-starved text
    /// on every codec.
    #[test]
    fn backstop_is_never_a_metronome() {
        let t0 = Instant::now();
        let g = gate();
        assert!(!g.backstop_due(t0 + Duration::from_secs(100)));
    }

    #[test]
    fn backstop_fires_only_while_armed_and_logs_once() {
        let t0 = Instant::now();
        let mut g = gate();
        g.arm_if_forced(true, t0);
        assert!(!g.backstop_due(t0 + Duration::from_secs(3)));
        assert!(g.backstop_due(t0 + Duration::from_secs(4)));
        assert!(g.take_backstop_log(), "first retry logs");
        assert!(!g.take_backstop_log(), "later retries stay quiet");
        // Answered — the retry stands down.
        g.on_key_frame_queued();
        assert!(!g.backstop_due(t0 + Duration::from_secs(60)));
    }

    /// The pending clock keeps its ORIGIN: re-forcing while armed never
    /// pushes the rebuild fallback out.
    #[test]
    fn arm_keeps_the_pending_origin() {
        let t0 = Instant::now();
        let mut g = gate();
        g.arm_if_forced(true, t0);
        g.arm_if_forced(true, t0 + Duration::from_secs(3));
        let verdict = g.rebuild_fallback(t0 + KEYFRAME_FORCE_REBUILD_AFTER);
        assert!(
            matches!(verdict, RebuildVerdict::Rebuild { pending_ms } if pending_ms >= 6500),
            "rebuild must be measured from the FIRST force, got {verdict:?}"
        );
    }

    /// rc.217 regression lock: at most one forced rebuild per cooldown
    /// window; while cooling, an aged force is abandoned (the next
    /// request re-arms) instead of queueing another rebuild.
    #[test]
    fn rebuild_cooldown_bounds_churn() {
        let t0 = Instant::now();
        let mut g = gate();
        g.arm_if_forced(true, t0);
        let first = g.rebuild_fallback(t0 + KEYFRAME_FORCE_REBUILD_AFTER);
        assert!(matches!(first, RebuildVerdict::Rebuild { .. }));

        // A new force immediately after — ages out during the cooldown.
        let t1 = t0 + KEYFRAME_FORCE_REBUILD_AFTER + Duration::from_millis(100);
        g.arm_if_forced(true, t1);
        let during = g.rebuild_fallback(t1 + KEYFRAME_FORCE_REBUILD_AFTER);
        assert_eq!(during, RebuildVerdict::CoolingDown);
        // The abandoned force is GONE — nothing fires later on its own.
        assert_eq!(
            g.rebuild_fallback(t1 + Duration::from_secs(60)),
            RebuildVerdict::NotDue
        );

        // Past the cooldown a fresh force rebuilds again.
        let t2 = t1 + Duration::from_secs(30);
        g.arm_if_forced(true, t2);
        assert!(matches!(
            g.rebuild_fallback(t2 + KEYFRAME_FORCE_REBUILD_AFTER),
            RebuildVerdict::Rebuild { .. }
        ));
    }

    #[test]
    fn key_frame_queued_stands_everything_down() {
        let t0 = Instant::now();
        let mut g = gate();
        g.arm_if_forced(true, t0);
        g.on_key_frame_queued();
        assert_eq!(
            g.rebuild_fallback(t0 + Duration::from_secs(60)),
            RebuildVerdict::NotDue
        );
    }

    #[test]
    fn lock_edge_fires_on_both_transitions_only_on_change() {
        let mut g = KeyframeGate::new(false);
        assert!(!g.lock_edge(false));
        assert!(g.lock_edge(true), "lock transition");
        assert!(!g.lock_edge(true), "steady state is quiet");
        assert!(g.lock_edge(false), "unlock transition");
        assert!(!g.lock_edge(false));
    }

    /// FR-164 D1 — an edge of either reading fires: the desktop question
    /// alone (a secure desktop over an unlocked console), and the console's
    /// lock alone.
    #[test]
    fn lock_edge_fires_on_either_reading() {
        let mut g = KeyframeGate::new([false; 2]);
        assert!(g.lock_edge([true, false]), "the desktop question alone");
        assert!(!g.lock_edge([true, false]));
        assert!(g.lock_edge([false, false]));
        assert!(g.lock_edge([false, true]), "the console's lock alone");
        assert!(!g.lock_edge([false, true]));
        assert!(g.lock_edge([true, false]), "both moved");
    }

    // FR-148 P4b-6 step 6f — the chain rule.

    /// One packet as the FFmpeg pump's hand-off loop meets it: its own key
    /// flag (`EncodedPacket::is_keyframe`, which bit 0 of the record's flags
    /// byte carries), and whether the owner's send queue has room for it.
    #[derive(Clone, Copy, Debug)]
    struct Pkt {
        key: bool,
        fits: bool,
    }

    const DELTA: Pkt = Pkt {
        key: false,
        fits: true,
    };
    const KEY: Pkt = Pkt {
        key: true,
        fits: true,
    };
    const DELTA_SHED: Pkt = Pkt {
        key: false,
        fits: false,
    };
    const KEY_SHED: Pkt = Pkt {
        key: true,
        fits: false,
    };

    /// What the hand-off loop did with a packet.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum Did {
        /// Into the owner's send queue.
        Handed,
        /// Found the queue full: the pump's `Full` arm.
        Shed,
        /// Withheld by the chain rule: never handed to the send task.
        Withheld,
    }
    use self::Did::{Handed, Shed, Withheld};

    /// `media_pump_ffmpeg_dc`'s hand-off loop (`peer.rs`) over one batch, wired
    /// to the gate as the pump wires it: the chain rule first (after the
    /// followers' fan-out, which touches no gate), then the queue's answer,
    /// `on_key_frame_queued` for a key frame the queue took, and `on_shed` in
    /// the `Full` arm. Returns what it did with each packet, and the index of
    /// the packet each ask came with.
    fn hand_off(g: &mut KeyframeGate, now: Instant, pkts: &[Pkt]) -> (Vec<Did>, Vec<usize>) {
        let (mut did, mut asks) = (Vec::new(), Vec::new());
        for (i, p) in pkts.iter().enumerate() {
            let chain = g.chain_rule(p.key, now);
            if chain.ask {
                asks.push(i);
            }
            if !chain.hand_off {
                did.push(Withheld);
                continue;
            }
            if p.fits {
                if p.key {
                    g.on_key_frame_queued();
                }
                did.push(Handed);
            } else {
                if g.on_shed(now) {
                    asks.push(i);
                }
                did.push(Shed);
            }
        }
        (did, asks)
    }

    /// A pass of `media_pump_ffmpeg_dc` with an encoder that ignores every
    /// force (vp9_qsv's class, the 2026-07-24 field): the loop-top forces as
    /// the pump runs them (the backstop's retry, `arm_if_forced`, the
    /// fallback), then one encode and its packet through [`hand_off`]. Every
    /// ask is ignored, the rule's included: only a rebuilt encoder's first
    /// frame is a key-flagged IDR.
    struct ForceIgnoringPump {
        gate: KeyframeGate,
        /// The fallback dropped the encoder: this pass reopens it, and its
        /// first frame is the IDR.
        reopen: bool,
    }

    impl ForceIgnoringPump {
        /// One pass at `now`: the fallback's verdict, and what the loop did
        /// with the pass's packet. `None` when the fallback rebuilt: the pump
        /// drops its encoder, and the pass encodes nothing.
        fn pass(&mut self, now: Instant, fits: bool) -> (RebuildVerdict, Option<Did>) {
            let key = std::mem::take(&mut self.reopen);
            let forced = self.gate.backstop_due(now);
            self.gate.arm_if_forced(forced, now);
            let verdict = self.gate.rebuild_fallback(now);
            if matches!(verdict, RebuildVerdict::Rebuild { .. }) {
                self.reopen = true;
                return (verdict, None);
            }
            let (did, _) = hand_off(&mut self.gate, now, &[Pkt { key, fits }]);
            (verdict, Some(did[0]))
        }
    }

    /// The plan's C4. After a shed the next delta predicts from a frame the
    /// viewer never gets, so it is withheld, and the key frame is asked with
    /// the shed packet itself. 6c handed that delta off and asked only once it
    /// was queued ("make the NEXT one a keyframe"), one frame late.
    #[test]
    fn after_a_shed_the_next_delta_is_withheld_and_a_key_frame_is_asked_at_the_shed() {
        let t0 = Instant::now();
        let mut g = gate();
        let (did, asks) = hand_off(&mut g, t0, &[DELTA, DELTA_SHED, DELTA]);
        assert_eq!(did, [Handed, Shed, Withheld]);
        assert_eq!(
            asks,
            [1],
            "asked with the shed packet, not with the next one"
        );
        assert!(
            g.backstop_due(t0 + KEYFRAME_BACKSTOP),
            "the ask armed the pending clock at the shed"
        );
    }

    /// A hardware encoder still holds the deltas it encoded before the ask
    /// (QSV's async depth, NVENC's surfaces in flight). Each is withheld,
    /// with no second ask while the first is pending, and the key frame the
    /// ask brings releases the chain and answers the force.
    #[test]
    fn deltas_a_hardware_pipeline_still_holds_after_the_ask_are_withheld_until_the_key_frame() {
        let t0 = Instant::now();
        let mut g = gate();
        let (did, _) = hand_off(&mut g, t0, &[DELTA, DELTA_SHED]);
        assert_eq!(did, [Handed, Shed]);
        let mut t = t0;
        for _ in 0..3 {
            t += Duration::from_millis(16);
            assert_eq!(
                hand_off(&mut g, t, &[DELTA, DELTA]),
                (vec![Withheld, Withheld], vec![]),
                "the pipeline's deltas"
            );
        }
        t += Duration::from_millis(16);
        assert_eq!(
            hand_off(&mut g, t, &[KEY, DELTA, DELTA]),
            (vec![Handed, Handed, Handed], vec![]),
            "the key frame, then the deltas that predict from it"
        );
        assert_eq!(g.chain_withheld(), 6);
        assert!(!g.backstop_due(t + Duration::from_secs(60)));
        assert_eq!(
            g.rebuild_fallback(t + Duration::from_secs(60)),
            RebuildVerdict::NotDue
        );
    }

    /// R-18 — the rule releases the chain on the packet's own key flag, the
    /// one `frame_video_bytes` writes as bit 0 of the record's flags byte and
    /// the viewer reads back, and never on the payload. One row per codec the
    /// FFmpeg pump carries; CI has no GPU, so each row hands the rule packets
    /// flagged as that codec's backends flag them.
    ///
    /// No codec sets the flag differently. Every FFmpeg backend's packets
    /// leave the encoder through `FfmpegEncoder::drain_packets`
    /// (`encode/ffmpeg/encoder.rs`), which takes `is_keyframe` from the
    /// packet's own `AV_PKT_FLAG_KEY` (`packet.is_key()`) for H.264, HEVC, AV1
    /// and VP9 alike, on every backend. So the rows pin that no codec has a
    /// path of its own: an intra frame its backends do not key-flag (an H.264
    /// I slice outside an IDR, an HEVC CRA, an AV1 or VP9 intra-only frame)
    /// stays withheld, and the flagged key frame releases the chain. The bytes
    /// are each frame's first header bytes; the rule reads none of them.
    #[test]
    fn a_key_frame_releases_the_chain_on_the_packet_s_own_key_flag() {
        type Row = (&'static str, &'static [u8], &'static [u8]);
        let rows: [Row; 4] = [
            // SPS (7), then an IDR slice (5); an I slice of a non-IDR picture (1).
            (
                "H.264",
                &[0, 0, 0, 1, 0x67, 0x64, 0, 0, 0, 1, 0x65, 0x88],
                &[0, 0, 0, 1, 0x61, 0x88],
            ),
            // VPS (32), then IDR_W_RADL (19); a CRA (21).
            (
                "HEVC",
                &[0, 0, 0, 1, 0x40, 0x01, 0, 0, 0, 1, 0x26, 0x01],
                &[0, 0, 0, 1, 0x2a, 0x01],
            ),
            // A temporal delimiter, a sequence header, a KEY_FRAME; an INTRA_ONLY_FRAME.
            (
                "AV1",
                &[0x12, 0x00, 0x0a, 0x01, 0x00, 0x32, 0x01, 0x10],
                &[0x12, 0x00, 0x32, 0x01, 0x50],
            ),
            // A key frame's marker and sync code; a hidden intra-only frame's.
            (
                "VP9",
                &[0x82, 0x49, 0x83, 0x42],
                &[0x84, 0x89, 0x30, 0x68, 0x40],
            ),
        ];
        for (codec, key_frame, intra_frame) in rows {
            let packet = |payload: &[u8], is_keyframe: bool| {
                let wire = crate::peer::frame_video_bytes(payload, is_keyframe, 0);
                assert_eq!(
                    crate::peer::video_bytes_is_keyframe(&wire),
                    is_keyframe,
                    "{codec}: the flag the rule reads is the one bit 0 carries"
                );
                Pkt {
                    key: is_keyframe,
                    fits: true,
                }
            };
            let mut g = gate();
            let (did, _) = hand_off(
                &mut g,
                Instant::now(),
                &[
                    DELTA_SHED,
                    packet(intra_frame, false),
                    packet(key_frame, true),
                    DELTA,
                ],
            );
            assert_eq!(did, [Shed, Withheld, Handed, Handed], "{codec}");
            assert_eq!(g.chain_withheld(), 1, "{codec}");
        }
    }

    /// A released key frame that itself finds the queue full is a new shed:
    /// the chain stays broken, the rule asks again, and the pending clock
    /// keeps the origin the first shed gave it, so a run of sheds never pushes
    /// the fallback out.
    #[test]
    fn a_shed_key_frame_keeps_the_chain_broken_and_the_fallback_s_clock_keeps_its_origin() {
        let t0 = Instant::now();
        let mut g = gate();
        let (did, _) = hand_off(&mut g, t0, &[DELTA_SHED]);
        assert_eq!(did, [Shed]);
        let t1 = t0 + Duration::from_secs(1);
        assert_eq!(
            hand_off(&mut g, t1, &[KEY_SHED, DELTA]),
            (vec![Shed, Withheld], vec![0]),
            "the key frame's shed asks again; the delta behind it is withheld and asks nothing"
        );
        let window = KEYFRAME_FORCE_REBUILD_AFTER;
        assert_eq!(
            g.rebuild_fallback(t0 + window - Duration::from_millis(1)),
            RebuildVerdict::NotDue
        );
        assert_eq!(
            g.rebuild_fallback(t0 + window),
            RebuildVerdict::Rebuild {
                pending_ms: window.as_millis() as u64
            },
            "measured from the first shed, not from the key frame's"
        );
        let (did, _) = hand_off(&mut g, t0 + window, &[KEY, DELTA]);
        assert_eq!(
            did,
            [Handed, Handed],
            "the rebuilt encoder's IDR releases it"
        );
    }

    /// The bound, run. An encoder that ignores every force, with a
    /// force-ignored rebuild just before the shed: the first fallback reads
    /// `CoolingDown` and abandons the force, the next withheld frame asks
    /// again and re-arms, and the next fallback rebuilds, at exactly
    /// [`CHAIN_WITHHOLD_BOUND`] after the shed. 6c's resync asked through
    /// `request_keyframe` alone and armed nothing, so such an encoder would
    /// have held a withholding open with nothing to end it: the rule's ask
    /// arms the clock.
    #[test]
    fn the_force_ignored_fallback_ends_the_withholding_within_chain_withhold_bound() {
        const PASS: Duration = Duration::from_millis(1);
        let t_r = Instant::now() + KEYFRAME_FORCE_REBUILD_AFTER;
        let mut pump = ForceIgnoringPump {
            gate: gate(),
            reopen: false,
        };
        pump.gate
            .arm_if_forced(true, t_r - KEYFRAME_FORCE_REBUILD_AFTER);
        assert!(matches!(
            pump.pass(t_r, true),
            (RebuildVerdict::Rebuild { .. }, None)
        ));
        assert_eq!(
            pump.pass(t_r + PASS, true),
            (RebuildVerdict::NotDue, Some(Handed)),
            "the rebuilt encoder's IDR"
        );
        let shed_at = t_r + 2 * PASS;
        assert_eq!(
            pump.pass(shed_at, false),
            (RebuildVerdict::NotDue, Some(Shed))
        );
        let (mut verdicts, mut withheld) = (Vec::new(), 0u64);
        let mut now = shed_at;
        let released_at = loop {
            now += PASS;
            assert!(
                now <= shed_at + 2 * CHAIN_WITHHOLD_BOUND,
                "nothing ended the withholding"
            );
            let (verdict, did) = pump.pass(now, true);
            if verdict != RebuildVerdict::NotDue {
                verdicts.push((verdict, now - shed_at));
            }
            match did {
                Some(Handed) => break now,
                Some(Withheld) => withheld += 1,
                Some(Shed) => unreachable!("the queue has room"),
                None => {}
            }
        };
        let window = KEYFRAME_FORCE_REBUILD_AFTER;
        assert_eq!(
            verdicts,
            [
                (RebuildVerdict::CoolingDown, window),
                (
                    RebuildVerdict::Rebuild {
                        pending_ms: window.as_millis() as u64
                    },
                    CHAIN_WITHHOLD_BOUND
                ),
            ],
            "CoolingDown, a fresh ask, then the rebuild"
        );
        assert_eq!(
            released_at - shed_at,
            CHAIN_WITHHOLD_BOUND + PASS,
            "the rebuilt encoder's IDR, at the pass after the rebuild, releases the chain"
        );
        assert_eq!(pump.gate.chain_withheld(), withheld);
        assert_eq!(
            withheld,
            (CHAIN_WITHHOLD_BOUND.as_millis() / PASS.as_millis()) as u64 - 1,
            "every pass's frame from the shed to the rebuild"
        );
    }

    /// While the chain is broken and no force is pending, the next withheld
    /// frame asks again and re-arms the clock. That is the fallback's
    /// `CoolingDown` (rc.217 abandons the force): without the ask nothing
    /// would retry or rebuild, and the withholding would wait on the
    /// encoder's own GOP.
    #[test]
    fn with_no_force_pending_a_withheld_frame_asks_again() {
        let just_before = Instant::now() + KEYFRAME_FORCE_REBUILD_AFTER;
        let t0 = just_before + Duration::from_millis(1);
        let mut g = gate();
        g.arm_if_forced(true, just_before - KEYFRAME_FORCE_REBUILD_AFTER);
        assert!(matches!(
            g.rebuild_fallback(just_before),
            RebuildVerdict::Rebuild { .. }
        ));
        let (did, _) = hand_off(&mut g, t0, &[DELTA_SHED, DELTA]);
        assert_eq!(did, [Shed, Withheld]);
        let t1 = t0 + KEYFRAME_FORCE_REBUILD_AFTER;
        assert_eq!(g.rebuild_fallback(t1), RebuildVerdict::CoolingDown);
        assert!(
            !g.backstop_due(t1 + Duration::from_secs(60)),
            "the force is abandoned"
        );
        assert_eq!(
            hand_off(&mut g, t1, &[DELTA, DELTA]),
            (vec![Withheld, Withheld], vec![0]),
            "the first withheld frame asks again; the next, with that ask pending, does not"
        );
        assert!(
            g.backstop_due(t1 + KEYFRAME_BACKSTOP),
            "the ask re-armed the clock"
        );
    }

    /// `chain_withheld` counts each packet the rule withheld, and nothing
    /// else: not a packet handed off, not a shed (`frames_dropped_backpressure`
    /// counts those), not the key frame that released the chain.
    #[test]
    fn chain_withheld_counts_every_withheld_frame_and_nothing_else() {
        let mut g = gate();
        let (did, _) = hand_off(
            &mut g,
            Instant::now(),
            &[
                DELTA, KEY, DELTA_SHED, DELTA, DELTA, DELTA, KEY, DELTA, KEY_SHED, DELTA, DELTA,
                KEY, DELTA,
            ],
        );
        assert_eq!(g.chain_withheld(), 5);
        assert_eq!(
            did,
            [
                Handed, Handed, Shed, Withheld, Withheld, Withheld, Handed, Handed, Shed, Withheld,
                Withheld, Handed, Handed
            ]
        );
    }

    /// The guard: with no shed the rule changes nothing. Every packet is
    /// handed off, nothing is asked or withheld, and no clock is armed
    /// (rc.234: no force, no retry).
    #[test]
    fn with_no_shed_every_frame_passes_and_nothing_is_asked() {
        let t0 = Instant::now();
        let mut g = gate();
        let (did, asks) = hand_off(&mut g, t0, &[KEY, DELTA, DELTA, KEY, DELTA, DELTA, DELTA]);
        assert_eq!(did, [Handed; 7]);
        assert!(asks.is_empty(), "{asks:?}");
        assert_eq!(g.chain_withheld(), 0);
        assert!(!g.backstop_due(t0 + Duration::from_secs(100)));
        assert_eq!(
            g.rebuild_fallback(t0 + Duration::from_secs(100)),
            RebuildVerdict::NotDue
        );
    }
}
