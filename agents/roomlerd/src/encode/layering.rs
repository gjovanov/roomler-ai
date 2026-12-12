// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-148 P4b-6 step 6d — the temporal-layer switch, and what a frame no later
//! frame predicts from changes after the encoder.
//!
//! [`Layering`] belongs to the pump's lanes ([`crate::media_deadline::Pump`]),
//! and the VP9 pump hands it to every libvpx encoder it builds. While it is on,
//! libvpx alternates TL0 and TL1 frames from a key frame and marks each TL1
//! packet [`EncodedPacket::discardable`]. FR-148 P4b-6 step 6e: the lane's
//! layering verdict turns it on, under `on` alone, and reads here what the
//! encoder that holds it can do ([`Holder`]) and what it made ([`Made`]). A
//! fact that blocks layering turns it off where the fact is stored, before the
//! next encode, and stays here for the verdict to read at its window's close
//! ([`Block`]).
//!
//! Two rules follow a discardable packet, kept here so the default build tests
//! them: its `video-bytes` record carries bit 1 ([`record_bytes`]), and a shed
//! of discardable packets only asks no key frame ([`shed_asks_key_frame`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};

use super::EncodedPacket;

/// The temporal-layer switch: off when made, and shared by its clones.
#[derive(Clone, Debug, Default)]
pub struct Layering(Arc<Shared>);

/// The switch, and (FR-148 P4b-6 step 6e) what the encoder that holds it said:
/// [`Holder`]'s code, and [`Made`]'s counts.
#[derive(Debug, Default)]
struct Shared {
    /// Bit 0 is the switch ([`ON`]). FR-148 P4b-6 step 6e — each bit above it
    /// a blocking fact stored since the lane's verdict last took them
    /// ([`Block::bit`]), in the same word, so turning on can test them.
    state: AtomicU8,
    holder: AtomicU8,
    frames: AtomicU64,
    bytes: AtomicU64,
    qp_sum: AtomicU64,
    qp_frames: AtomicU64,
}

/// FR-148 P4b-6 step 6e — who holds the switch, as the encoder that took it
/// last said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Holder {
    /// No encoder that can layer took it: the FFmpeg pump's switch, which
    /// never layers, or the VP9 pump's before its first encoder.
    Unheld,
    /// A libvpx encoder, whose rate control is CBR, or not (VBR, or CQ, which
    /// one pass runs on VBR's path).
    Libvpx { cbr: bool },
    /// A libvpx encoder that could not take error resilience when the switch
    /// asked for it, and dropped the switch: it never layers.
    Refused,
}

impl Holder {
    fn code(self) -> u8 {
        match self {
            Holder::Unheld => 0,
            Holder::Libvpx { cbr: true } => 1,
            Holder::Libvpx { cbr: false } => 2,
            Holder::Refused => 3,
        }
    }

    fn of_code(code: u8) -> Self {
        match code {
            1 => Holder::Libvpx { cbr: true },
            2 => Holder::Libvpx { cbr: false },
            3 => Holder::Refused,
            _ => Holder::Unheld,
        }
    }
}

/// The switch's bit in [`Shared`]'s state.
const ON: u8 = 1;

/// FR-148 P4b-6 step 6e — a fact that blocks layering, as the place that
/// stores it tells the switch ([`Layering::block`]). The switch is off from
/// then, so the encoder's next frame finds it off, and the lane's verdict
/// reads the fact at its window's next close, whether it still holds or not.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Block {
    /// The pump's pipeline took a follower
    /// ([`crate::media_deadline::Pump::followed`]).
    Follower,
    /// The viewer's newest report stopped declaring `lanes` of 2 or more
    /// ([`crate::media_deadline::ViewerRelayReport::note`]).
    Undeclared,
    /// An encoder whose rate control is not CBR took the switch
    /// ([`Layering::held_by_libvpx`]).
    Vbr,
    /// The encoder holding the switch could not take error resilience
    /// ([`Layering::refused`]).
    Cell,
}

impl Block {
    /// Its bit in [`Shared`]'s state, above the switch's.
    fn bit(self) -> u8 {
        match self {
            Block::Follower => 1 << 1,
            Block::Undeclared => 1 << 2,
            Block::Vbr => 1 << 3,
            Block::Cell => 1 << 4,
        }
    }
}

/// FR-148 P4b-6 step 6e — the blocking facts stored since the lane's verdict
/// last took them ([`Layering::take_blocks`]).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Blocks(u8);

impl Blocks {
    /// Whether `block` was stored.
    pub fn has(self, block: Block) -> bool {
        self.0 & block.bit() != 0
    }
}

