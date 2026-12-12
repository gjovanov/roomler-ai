// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17 (#4921): the frame the `gpu-cross` child proves on.
//!
//! The child proves its forms on one frame of the panel's output, each copy
//! compared with D3D11's copy of that frame, the reference. A frame of one
//! colour cannot tell a copy from no copy ([`super::tells_a_copy`]). On
//! neo16 (an AMD panel beside an NVIDIA adapter, under SYSTEM) the child kept
//! the duplication's first frame in each of agent 0.4.246's three tries, and
//! each was of one colour. So the child takes frames, within [`FRAME_WAIT`]
//! of the duplication's start, until one can tell a copy ([`pick`]):
//!
//! | A frame the duplication hands out | What the child does |
//! |---|---|
//! | the first | reads it back through D3D11, whatever its fields say |
//! | a later one with `LastPresentTime` and `AccumulatedFrames` both zero: only the pointer moved | gives it back unread |
//! | any other later one | reads it back |
//! | read back, of one colour | gives it back, and takes the next one [`READ_GAP`] later |
//! | read back, of two colours | keeps it: its copy is the reference |
//!
//! The first frame is read whatever its fields say, as the session's own
//! capture reads it (`system_context::dxgi_direct`, P8a): the first acquire
//! after a duplication is made can report `LastPresentTime` zero while it
//! carries the desktop image, and a still desktop hands out no other. A later
//! pointer-only frame's surface holds the image of the frame before it, so
//! reading it again tells nothing new.
//!
//! With no frame in that time the child could not try at `duplicate`, as
//! before; with frames and none of two colours, at `reference`, naming them
//! ([`Frames::could_not_try`]). Either way it says the frames it took as its
//! `frames` line ([`super::Line::Frames`]), which the trigger's log line
//! carries ([`Frames::words`]).
//!
//! The rule runs over a [`Duplication`]: the child's DXGI duplication and the
//! diagnostic's stand-in texture (`system_context::gpu_cross`), and this
//! module's cells' frames, which need no GPU.

use serde::{Deserialize, Serialize};
use std::time::Duration;

/// How long the child takes frames for, from the duplication's start: the
/// first frame and the one it keeps alike.
pub(crate) const FRAME_WAIT: Duration = Duration::from_secs(5);

/// After a frame of one colour, how long the child waits before it takes the
/// next. The duplication keeps what is presented meanwhile, so the next frame
/// is the newest. It holds D3D11's readbacks to ten a second beside the live
/// session, whose own capture reads its frames back on the same adapter:
/// frames that keep reading one colour (a black screen that presents, or a
/// readback that reads nothing) would otherwise be read back to back for the
/// whole of [`FRAME_WAIT`].
pub(crate) const READ_GAP: Duration = Duration::from_millis(100);

/// The step of a `could_not_try` that saw no frame at all.
pub(crate) const NO_FRAME_STEP: &str = "duplicate";
/// The step of a `could_not_try` that saw frames, none of two colours.
pub(crate) const NO_REFERENCE_STEP: &str = "reference";

/// What the duplication says of a frame it hands out: the two fields of its
/// `DXGI_OUTDUPL_FRAME_INFO` that the rule reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Offered {
    /// `LastPresentTime` is not zero: the desktop image was presented since
    /// the last frame.
    pub(crate) presented: bool,
    /// `AccumulatedFrames`: the presents the surface took since the last
    /// frame.
    pub(crate) accumulated: u32,
}

impl Offered {
    /// Only the pointer moved: neither field says the image changed (the
    /// session's own test, `system_context::dxgi_direct`'s P8a).
    pub(crate) fn pointer_only(self) -> bool {
        !self.presented && self.accumulated == 0
    }

    /// `LastPresentTime!=0, AccumulatedFrames=1`.
    fn words(self) -> String {
        format!(
            "LastPresentTime{}, AccumulatedFrames={}",
            if self.presented { "!=0" } else { "=0" },
            self.accumulated
        )
    }
}

