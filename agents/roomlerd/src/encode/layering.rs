// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-148 P4b-6 step 6d — the temporal-layer switch, and what a frame no later
//! frame predicts from changes after the encoder.
//!
//! [`Layering`] belongs to the pump's lanes ([`crate::media_deadline::Pump`]),
//! and the VP9 pump hands it to every libvpx encoder it builds. While it is on,
//! libvpx alternates TL0 and TL1 frames from a key frame and marks each TL1
//! packet [`EncodedPacket::discardable`]. Nothing turns it on yet: 6e does.
//!
//! Two rules follow a discardable packet, kept here so the default build tests
//! them: its `video-bytes` record carries bit 1 ([`record_bytes`]), and a shed
//! of discardable packets only asks no key frame ([`shed_asks_key_frame`]).

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::EncodedPacket;

/// The temporal-layer switch: off when made, and shared by its clones.
#[derive(Clone, Debug, Default)]
pub struct Layering(Arc<AtomicBool>);

impl Layering {
    /// A switch, off.
    pub fn new() -> Self {
        Self::default()
    }

    /// Turn layering on or off. An encoder reads the switch at its next frame
    /// and lands the change on a key frame.
    pub fn set(&self, on: bool) {
        self.0.store(on, Ordering::Relaxed);
    }

    /// Whether layering is asked for.
    pub fn is_on(&self) -> bool {
        self.0.load(Ordering::Relaxed)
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
    asked: &AtomicBool,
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
    /// pump's other key-frame asks (a scene change, and the lock's two) stay.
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
        assert_eq!(body.matches("keyframe_requested.store(true").count(), 3);
    }
}