/// FR-148 P4b-6 step 6e — what the encoders that held the switch made, from
/// the switch's making: packets, their bytes, and the QP of those that carried
/// one, summed (libvpx's qindex scale, as the heartbeat's `avg_qp`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Made {
    pub frames: u64,
    pub bytes: u64,
    pub qp_sum: u64,
    pub qp_frames: u64,
}

impl Made {
    /// What was made after `was`.
    pub fn since(self, was: Made) -> Made {
        Made {
            frames: self.frames.saturating_sub(was.frames),
            bytes: self.bytes.saturating_sub(was.bytes),
            qp_sum: self.qp_sum.saturating_sub(was.qp_sum),
            qp_frames: self.qp_frames.saturating_sub(was.qp_frames),
        }
    }

    /// The mean QP of the packets that carried one; `None` with none.
    pub fn qp(self) -> Option<u64> {
        (self.qp_frames > 0).then(|| self.qp_sum / self.qp_frames)
    }

    /// The mean bytes a packet; `None` with no packet.
    pub fn bytes_per_frame(self) -> Option<u64> {
        (self.frames > 0).then(|| self.bytes / self.frames)
    }
}

impl Layering {
    /// A switch, off.
    pub fn new() -> Self {
        Self::default()
    }

    /// Turn layering on or off. An encoder reads the switch at its next frame
    /// and lands the change on a key frame. FR-148 P4b-6 step 6e — on only
    /// while no blocking fact is untaken ([`Self::block`]), tested in the
    /// same step: a window that closes as a fact is stored cannot turn
    /// layering on past it.
    pub fn set(&self, on: bool) {
        match on {
            true => {
                let on = |s: u8| (s & !ON == 0).then_some(s | ON);
                let _ = self
                    .0
                    .state
                    .fetch_update(Ordering::Relaxed, Ordering::Relaxed, on);
            }
            false => {
                self.0.state.fetch_and(!ON, Ordering::Relaxed);
            }
        }
    }

    /// FR-148 P4b-6 step 6e — a fact that blocks layering, stored now: the
    /// switch off at once, so the encoder's next frame finds it off and lands
    /// the change on a key frame, and the fact kept until the lane's verdict
    /// takes it at a window's close ([`Self::take_blocks`]). Turning off is
    /// always safe, so it waits for no window.
    pub fn block(&self, block: Block) {
        let off = |s: u8| Some((s & !ON) | block.bit());
        let _ = self
            .0
            .state
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, off);
    }

    /// FR-148 P4b-6 step 6e — the blocking facts stored since the last take,
    /// taken: the lane's verdict reads them at each window's close.
    pub fn take_blocks(&self) -> Blocks {
        Blocks(self.0.state.fetch_and(ON, Ordering::Relaxed) & !ON)
    }

    /// Whether layering is asked for.
    pub fn is_on(&self) -> bool {
        self.0.state.load(Ordering::Relaxed) & ON != 0
    }

    /// FR-148 P4b-6 step 6e — a libvpx encoder took the switch, its rate
    /// control CBR or not: the value its build read once. One that is not CBR
    /// blocks layering there, before its first frame ([`Block::Vbr`]).
    pub(crate) fn held_by_libvpx(&self, cbr: bool) {
        let holder = Holder::Libvpx { cbr };
        self.0.holder.store(holder.code(), Ordering::Relaxed);
        if !cbr {
            self.block(Block::Vbr);
        }
    }

    /// FR-148 P4b-6 step 6e — the encoder holding the switch could not take
    /// error resilience, and dropped the switch. That blocks layering there
    /// ([`Block::Cell`]), so an encoder rebuilt before the window's close
    /// finds the switch off.
    pub(crate) fn refused(&self) {
        let holder = Holder::Refused;
        self.0.holder.store(holder.code(), Ordering::Relaxed);
        self.block(Block::Cell);
    }

    /// FR-148 P4b-6 step 6e — who holds the switch.
    pub fn holder(&self) -> Holder {
        Holder::of_code(self.0.holder.load(Ordering::Relaxed))
    }

    /// FR-148 P4b-6 step 6e — one packet made, `bytes` long, with its QP when
    /// the encoder read one.
    pub(crate) fn made(&self, bytes: u64, qp: Option<i32>) {
        self.0.frames.fetch_add(1, Ordering::Relaxed);
        self.0.bytes.fetch_add(bytes, Ordering::Relaxed);
        if let Some(qp) = qp {
            let qp = u64::try_from(qp).unwrap_or(0);
            self.0.qp_sum.fetch_add(qp, Ordering::Relaxed);
            self.0.qp_frames.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// FR-148 P4b-6 step 6e — what was made so far. The counts are read one at
    /// a time while the encoder may add to them, so a packet can be in one
    /// and not yet in the next.
    pub fn made_so_far(&self) -> Made {
        Made {
            frames: self.0.frames.load(Ordering::Relaxed),
            bytes: self.0.bytes.load(Ordering::Relaxed),
            qp_sum: self.0.qp_sum.load(Ordering::Relaxed),
            qp_frames: self.0.qp_frames.load(Ordering::Relaxed),
        }
    }
}

/// The `video-bytes` record of `p` ([`crate::peer::frame_video_bytes`]), with
/// bit 1 (`0x02`) set when no later frame predicts from it. A key frame is
/// never discardable, so no record carries `0x03`.
pub(crate) fn record_bytes(p: &EncodedPacket, timestamp_us: u64) -> Vec<u8> {
    let mut wire = crate::peer::frame_video_bytes(&p.data, p.is_keyframe, timestamp_us);
    if p.discardable && !p.is_keyframe {
        wire[4] |= 0x02;
    }
    wire
}

/// Whether a shed breaks the frames after it: true when a frame shed is one a
/// later frame predicts from. A shed of discardable frames only asks no key
/// frame, and nor does an empty one.
pub(crate) fn shed_asks_key_frame<'a>(shed: impl IntoIterator<Item = &'a EncodedPacket>) -> bool {
    shed.into_iter().any(|p| p.is_keyframe || !p.discardable)
}