/// The frames [`pick`] took.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Frames {
    /// Every frame the duplication handed out, the one kept included.
    pub(crate) seen: u32,
    /// Given back unread: a later frame that only the pointer moved.
    pub(crate) pointer_only: u32,
    /// Given back once D3D11's copy of it held one colour (uniform).
    pub(crate) uniform: u32,
    /// The last frame was kept, to prove on.
    pub(crate) kept: bool,
    /// The first frame's fields: whether the duplication's first frame was a
    /// pointer-only one is #4921's first question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) first: Option<Offered>,
    /// The last frame's fields: the kept one's, when one was kept.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) last: Option<Offered>,
}

impl Frames {
    /// `3 seen, 1 pointer-only, 1 uniform; first: LastPresentTime=0,
    /// AccumulatedFrames=0; kept the last: LastPresentTime!=0,
    /// AccumulatedFrames=1`, as the trigger's log line carries it. The first
    /// frame is named only when it is not the last.
    pub(crate) fn words(&self) -> String {
        let mut words = self.counts();
        if self.seen > 1
            && let Some(first) = self.first
        {
            words.push_str(&format!("; first: {}", first.words()));
        }
        if let Some(last) = self.last {
            let which = if self.kept { "kept the last" } else { "last" };
            words.push_str(&format!("; {which}: {}", last.words()));
        }
        words
    }

    fn counts(&self) -> String {
        format!(
            "{} seen, {} pointer-only, {} uniform",
            self.seen, self.pointer_only, self.uniform
        )
    }

    /// The child's `(step, why)` when it kept no frame within `within`: at
    /// `duplicate` when none came (`no frame in 5 s`, as before #4921), else
    /// at `reference`, naming the frames it saw and the last one's fields. The
    /// first frame's are left to [`Frames::words`], so that the cached state
    /// fits `rc:media-plan`'s line (`media_plan::MAX_WHY`).
    pub(crate) fn could_not_try(&self, within: Duration) -> (&'static str, String) {
        let secs = within.as_secs();
        if self.seen == 0 {
            return (NO_FRAME_STEP, format!("no frame in {secs} s"));
        }
        let mut why = format!("no frame in {secs} s could tell a copy: {}", self.counts());
        if let Some(last) = self.last {
            why.push_str(&format!("; last: {}", last.words()));
        }
        (NO_REFERENCE_STEP, why)
    }
}

/// Where [`pick`] takes its frames: the child's duplication or stand-in
/// (`system_context::gpu_cross`), or a cell's frames.
pub(crate) trait Duplication {
    /// A frame the duplication handed out, held until it is given back or
    /// kept.
    type Frame;
    /// Why the duplication cannot go on: a `could_not_try`'s step and words.
    type Error;
    /// The next frame, within one wait of the duplication's own: `None` when
    /// none came. A `None` takes that wait, so that [`pick`]'s bound ends
    /// the loop.
    fn take(&mut self) -> Result<Option<(Self::Frame, Offered)>, Self::Error>;
    /// D3D11's copy of `frame`, its BGRA rows packed.
    fn read(&mut self, frame: &Self::Frame) -> Result<Vec<u8>, Self::Error>;
    /// Give `frame` back, so that the duplication can hand out the next.
    fn give_back(&mut self, frame: Self::Frame);
    /// The first frame came: the child's step moves from `duplicate` to
    /// `reference`, so that a death or a failure from here on names it.
    fn first_came(&mut self);
    /// The time since the duplication started.
    fn elapsed(&self) -> Duration;
    /// Wait `pause` before the next frame.
    fn rest(&mut self, pause: Duration);
}

/// The frame [`pick`] kept, and D3D11's copy of it.
pub(crate) struct Picked<F> {
    pub(crate) frame: F,
    pub(crate) reference: Vec<u8>,
}

/// What [`pick`] answers: the frame it kept, `None` when none could tell a
/// copy in time, or why the duplication failed.
pub(crate) type Kept<D> =
    Result<Option<Picked<<D as Duplication>::Frame>>, <D as Duplication>::Error>;

/// The rule (the module doc's table): frames from `duplication` until one
/// can tell a copy, within `within` of its start. Every frame it does not
/// keep is given back, a failure's included, and the frames it took are said
/// either way.
pub(crate) fn pick<D: Duplication>(duplication: &mut D, within: Duration) -> (Kept<D>, Frames) {
    let mut frames = Frames::default();
    while duplication.elapsed() < within {
        let (frame, offered) = match duplication.take() {
            Ok(Some(taken)) => taken,
            Ok(None) => continue,
            Err(e) => return (Err(e), frames),
        };
        let first = frames.seen == 0;
        if first {
            duplication.first_came();
            frames.first = Some(offered);
        }
        frames.seen += 1;
        frames.last = Some(offered);
        if !first && offered.pointer_only() {
            frames.pointer_only += 1;
            duplication.give_back(frame);
            continue;
        }
        let reference = match duplication.read(&frame) {
            Ok(reference) => reference,
            Err(e) => {
                duplication.give_back(frame);
                return (Err(e), frames);
            }
        };
        if super::tells_a_copy(&reference) {
            frames.kept = true;
            return (Ok(Some(Picked { frame, reference })), frames);
        }
        frames.uniform += 1;
        duplication.give_back(frame);
        duplication.rest(READ_GAP);
    }
    (Ok(None), frames)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// A frame of the duplication's own 240 Hz.
    const FRAME_GAP: Duration = Duration::from_millis(4);
    /// The duplication's wait with no frame (`AcquireNextFrame`'s 100 ms).
    const NO_FRAME: Duration = Duration::from_millis(100);
    /// D3D11's readback of a 2560×1600 frame on neo16, about (FR-135 S2b).
    const READBACK: Duration = Duration::from_millis(6);

    const PRESENTED: Offered = Offered {
        presented: true,
        accumulated: 1,
    };
    const POINTER_ONLY: Offered = Offered {
        presented: false,
        accumulated: 0,
    };

    /// What a cell's duplication does next.
    #[derive(Debug, Clone, Copy)]
    enum Next {
        /// No frame within the wait: a still desktop.
        Nothing,
        /// A frame with these fields, whose copy holds two colours or one.
        Frame { offered: Offered, two: bool },
        /// The duplication fails here (`ACCESS_LOST`, a mode change).
        Fails,
        /// A frame whose readback fails.
        Unreadable(Offered),
    }

    fn frame(offered: Offered, two: bool) -> Next {
        Next::Frame { offered, two }
    }

    /// A cell's duplication: its frames, a clock of its own, and what the rule
    /// did with each frame, by the frame's place among those taken.
    #[derive(Default)]
    struct Script {
        next: VecDeque<Next>,
        now: Duration,
        taken: usize,
        /// Each frame read, and when.
        read: Vec<(usize, Duration)>,
        given_back: Vec<usize>,
        rests: Vec<Duration>,
        /// The frames taken when `first_came` was called, once per call.
        first_came: Vec<usize>,
        /// Whose copy holds two colours, by place.
        two: Vec<bool>,
        unreadable: Vec<usize>,
    }

    impl Script {
        fn of(next: &[Next]) -> Self {
            Self {
                next: next.iter().copied().collect(),
                ..Self::default()
            }
        }

        fn read_ids(&self) -> Vec<usize> {
            self.read.iter().map(|(id, _)| *id).collect()
        }
    }

    impl Duplication for Script {
        type Frame = usize;
        type Error = &'static str;

        /// Past its script, a still desktop: no frame within each wait.
        fn take(&mut self) -> Result<Option<(usize, Offered)>, &'static str> {
            let (offered, two) = match self.next.pop_front().unwrap_or(Next::Nothing) {
                Next::Nothing => {
                    self.now += NO_FRAME;
                    return Ok(None);
                }
                Next::Fails => return Err("the duplication failed"),
                Next::Frame { offered, two } => (offered, two),
                Next::Unreadable(offered) => {
                    self.unreadable.push(self.taken);
                    (offered, false)
                }
            };
            self.now += FRAME_GAP;
            let id = self.taken;
            self.taken += 1;
            self.two.push(two);
            Ok(Some((id, offered)))
        }

        fn read(&mut self, frame: &usize) -> Result<Vec<u8>, &'static str> {
            self.now += READBACK;
            self.read.push((*frame, self.now));
            if self.unreadable.contains(frame) {
                return Err("the readback failed");
            }
            Ok(if self.two[*frame] {
                [[0x10, 0x20, 0x30, 0xff], [0x11, 0x20, 0x30, 0xff]].concat()
            } else {
                [0x10, 0x20, 0x30, 0xff].repeat(2)
            })
        }

        fn give_back(&mut self, frame: usize) {
            self.given_back.push(frame);
        }

        fn first_came(&mut self) {
            self.first_came.push(self.taken);
        }

        fn elapsed(&self) -> Duration {
            self.now
        }

        fn rest(&mut self, pause: Duration) {
            self.rests.push(pause);
            self.now += pause;
        }
    }

    fn kept(picked: Result<Option<Picked<usize>>, &'static str>) -> Picked<usize> {
        picked.expect("no failure").expect("a frame kept")
    }

    /// The duplication's first frame is read whatever its fields say, as the
    /// session's capture reads it (P8a): its first acquire can say
    /// `LastPresentTime` zero while it carries the desktop image, and on a
    /// still desktop there is no other frame. Of one colour, it is given back
    /// and the next presented frame is read: #4921's first candidate on
    /// neo16.
    #[test]
    fn the_first_frame_is_read_whatever_its_fields_say() {
        let mut d = Script::of(&[frame(POINTER_ONLY, true)]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        let picked = kept(picked);
        assert_eq!((picked.frame, d.read_ids()), (0, vec![0]));
        assert!(d.given_back.is_empty(), "the kept frame is held");
        assert_eq!(
            frames.words(),
            "1 seen, 0 pointer-only, 0 uniform; kept the last: LastPresentTime=0, \
             AccumulatedFrames=0"
        );

        let mut d = Script::of(&[frame(POINTER_ONLY, false), frame(PRESENTED, true)]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert_eq!(kept(picked).frame, 1);
        assert_eq!((d.read_ids(), d.given_back), (vec![0, 1], vec![0]));
        assert_eq!(
            frames.words(),
            "2 seen, 0 pointer-only, 1 uniform; first: LastPresentTime=0, \
             AccumulatedFrames=0; kept the last: LastPresentTime!=0, AccumulatedFrames=1"
        );
        assert_eq!(
            d.first_came,
            vec![1],
            "the step moves once, at the first frame"
        );
    }

    /// A later frame that only the pointer moved is given back unread: its
    /// surface holds the frame before it. Read, these would have been kept.
    #[test]
    fn a_later_pointer_only_frame_is_given_back_unread() {
        let mut d = Script::of(&[
            frame(PRESENTED, false),
            frame(POINTER_ONLY, true),
            frame(POINTER_ONLY, true),
            frame(PRESENTED, true),
        ]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert_eq!(kept(picked).frame, 3);
        assert_eq!(d.read_ids(), vec![0, 3], "the pointer-only frames unread");
        assert_eq!(d.given_back, vec![0, 1, 2], "every frame passed over");
        assert_eq!(
            frames,
            Frames {
                seen: 4,
                pointer_only: 2,
                uniform: 1,
                kept: true,
                first: Some(PRESENTED),
                last: Some(PRESENTED),
            }
        );
    }

    /// Only a frame whose two fields are both zero is pointer-only, as the
    /// session reads it: one with presents accumulated is read.
    #[test]
    fn a_frame_with_presents_accumulated_is_read() {
        let accumulated = Offered {
            presented: false,
            accumulated: 2,
        };
        let mut d = Script::of(&[frame(PRESENTED, false), frame(accumulated, true)]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert_eq!(kept(picked).frame, 1);
        assert_eq!((frames.pointer_only, d.read_ids()), (0, vec![0, 1]));
    }

    /// A presented frame of one colour is given back, and the next is taken
    /// [`READ_GAP`] later, so that the readbacks stay ten a second at most.
    /// The first of two colours is kept, with D3D11's copy of it.
    #[test]
    fn a_uniform_frame_is_given_back_and_the_next_taken_a_gap_later() {
        let mut d = Script::of(&[
            frame(PRESENTED, false),
            frame(PRESENTED, false),
            frame(PRESENTED, true),
        ]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        let picked = kept(picked);
        assert_eq!(picked.frame, 2);
        assert!(super::super::tells_a_copy(&picked.reference));
        assert_eq!((d.read_ids(), d.given_back), (vec![0, 1, 2], vec![0, 1]));
        assert_eq!(d.rests, vec![READ_GAP, READ_GAP]);
        for pair in d.read.windows(2) {
            assert!(pair[1].1 - pair[0].1 >= READ_GAP, "{:?}", d.read);
        }
        assert_eq!((frames.seen, frames.uniform), (3, 2));
    }

    /// The 5 s run out with frames and none of two colours: could not try at
    /// `reference`, naming the frames seen and the last one's fields. Every
    /// frame went back, and the bound holds to within one wait. A still
    /// desktop of one colour reads so too, as it should.
    #[test]
    fn the_5_s_run_out_could_not_try_at_reference_naming_the_frames() {
        let mut d = Script::of(&[
            frame(POINTER_ONLY, false),
            frame(POINTER_ONLY, true),
            frame(PRESENTED, false),
        ]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert!(matches!(picked, Ok(None)));
        assert_eq!((d.read_ids(), d.given_back), (vec![0, 2], vec![0, 1, 2]));
        assert!(
            d.now >= FRAME_WAIT && d.now < FRAME_WAIT + NO_FRAME + READ_GAP,
            "{:?}",
            d.now
        );
        assert_eq!(
            frames.could_not_try(FRAME_WAIT),
            (
                "reference",
                "no frame in 5 s could tell a copy: 3 seen, 1 pointer-only, 2 uniform; \
                 last: LastPresentTime!=0, AccumulatedFrames=1"
                    .to_string()
            )
        );

        let mut still = Script::of(&[frame(PRESENTED, false)]);
        let (picked, frames) = pick(&mut still, FRAME_WAIT);
        assert!(matches!(picked, Ok(None)));
        assert_eq!(
            frames.could_not_try(FRAME_WAIT).1,
            "no frame in 5 s could tell a copy: 1 seen, 0 pointer-only, 1 uniform; \
             last: LastPresentTime!=0, AccumulatedFrames=1"
        );
    }

    /// No frame at all in 5 s: could not try at `duplicate`, in the words it
    /// had before #4921, and the step never moved. A frame that comes after
    /// the bound is not taken.
    #[test]
    fn no_frame_in_5_s_could_not_try_at_duplicate_as_before() {
        let mut script = [Next::Nothing; 51];
        script[50] = frame(PRESENTED, true);
        let mut d = Script::of(&script);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert!(matches!(picked, Ok(None)));
        assert_eq!((d.taken, frames.clone()), (0, Frames::default()));
        assert!(d.first_came.is_empty());
        assert_eq!(
            frames.could_not_try(FRAME_WAIT),
            ("duplicate", "no frame in 5 s".to_string())
        );
        assert_eq!(frames.words(), "0 seen, 0 pointer-only, 0 uniform");
    }

    /// A failure ends the pick with what it said, and the frame in hand goes
    /// back first.
    #[test]
    fn a_failure_ends_the_pick_and_its_frame_goes_back() {
        let mut d = Script::of(&[frame(PRESENTED, false), Next::Unreadable(PRESENTED)]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert_eq!(picked.err(), Some("the readback failed"));
        assert_eq!((d.given_back, frames.seen), (vec![0, 1], 2));

        let mut d = Script::of(&[frame(PRESENTED, false), Next::Fails]);
        let (picked, frames) = pick(&mut d, FRAME_WAIT);
        assert_eq!(picked.err(), Some("the duplication failed"));
        assert_eq!((d.given_back, frames.seen), (vec![0], 1));
    }

    /// The `frames` line's JSON, as the parent reads it.
    #[test]
    fn the_frames_round_trip_as_json() {
        let frames = Frames {
            seen: 3,
            pointer_only: 1,
            uniform: 1,
            kept: true,
            first: Some(POINTER_ONLY),
            last: Some(PRESENTED),
        };
        let json = serde_json::to_string(&frames).unwrap();
        assert_eq!(
            json,
            r#"{"seen":3,"pointer_only":1,"uniform":1,"kept":true,"first":{"presented":false,"accumulated":0},"last":{"presented":true,"accumulated":1}}"#
        );
        assert_eq!(serde_json::from_str::<Frames>(&json).unwrap(), frames);
        assert_eq!(
            serde_json::from_str::<Frames>(
                r#"{"seen":0,"pointer_only":0,"uniform":0,"kept":false}"#
            )
            .unwrap(),
            Frames::default(),
            "no frame, no fields"
        );
    }
}