/// The VP9 pump's shed arms: ask a key frame, and count the ask, only when
/// [`shed_asks_key_frame`]. A shed that asks nothing leaves `asked` as it was,
/// so another arm's ask stands.
#[cfg(feature = "vp9-444")]
pub(crate) fn on_shed<'a>(
    asked: &std::sync::atomic::AtomicBool,
    session_id: bson::oid::ObjectId,
    shed: impl IntoIterator<Item = &'a EncodedPacket>,
) {
    if shed_asks_key_frame(shed) {
        asked.store(true, Ordering::Relaxed);
        crate::session_telemetry::counters(session_id).note_keyframe();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::{frame_video_bytes, video_bytes_is_discardable, video_bytes_is_keyframe};

    fn packet(is_keyframe: bool, discardable: bool) -> EncodedPacket {
        EncodedPacket {
            data: b"frame".to_vec(),
            is_keyframe,
            duration_us: 33_333,
            qp: None,
            discardable,
        }
    }

    /// The switch is off when made, and a clone turns the same switch.
    #[test]
    fn the_switch_is_off_when_made_and_shared_by_its_clones() {
        let switch = Layering::new();
        let held = switch.clone();
        assert!(!switch.is_on() && !Layering::default().is_on());
        held.set(true);
        assert!(switch.is_on());
        switch.set(false);
        assert!(!held.is_on());
    }

    /// Cell 2, the record's half: a discardable delta's record reads `0x02`, a
    /// delta's `0x00` and a key frame's `0x01`, also marked discardable, read
    /// back through `video_bytes_is_keyframe` and `video_bytes_is_discardable`.
    /// Every other byte is `frame_video_bytes`'s.
    #[test]
    fn the_record_carries_bit_1_on_a_discardable_delta_only() {
        for (key, discardable, flags) in [
            (false, true, 0x02),
            (false, false, 0x00),
            (true, false, 0x01),
            (true, true, 0x01),
        ] {
            let wire = record_bytes(&packet(key, discardable), 0x0102_0304_0506_0708);
            let mut plain = frame_video_bytes(b"frame", key, 0x0102_0304_0506_0708);
            plain[4] = flags;
            assert_eq!(wire, plain, "key {key}, discardable {discardable}");
            assert_eq!(video_bytes_is_keyframe(&wire), key);
            assert_eq!(video_bytes_is_discardable(&wire), discardable && !key);
        }
    }

    /// Cell 5: a shed of discardable packets asks no key frame, a shed with any
    /// packet a later frame predicts from asks one, and an empty shed none. A
    /// key frame is referenced, also when marked discardable.
    #[test]
    fn a_shed_asks_a_key_frame_only_when_a_frame_it_sheds_is_referenced() {
        let (tl1, tl0, key) = (
            packet(false, true),
            packet(false, false),
            packet(true, false),
        );
        let none: [&EncodedPacket; 0] = [];
        assert!(!shed_asks_key_frame(none));
        assert!(!shed_asks_key_frame([&tl1]));
        assert!(!shed_asks_key_frame(&[tl1.clone(), tl1.clone()]));
        assert!(shed_asks_key_frame([&tl0]));
        assert!(shed_asks_key_frame(&[tl1.clone(), tl0.clone()]));
        assert!(shed_asks_key_frame([&key]));
        assert!(shed_asks_key_frame([&packet(true, true)]));
    }

    /// The VP9 pump's wiring, which no cell reaches: it hands its lanes' switch
    /// to every encoder it builds, frames every packet through
    /// [`record_bytes`], and its four shed arms ask through [`on_shed`]. The
    /// pump's other key-frame asks stay: a scene change, and the lock's edge
    /// (FR-164 D1: one ask at an edge of either reading).
    /// FR-148 P4b-6 step 6e — and it tells its lanes whether its pipeline has
    /// a follower on every pass, from the count it takes under the same lock
    /// as its pipeline's key frame requests, before the pass's encode: the
    /// pass that takes a joiner's request turns layering off before it
    /// encodes the joiner's key frame.
    #[test]
    fn the_vp9_pump_wires_the_switch_the_record_and_the_shed_arms() {
        let src = include_str!("../peer.rs").replace("\r\n", "\n");
        let head = "async fn media_pump_vp9_444_dc(";
        assert_eq!(src.matches(head).count(), 1);
        let body = &src[src.find(head).unwrap()..];
        let body = &body[..body.find("\n}\n").expect("the pump's end")];
        assert_eq!(body.matches("Vp9Encoder::new_with_fps_chroma(").count(), 1);
        assert_eq!(
            body.matches("e.with_layering(lanes.layering()),").count(),
            1
        );
        let framing = "bytes::Bytes::from(crate::encode::layering::record_bytes(&p, ts_us));";
        assert_eq!(body.matches(framing).count(), 1);
        assert_eq!(body.matches("frame_video_bytes(").count(), 0);
        let ask = "crate::encode::layering::on_shed(&keyframe_requested, session_id, ";
        assert_eq!(body.matches(ask).count(), 4, "the four shed arms");
        assert_eq!(body.matches("keyframe_requested.store(true").count(), 2);
        let followed = concat!(
            "let (shared_kf, followers) = pipeline.take_keyframe_requested_counted();\n",
            "        lanes.followed(followers > 0);"
        );
        assert_eq!(body.matches(followed).count(), 1, "the follower fact");
        assert_eq!(body.matches("lanes.followed(").count(), 1, "stored once");
        let encode = "enc.encode_charged(&frame, gate).await";
        assert_eq!(body.matches(encode).count(), 1, "the pass's encode");
        assert!(
            body.find(followed) < body.find(encode),
            "stored before the encode"
        );
    }

    /// FR-148 P4b-6 step 6e: the two facts an encoder stores turn the switch
    /// off where they are stored, before its next frame: a build whose rate
    /// control is not CBR, at the build, and a refusal of error resilience, at
    /// the refusal. A CBR build leaves the switch as it was.
    #[test]
    fn vbr_or_a_refusal_turns_the_switch_off_where_it_is_stored() {
        let switch = Layering::new();
        switch.set(true);
        switch.held_by_libvpx(true);
        assert!(switch.is_on(), "a CBR build leaves it on");
        switch.held_by_libvpx(false);
        assert!(!switch.is_on(), "a VBR build: off at the build");
        assert_eq!(switch.holder(), Holder::Libvpx { cbr: false });
        let switch = Layering::new();
        switch.set(true);
        switch.held_by_libvpx(true);
        switch.refused();
        assert!(!switch.is_on(), "a refusal: off at the refusal");
        assert_eq!(switch.holder(), Holder::Refused);
    }

    /// FR-148 P4b-6 step 6e: a blocking fact turns the switch off where it is
    /// stored and keeps it off until the lane's verdict takes it at a window's
    /// close: `set(true)` is refused while a fact is untaken, so a window that
    /// closes as a fact is stored cannot turn layering on past it. A fact is
    /// taken once, alone.
    #[test]
    fn a_blocking_fact_keeps_the_switch_off_until_the_verdict_takes_it() {
        let all = [Block::Follower, Block::Undeclared, Block::Vbr, Block::Cell];
        for block in all {
            let switch = Layering::new();
            switch.set(true);
            assert!(switch.is_on(), "{block:?}");
            switch.block(block);
            assert!(!switch.is_on(), "{block:?}: off at once");
            switch.set(true);
            assert!(!switch.is_on(), "{block:?}: on is refused");
            let taken = switch.take_blocks();
            for other in all {
                assert_eq!(taken.has(other), other == block, "{block:?}: {other:?}");
            }
            assert_eq!(switch.take_blocks(), Blocks::default(), "{block:?}: once");
            switch.set(true);
            assert!(switch.is_on(), "{block:?}: on, once taken");
            switch.set(false);
            assert!(!switch.is_on(), "{block:?}");
        }
    }
}
