// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-148 P3-3's cells: the scheduler's wants and room terms, table-driven;
//! the interval, its doubling and each reset; the minute's budget; the
//! unfenced windows between spans; the edges' verdict; the exit; the line.

use super::*;

const MS: Duration = Duration::from_millis(1);

/// A session that wants its open measured and has room: a probe is due once
/// room has held for one closed sample.
fn wanting() -> Terms {
    Terms {
        budget_on: true,
        measured: false,
        opening_bps: Some(4_000_000),
        app_limited: true,
        queue: Some(2 * MS),
        least: Some(40 * MS),
        rate_bps: Some(1_000_000),
        frame: 6_000,
        newest: Some((125_000, Duration::from_secs(1))),
        clear_windows: u32::MAX,
        delivered: 60 * 125_000,
        ..Terms::default()
    }
}

fn set(wants: &[Want]) -> WantSet {
    let mut s = WantSet::default();
    for &w in wants {
        s.add(w);
    }
    s
}

/// Each want, alone, and what tops it (§2.1): it counts only 15 % over the
/// low edge, and a fresh high edge bounds every top but W-stale's.
#[test]
fn each_want_stands_on_its_own_term_with_its_top() {
    let quiet = Terms {
        measured: true,
        ..wanting()
    };
    let relay = |t: Terms| Terms {
        pinned: true,
        ceiling_bps: Some(1_000_000),
        content_bps: Some(6_000_000),
        ..t
    };
    type Row = (&'static str, Terms, &'static [Want], Option<u64>);
    let rows: [Row; 13] = [
        ("measured, nothing else", quiet, &[], None),
        ("W-open", wanting(), &[Want::Open], Some(4_000_000)),
        (
            "W-open under a fresh high edge",
            Terms {
                high: Some((2_500_000, Duration::from_secs(1))),
                ..wanting()
            },
            &[Want::Open],
            Some(2_500_000),
        ),
        (
            "W-open no 15 % over the low edge",
            Terms {
                low_bps: Some(3_600_000),
                ..wanting()
            },
            &[],
            None,
        ),
        ("W-rate", relay(quiet), &[Want::Rate], Some(2_000_000)),
        (
            "W-rate unpinned",
            Terms {
                pinned: false,
                ..relay(quiet)
            },
            &[],
            None,
        ),
        (
            "W-rate with the content no 15 % over the ceiling",
            Terms {
                content_bps: Some(1_100_000),
                ..relay(quiet)
            },
            &[],
            None,
        ),
        (
            "W-rate with a fresh high edge within 15 % of the ceiling",
            Terms {
                high: Some((1_100_000, Duration::from_secs(1))),
                ..relay(quiet)
            },
            &[],
            None,
        ),
        (
            "W-fps",
            Terms {
                fps_top: Some(3_000_000),
                ..quiet
            },
            &[Want::Fps],
            Some(3_000_000),
        ),
        (
            "W-dims",
            Terms {
                dims_top: Some(5_000_000),
                ..quiet
            },
            &[Want::Dims],
            Some(5_000_000),
        ),
        (
            "W-profile",
            Terms {
                profile_top: Some(1_000_000),
                low_bps: Some(500_000),
                ..quiet
            },
            &[Want::Profile],
            Some(1_000_000),
        ),
        (
            "W-stale: the edge past 45 s, under the content, pinned under it",
            Terms {
                high: Some((2_000_000, STALE_AFTER)),
                pinned: true,
                ceiling_bps: Some(2_000_000),
                content_bps: Some(8_000_000),
                ..quiet
            },
            &[Want::Stale],
            Some(3_000_000),
        ),
        (
            "W-stale not yet stale",
            Terms {
                high: Some((2_000_000, STALE_AFTER - MS)),
                pinned: true,
                ceiling_bps: Some(2_000_000),
                content_bps: Some(8_000_000),
                ..quiet
            },
            &[],
            None,
        ),
    ];
    for (name, terms, want, top) in rows {
        assert_eq!(wants(&terms), (set(want), top), "{name}");
    }
}

/// Each room term, alone, fails the room with its own word, first to last.
#[test]
fn each_room_term_fails_the_room_alone() {
    let now = Instant::now() + Duration::from_secs(60);
    let lately = Some(now - Duration::from_secs(9));
    let long_ago = Some(now - QUIET);
    let room_with = |f: fn(&mut Terms, Option<Instant>), at| {
        let mut t = wanting();
        f(&mut t, at);
        room(&t, now, true)
    };
    type Row = (fn(&mut Terms, Option<Instant>), Why);
    let rows: [Row; 10] = [
        (|t, _| t.app_limited = false, Why::R1AppLimited),
        (|t, _| t.queue = Some(NO_QUEUE), Why::R2Queue),
        (|t, _| t.held_lately = true, Why::R3Held),
        (|t, _| t.stalled = true, Why::R3Stalled),
        (|t, at| t.still_at = at, Why::R3Still),
        (|t, at| t.loss_at = at, Why::R4Loss),
        (|t, at| t.viewer_at = at, Why::R5Viewer),
        (|t, _| t.key_frame_pending = true, Why::R6KeyFrame),
        (|t, at| t.carrier_at = at, Why::R7Carrier),
        (|t, _| t.flip_pending = true, Why::R7Flip),
    ];
    for (f, why) in rows {
        assert_eq!(room_with(f, lately), Err(why), "{}", why.word());
        let gone = room_with(f, long_ago);
        let instant = matches!(
            why,
            Why::R3Still | Why::R4Loss | Why::R5Viewer | Why::R7Carrier
        );
        assert_eq!(gone.is_ok(), instant, "{} after {QUIET:?}", why.word());
    }
    assert_eq!(room(&wanting(), now, false), Err(Why::R8Control));
    assert_eq!(room(&wanting(), now, true), Ok(()));
    // R2: a sample that did not count shows no queue.
    let uncounted = Terms {
        queue: None,
        ..wanting()
    };
    assert_eq!(room(&uncounted, now, true), Ok(()));
    // R6: a key frame within the least and S, and one after it.
    let mut t = wanting();
    t.key_frame_at = Some(now - (40 * MS + KEY_FRAME_AFTER) + MS);
    assert_eq!(room(&t, now, true), Err(Why::R6KeyFrame));
    t.key_frame_at = Some(now - (40 * MS + KEY_FRAME_AFTER));
    assert_eq!(room(&t, now, true), Ok(()));
}

/// The decision's order: no want is idle and says nothing; `budget=off`
/// first (E6); then the room, its hold, the quiet, the fold, the fence and the
/// interval.
#[test]
fn a_probe_needs_a_want_the_budget_and_room_held_for_a_sample() {
    let t0 = Instant::now();
    let mut s = Schedule::new();
    let idle = Terms {
        measured: true,
        ..wanting()
    };
    assert_eq!(s.decide(t0, &idle, true, 0), Decision::Idle);
    let off = Terms {
        budget_on: false,
        ..wanting()
    };
    assert_eq!(
        s.decide(t0, &off, true, 0),
        Decision::Skip(Why::BudgetOff, set(&[Want::Open]))
    );
    let mut s = Schedule::new();
    assert_eq!(
        s.decide(t0, &wanting(), true, 0),
        Decision::Skip(Why::RoomHold, set(&[Want::Open]))
    );
    match s.decide(t0 + ROOM_HOLD, &wanting(), true, 0) {
        Decision::Probe(given, wants) => {
            assert_eq!(wants, set(&[Want::Open]));
            assert_eq!(
                (given.rate_bps, given.least, given.top_bps),
                (1_000_000, 40 * MS, 4_000_000)
            );
            assert_eq!(given.delivered, (125_000, Duration::from_secs(1)));
        }
        other => panic!("{other:?}"),
    }
    // D95 (R1″): with no figure of what the stream delivered over a whole
    // window, no probe starts, as with no rate.
    let mut unread = Schedule::new();
    let no_figure = Terms {
        newest: None,
        ..wanting()
    };
    unread.decide(t0, &no_figure, true, 0);
    assert_eq!(
        unread.decide(t0 + ROOM_HOLD, &no_figure, true, 0),
        Decision::Skip(Why::NoRate, set(&[Want::Open]))
    );
    // The probe ends, a viewer's ask stopped it: quiet, then the fold.
    let end = t0 + Duration::from_secs(3);
    s.ended(end, 100_000, true);
    let at = end + Duration::from_secs(1);
    s.decide(at, &wanting(), true, u64::MAX);
    let after_hold = at + ROOM_HOLD;
    assert_eq!(
        s.decide(after_hold, &wanting(), true, u64::MAX),
        Decision::Skip(Why::Quiet, set(&[Want::Open]))
    );
    let after_quiet = end + QUIET;
    assert_eq!(
        s.decide(after_quiet, &wanting(), true, u64::MAX),
        Decision::Skip(Why::Folding, set(&[Want::Open]))
    );
    s.folded(Moved::Held);
    let fenced = Terms {
        clear_windows: 1,
        ..wanting()
    };
    assert_eq!(
        s.decide(after_quiet, &fenced, true, u64::MAX),
        Decision::Skip(Why::Fenced, set(&[Want::Open]))
    );
    // Held edges doubled the interval to 8 s, long passed at the quiet's end.
    assert_eq!(s.interval(), 2 * INTERVAL_MIN);
    assert!(matches!(
        s.decide(after_quiet, &wanting(), true, u64::MAX),
        Decision::Probe(..)
    ));
}

/// Drives a schedule through a probe that ends at `at` and folds `moved`.
fn probe_and_fold(s: &mut Schedule, at: Instant, t: &Terms, moved: Moved) -> Decision {
    let d = s.decide(at, t, true, u64::MAX);
    s.ended(at, 1_000, false);
    s.folded(moved);
    d
}

/// The interval doubles while probes leave the edges where they were, up to
/// 64 s; a raise, a new want, a new pair or association, and the least moved
/// by more than 20 % each bring it back to 4 s; a lowered edge leaves it.
#[test]
fn the_interval_doubles_to_its_most_and_each_reset_brings_it_back() {
    let t0 = Instant::now();
    let mut s = Schedule::new();
    let t = wanting();
    s.decide(t0, &t, true, u64::MAX);
    let mut at = t0 + ROOM_HOLD;
    let mut seen = vec![];
    for _ in 0..6 {
        assert!(
            matches!(
                probe_and_fold(&mut s, at, &t, Moved::Held),
                Decision::Probe(..)
            ),
            "{seen:?}"
        );
        seen.push(s.interval().as_secs());
        at += s.interval() + ROOM_HOLD;
        s.decide(at - ROOM_HOLD, &t, true, u64::MAX);
    }
    assert_eq!(seen, [8, 16, 32, 64, 64, 64]);
    // Within the interval: no probe.
    let early = at - ROOM_HOLD + Duration::from_secs(1);
    s.ended(early, 0, false);
    s.folded(Moved::Lowered);
    assert_eq!(s.interval(), INTERVAL_MAX, "a lowered edge leaves it");
    s.decide(early, &t, true, u64::MAX);
    assert_eq!(
        s.decide(early + ROOM_HOLD, &t, true, u64::MAX),
        Decision::Skip(Why::Interval, set(&[Want::Open]))
    );
    type Reset = (&'static str, fn(&mut Schedule, &mut Terms));
    let resets: [Reset; 4] = [
        ("raised", |s, _| s.folded(Moved::Raised)),
        ("a new want", |_, t| t.fps_top = Some(9_000_000)),
        ("a new pair or association", |_, t| t.carrier_gen += 1),
        ("the least moved by more than 20 %", |_, t| {
            t.least = Some(49 * MS)
        }),
    ];
    for (name, reset) in resets {
        let mut s = s.clone();
        let mut t = t;
        reset(&mut s, &mut t);
        s.decide(early + MS, &t, true, u64::MAX);
        assert_eq!(s.interval(), INTERVAL_MIN, "{name}");
    }
    // The least moved by 20 % or less: no reset.
    let mut held = s.clone();
    let mut t2 = t;
    t2.least = Some(48 * MS);
    held.decide(early + MS, &t2, true, u64::MAX);
    assert_eq!(held.interval(), INTERVAL_MAX);
}

/// The minute's budget: a probe's padding budget must fit in 3 % of what the
/// association delivered over the last minute, with the padding the probes
/// wrote in it; the first W-open probe is exempt once.
#[test]
fn the_minute_budget_bounds_the_padding_and_w_open_is_exempt_once() {
    let t0 = Instant::now();
    let measured = Terms {
        measured: true,
        fps_top: Some(4_000_000),
        ..wanting()
    };
    let cost = padding_budget((125_000, Duration::from_secs(1)), 4_000_000 / 8, 40 * MS);
    let enough = (cost * 100).div_ceil(MINUTE_SHARE_PCT);
    let mut s = Schedule::new();
    s.decide(t0, &measured, true, enough);
    let at = t0 + ROOM_HOLD;
    assert_eq!(
        s.decide(at, &measured, true, enough - 100),
        Decision::Skip(Why::MinuteBudget, set(&[Want::Fps]))
    );
    assert!(matches!(
        s.decide(at, &measured, true, enough),
        Decision::Probe(..)
    ));
    // What the probe wrote counts for a minute.
    s.ended(at, cost, false);
    s.folded(Moved::Raised);
    let next = at + INTERVAL_MIN + ROOM_HOLD;
    s.decide(next - ROOM_HOLD, &measured, true, enough);
    assert_eq!(
        s.decide(next, &measured, true, enough),
        Decision::Skip(Why::MinuteBudget, set(&[Want::Fps]))
    );
    assert_eq!(
        s.padding_in_minute(at + MINUTE),
        0,
        "a minute later it is gone"
    );
    // W-open: exempt once, with nothing delivered.
    let mut s = Schedule::new();
    s.decide(t0, &wanting(), true, 0);
    assert!(matches!(
        s.decide(at, &wanting(), true, 0),
        Decision::Probe(..)
    ));
    s.ended(at, cost, false);
    s.folded(Moved::Raised);
    s.decide(next - ROOM_HOLD, &wanting(), true, 0);
    assert_eq!(
        s.decide(next, &wanting(), true, 0),
        Decision::Skip(Why::MinuteBudget, set(&[Want::Open]))
    );
}

/// The edges' verdict: within 5 % is held; a raise, a new edge or a cleared
/// high edge is raised; a fall is lowered.
#[test]
fn the_edges_verdict_reads_both_edges() {
    let m = 1_000_000;
    let rows = [
        ((Some(m), Some(2 * m)), (Some(m), Some(2 * m)), Moved::Held),
        (
            (Some(m), Some(2 * m)),
            (Some(m + m / 20), Some(2 * m)),
            Moved::Held,
        ),
        (
            (Some(m), Some(2 * m)),
            (Some(m + m / 10), Some(2 * m)),
            Moved::Raised,
        ),
        ((None, None), (Some(m), None), Moved::Raised),
        ((Some(m), Some(2 * m)), (Some(m), None), Moved::Raised),
        (
            (Some(m), Some(2 * m)),
            (Some(m), Some(m + m / 2)),
            Moved::Lowered,
        ),
        ((Some(m), None), (None, None), Moved::Lowered),
        ((None, None), (None, None), Moved::Held),
    ];
    for (before, after, moved) in rows {
        assert_eq!(Moved::of(before, after), moved, "{before:?} -> {after:?}");
    }
}

/// A span starts only after two unfenced viewer windows since the last
/// span's end: the window the span ended in is fenced and does not count.
#[test]
fn two_unfenced_windows_close_between_spans() {
    let t0 = Instant::now();
    let end = t0 + Duration::from_secs(5);
    let mut w = Watch::default();
    let beat = |windows: u64, last: Instant, span_end| Beat {
        windows: Some((windows, last, None)),
        span_end,
        ..Beat::default()
    };
    let b = BudgetRead::default();
    assert_eq!(
        w.terms(t0, b, beat(3, t0, None)).clear_windows,
        u32::MAX,
        "no span yet"
    );
    assert_eq!(
        w.terms(t0, b, beat(3, t0, Some(None))).clear_windows,
        0,
        "open"
    );
    // The first look after the end: the window it ended in has not closed.
    let at = end + 100 * MS;
    assert_eq!(
        w.terms(at, b, beat(7, end - 400 * MS, Some(Some(end))))
            .clear_windows,
        0
    );
    for (closed, clear) in [(8, 0), (9, 1), (10, 2), (12, 4)] {
        assert_eq!(
            w.terms(at, b, beat(closed, at, Some(Some(end))))
                .clear_windows,
            clear,
            "{closed}"
        );
    }
    // A first look that finds the end's window closed counts from there.
    let mut w = Watch::default();
    let later = end + Duration::from_secs(2);
    assert_eq!(
        w.terms(later, b, beat(20, end + 900 * MS, Some(Some(end))))
            .clear_windows,
        0
    );
    assert_eq!(
        w.terms(later, b, beat(22, later, Some(Some(end))))
            .clear_windows,
        2
    );
}

/// The watch's first reads are no change: a session's open is not a loss, an
/// ask or a struggle. A change of the count is one, at its heartbeat.
#[test]
fn the_watch_reads_changes_not_counts() {
    let t0 = Instant::now();
    let mut w = Watch::default();
    let b = BudgetRead {
        loss: Some(5),
        ..BudgetRead::default()
    };
    let beat = Beat {
        asks: 2,
        ..Beat::default()
    };
    let t = w.terms(t0, b, beat);
    assert_eq!((t.loss_at, t.viewer_at), (None, None));
    let at = t0 + Duration::from_secs(1);
    let t = w.terms(
        at,
        BudgetRead { loss: Some(6), ..b },
        Beat { asks: 3, ..beat },
    );
    assert_eq!((t.loss_at, t.viewer_at), (Some(at), Some(at)));
    // Pinned: two heartbeats at 90 % or more of the ceiling.
    let mut w = Watch::default();
    w.note_plan(Plan::of(true, 1_000_000, false, false, false));
    let pinned = Beat {
        applied_bps: 900_000,
        ..Beat::default()
    };
    assert!(!w.terms(t0, b, pinned).pinned);
    assert!(w.terms(t0, b, pinned).pinned);
    assert!(
        !w.terms(
            t0,
            b,
            Beat {
                applied_bps: 899_999,
                ..pinned
            }
        )
        .pinned
    );
    // The VP9-444 pump's direct cap is no ceiling.
    assert_eq!(
        Plan::of(false, u32::MAX, false, false, false).ceiling_bps,
        0
    );
}

/// A stand-in window whose lowering answers `answers`, in turn, then the
/// last for ever.
struct Lowers {
    answers: std::sync::Mutex<Vec<Result<Lowered, RestoreRefusal>>>,
    tries: std::sync::atomic::AtomicU32,
}

impl WindowCalls for Lowers {
    async fn snapshot(&self) -> Option<Windows> {
        Some(SNAP)
    }

    fn try_restore(&self, _: &Windows, _: impl FnOnce() -> bool) -> Result<(), RestoreRefusal> {
        Ok(())
    }

    fn try_lower(&self, _: &Windows) -> Result<Lowered, RestoreRefusal> {
        self.tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let mut answers = self.answers.lock().unwrap();
        if answers.len() > 1 {
            answers.remove(0)
        } else {
            answers[0]
        }
    }
}

use webrtc::sctp::association::windows::{Lowered, RestoreRefusal, Windows};

const SNAP: Windows = Windows {
    cwnd: 4_380,
    ssthresh: 1 << 20,
    partial_bytes_acked: 0,
};

/// The exit always lowers the window toward the snapshot and turns the pacer
/// off: written at once, after the lock was busy, and at a session's end,
/// where it still tried once.
#[tokio::test(start_paused = true)]
async fn the_exit_lowers_the_window_and_turns_the_pacer_off_on_every_path() {
    use webrtc::sctp::association::pacer::PaceSwitch;
    let written = Ok(Lowered {
        before: 48_000,
        after: 4_380,
    });
    for (name, answers, cancel) in [
        ("written", vec![written], false),
        (
            "busy, then written",
            vec![Err(RestoreRefusal::Busy), written],
            false,
        ),
        (
            "busy at the session's end",
            vec![Err(RestoreRefusal::Busy)],
            true,
        ),
    ] {
        let windows = Lowers {
            answers: std::sync::Mutex::new(answers),
            tries: Default::default(),
        };
        let switch = PaceSwitch::default();
        let exit = Exit::new(SNAP, Pacing::on(switch.clone()));
        assert!(switch.is_on(), "{name}");
        let token = tokio_util::sync::CancellationToken::new();
        let (life, _guard) = Lifetime::new(&token);
        if cancel {
            token.cancel();
        }
        let done = exit_probe(&windows, exit, &life, Instant::now()).await;
        assert!(!switch.is_on(), "{name}: the pacer is off");
        let tries = windows.tries.load(std::sync::atomic::Ordering::SeqCst);
        assert!(tries >= 1, "{name}: tried");
        match (cancel, done) {
            (false, Some(d)) => assert_eq!(d.lowered, written.ok(), "{name}"),
            (true, None) => assert_eq!(tries, 1, "{name}: one try"),
            other => panic!("{name}: {other:?}"),
        }
    }
}

/// The line: its fields in order, on one line, under 512 bytes, ran and
/// skipped; its cost is at most one skip line each [`SKIP_EVERY`] and one
/// ran line a probe. FR-148 D98: its last three, the steps' spacing, the
/// windows and the samples they refused, at their most.
#[test]
fn the_line_names_the_probe_and_stays_small() {
    let logged = |f: &dyn Fn()| {
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .finish();
        roomler_log_capture::with_default(subscriber, f);
        log.text()
    };
    let session_id = bson::oid::ObjectId::from_bytes([7; 12]);
    let ran = ProbeLine {
        session_id,
        pump: crate::media_delivery::Pump::FfmpegDc,
        wants: set(&[Want::Open, Want::Rate]),
        interval: Duration::from_secs(64),
        form: LineForm::Ran(Ran {
            stop: "delay",
            start_bps: 18_446_744_073_709,
            target_bps: 18_446_744_073_709,
            pipe_bps: 18_446_744_073_709,
            low_bps: 18_446_744_073_709,
            high_bps: Some(18_446_744_073_709),
            moved: Some(Moved::Lowered),
            lent_bps: 18_446_744_073_709,
            written: 524_288,
            wire_bytes: 600_000,
            rounds: 64,
            noise: Noise::Capped,
            duration_ms: 2_500,
            // FR-148 D98: the most each can read within a probe's 2.5 s:
            // one step over all of it, a window every 40 ms, a sample
            // refused at each millisecond's step.
            step_us: (2_500_000, 2_500_000),
            windows: (62, 2_500),
            refused: 2_500,
        }),
    };
    let out = logged(&|| emit(&ran));
    let mut rest = out.as_str();
    for want in [
        LINE,
        "ran=true",
        "wants=open+rate",
        "stop=delay",
        "provenance=probe",
        "target_bps=",
        "pipe_bps=",
        "high_bps=",
        "moved=lowered",
        "lent_bps=",
        "written=524288",
        "wire_bytes=600000",
        "noise=capped",
        "interval_s=64",
        "step_ms=2500.0/2500.0",
        "windows=62/2500",
        "refused=2500",
    ] {
        let at = rest
            .find(want)
            .unwrap_or_else(|| panic!("{want:?} in order in {out:?}"));
        rest = &rest[at + want.len()..];
    }
    let skipped = ProbeLine {
        form: LineForm::Skipped(Why::MinuteBudget),
        ..ran.clone()
    };
    let skip = logged(&|| emit(&skipped));
    assert!(
        skip.contains("ran=false") && skip.contains("why=minute_budget"),
        "{skip:?}"
    );
    let per_hour = 3_600 / SKIP_EVERY.as_secs() + 3_600 / INTERVAL_MIN.as_secs();
    for (what, l) in [("ran", &out), ("skipped", &skip)] {
        assert_eq!(l.lines().count(), 1, "{l:?}");
        println!(
            "path probe line, {what}: {} bytes; at most {per_hour} lines and {} bytes a session hour",
            l.len(),
            l.len() as u64 * per_hour
        );
        assert!(l.len() < 512, "{} bytes: {l:?}", l.len());
    }
}

/// P3-2's room rule as the task reads it ([`frame_waits`]): a frame in
/// flight that used its room above the pipe, nothing pending, is room; the
/// stream's bytes waiting in the pending queue while what is in flight
/// stands at the cap are none. The rule before read the next frame against
/// what is in flight at every step, and so read the first as `no_room`: in
/// the harness's first run every probe stopped in its first round.
#[test]
fn no_room_is_a_frame_that_waits_under_the_cap() {
    let given = Given {
        rate_bps: 3_000_000,
        least: 80 * MS,
        top_bps: 6_000_000,
        delivered: (375_000, Duration::from_secs(1)),
        noise: None,
    };
    let machine = Beside::new(1_200, given);
    let (cap, msg) = (machine.cap(), machine.message_len() as u64);
    let g = |inflight, pending| webrtc::sctp::association::gauges::Gauges {
        inflight_bytes: inflight,
        pending_bytes: pending,
        ..Default::default()
    };
    assert!(!frame_waits(&machine, &g(cap, 0)), "a frame in flight");
    assert!(!machine.fits(12_500, cap), "the rule before: no room");
    assert!(!frame_waits(&machine, &g(cap, msg)), "one padding message");
    assert!(frame_waits(&machine, &g(cap, msg + 1)), "the stream waits");
    assert!(
        !frame_waits(&machine, &g(cap / 2, 40_000)),
        "SCTP's own window, under the cap"
    );
}

/// R4: a probe's span ends when what the association was offered up to the
/// probe's last step, its padding among it, is acknowledged
/// ([`span_drained`], the exact cumulative count). With fake gauges of a
/// 3 Mbit/s stream whose every byte is acknowledged a least after it was
/// offered, at 80 and at 150 ms, a probe stopped 300 ms in has its span
/// closed within the least and three ticks of its exit. The floor before it,
/// nothing pending and in flight within a frame, never holds beside that
/// stream, whose own pipe is two and a half frames at 80 ms: every span stood
/// to its bound, `SPAN`.
#[test]
fn a_span_ends_when_what_the_probe_wrote_is_acknowledged() {
    use crate::media_train::beside::{BesideStep, Events, Seen};
    use webrtc::sctp::association::delivery::Delivery;
    use webrtc::sctp::association::gauges::Gauges;
    const RATE: u64 = 375_000;
    const BASE: u64 = 9_000_000;
    let frame = RATE / 30;
    let span = SPAN.as_millis() as u64;
    for least_ms in [80_u64, 150] {
        let least = Duration::from_millis(least_ms);
        let mut machine = Beside::new(
            1_200,
            Given {
                rate_bps: RATE * 8,
                least,
                top_bps: 6_000_000,
                delivered: (RATE, Duration::from_secs(1)),
                noise: None,
            },
        );
        let floor = frame.max(machine.message_len() as u64);
        // Bytes offered by the end of each ms, each acknowledged a least on.
        let mut offered = vec![0_u64];
        let acked_at = |offered: &[u64], t: u64| {
            BASE + t.checked_sub(least_ms).map_or(0, |b| offered[b as usize])
        };
        let gauges_at = |offered: &[u64], t: u64, acked: u64| Gauges {
            inflight_bytes: BASE + offered[t as usize] - acked,
            ack_delay_min: (t >= least_ms).then_some(least),
            max_payload: 1_200,
            ..Gauges::default()
        };
        let (warm, stop) = (1_000_u64, 1_300_u64);
        let (mut through, mut exit, mut closed) = (None, 0, None);
        for t in 1_u64..20_000 {
            let mut total = *offered.last().unwrap();
            if t.is_multiple_of(33) {
                total += frame;
            }
            offered.push(total);
            let acked = acked_at(&offered, t);
            if through.is_none() {
                if t >= warm && t.is_multiple_of(2) {
                    let g = gauges_at(&offered, t, acked);
                    let seen = Seen {
                        frame,
                        events: Events {
                            viewer: t >= stop,
                            ..Events::default()
                        },
                    };
                    let d = Delivery {
                        acked_bytes: acked,
                        ..Delivery::default()
                    };
                    match machine.step(Duration::from_millis(t - warm), &d, &g, seen) {
                        BesideStep::Write(n) => *offered.last_mut().unwrap() += n,
                        BesideStep::Stopped(_) => (through, exit) = (machine.written_through(), t),
                    }
                }
                continue;
            }
            let g = gauges_at(&offered, t, acked);
            assert!(
                !span_drained(None, acked, &g, floor),
                "the floor before held {} ms after the exit at {least_ms} ms",
                t - exit
            );
            if closed.is_none() && span_drained(through, acked, &g, floor) {
                closed = Some(t - exit);
            }
            if t - exit >= span {
                break;
            }
        }
        println!("R4 at {least_ms} ms: the span closed {closed:?} ms after the exit");
        assert!(through.is_some(), "the probe stopped at {least_ms} ms");
        assert!(
            closed.is_some_and(|c| c <= least_ms + 3),
            "{closed:?} ms after the exit at {least_ms} ms"
        );
    }
}

/// FR-148 D96: the least of the spans' cells, 60 ms: a span is 50 ms
/// (half the least is under EARLY_SPAN).
const LEAST: Duration = Duration::from_millis(60);

/// FR-148 D96: one span at rest from `from` for each of `overs`, the
/// take at its end reading its least sample that far over [`LEAST`]. Where
/// no span is open, a take at `from` opens the first, and what it reads, 100
/// ms over, counts nothing. A span is open at the end, from the returned
/// instant.
fn rest_spans(r: &mut RestNoise, from: Instant, overs: &[Duration]) -> Instant {
    if r.due().is_none() {
        r.took(from, Some(LEAST + 100 * MS), Some(LEAST));
    }
    let mut at = from;
    for &over in overs {
        at += judged_span(LEAST);
        assert_eq!(r.due(), Some(at), "a take at each span's end");
        r.took(at, Some(LEAST + over), Some(LEAST));
    }
    at
}

/// FR-148 D96: under 16 spans at rest a probe has no N, today's
/// slack, and its line says `none`; the 16th gives one. No span opens before
/// the session's least, and a carrier move forgets them all.
#[test]
fn under_sixteen_spans_at_rest_a_probe_has_no_noise() {
    let mut r = RestNoise::default();
    let t0 = Instant::now();
    r.took(t0, Some(LEAST), None);
    assert_eq!((r.due(), r.spans()), (None, 0), "no least, no span");
    let at = rest_spans(&mut r, t0, &[2 * MS; NOISE_SPANS_MIN - 1]);
    assert_eq!(r.spans(), NOISE_SPANS_MIN - 1);
    assert_eq!(r.noise(LEAST), None);
    assert_eq!(Noise::of(r.noise(LEAST)).to_string(), "none");
    // A span with no sample, a still screen's, is no span.
    r.took(at + judged_span(LEAST), None, Some(LEAST));
    assert_eq!(r.spans(), NOISE_SPANS_MIN - 1);
    rest_spans(&mut r, at + judged_span(LEAST), &[2 * MS]);
    assert_eq!(r.spans(), NOISE_SPANS_MIN);
    assert_eq!(r.noise(LEAST), Some(2 * MS));
    r.carrier(1);
    assert_eq!((r.spans(), r.noise(LEAST), r.due()), (0, None, None));
}

/// FR-148 D96: a probe's samples never feed N. The span
/// open when it starts is cut, and no take comes while it and its drain run:
/// the span's word then holds their least, which the first take after them
/// reads, and that take only opens a span. The next span at rest counts.
#[test]
fn spans_during_a_probe_are_not_counted() {
    let mut r = RestNoise::default();
    let at = rest_spans(&mut r, Instant::now(), &[2 * MS; 20]);
    r.cut();
    assert_eq!(r.due(), None);
    // Two seconds of probe and drain; their least, 0.1 ms over the least.
    let after = at + 10 * MS + Duration::from_secs(2);
    r.took(after, Some(LEAST + MS / 10), Some(LEAST));
    assert_eq!(r.spans(), 20);
    assert_eq!(r.noise(LEAST), Some(2 * MS));
    assert_eq!(r.due(), Some(after + judged_span(LEAST)));
    // A take before a span's end counts nothing either, and opens the next.
    r.took(after + 20 * MS, Some(LEAST), Some(LEAST));
    assert_eq!(r.spans(), 20);
    rest_spans(&mut r, after + 20 * MS, &[3 * MS]);
    assert_eq!(r.spans(), 21);
    assert_eq!(r.noise(LEAST), Some(2 * MS));
}

/// FR-148 D96: N is the median of the last 64 spans at rest, the
/// lower middle one, over the least the probe is given; the oldest span
/// goes out first.
#[test]
fn the_noise_is_the_median_of_the_last_sixty_four_spans_the_oldest_out() {
    let mut r = RestNoise::default();
    let overs: Vec<Duration> = (1..=64).map(|k| k * MS).collect();
    let at = rest_spans(&mut r, Instant::now(), &overs);
    assert_eq!(r.spans(), NOISE_SPANS);
    assert_eq!(r.noise(LEAST), Some(32 * MS));
    rest_spans(&mut r, at, &[100 * MS]);
    assert_eq!(r.spans(), NOISE_SPANS);
    assert_eq!(r.noise(LEAST), Some(33 * MS));
    assert_eq!(r.noise(LEAST - 5 * MS), Some(38 * MS));
}

/// FR-148 D96 — a session's link at rest: its gauges' span word answers a
/// script, a value a take (none past its end), and each take's instant is
/// kept; a take or a peek of the gauges' least is counted, as none comes at
/// rest.
#[derive(Default)]
struct AtRest {
    script: std::sync::Mutex<VecDeque<Option<Duration>>>,
    takes: std::sync::Mutex<Vec<Instant>>,
    reads: std::sync::atomic::AtomicU32,
}

impl AtRest {
    fn takes(&self) -> Vec<Instant> {
        self.takes.lock().unwrap().clone()
    }

    fn reads(&self) -> u32 {
        self.reads.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// [`AtRest`]'s gauges, as the handles carry them.
struct RestMeters(std::sync::Arc<AtRest>);

impl crate::media_probe::Meters for RestMeters {
    fn delivery(&self) -> webrtc::sctp::association::delivery::Delivery {
        Default::default()
    }

    fn acks(&self) -> webrtc::sctp::association::delivery::Acks {
        Default::default()
    }

    fn take(&self) -> webrtc::sctp::association::gauges::Gauges {
        self.0
            .reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Default::default()
    }

    fn peek(&self) -> webrtc::sctp::association::gauges::Gauges {
        self.take()
    }

    fn take_span(&self) -> Option<webrtc::sctp::association::gauges::AckSample> {
        self.0.takes.lock().unwrap().push(Instant::now());
        let delay = self.0.script.lock().unwrap().pop_front().flatten()?;
        Some(webrtc::sctp::association::gauges::AckSample { delay, inflight: 0 })
    }
}

/// A writer that never writes: the link at rest opens no `rc-probe`.
struct NoWrite;

impl ProbeWriter for NoWrite {
    async fn send_within(&self, _: &Bytes, _: Duration) -> Result<(), crate::media_probe::Unsent> {
        Err(crate::media_probe::Unsent::Failed)
    }

    async fn buffered(&self) -> usize {
        0
    }
}

/// [`AtRest`] as the task's link.
struct RestLink(std::sync::Arc<AtRest>);

impl Link for RestLink {
    type Writer = NoWrite;
    type Windows = Lowers;
    type Control = NoWrite;

    fn handles(&self) -> Reach<Handles<Lowers>> {
        Reach::Ready(Handles {
            meters: std::sync::Arc::new(RestMeters(std::sync::Arc::clone(&self.0))),
            pacer: webrtc::sctp::association::pacer::PaceSwitch::default(),
            windows: Lowers {
                answers: std::sync::Mutex::new(vec![Err(RestoreRefusal::Busy)]),
                tries: Default::default(),
            },
        })
    }

    async fn open_probe(&self) -> Result<NoWrite, Unopened> {
        Err(Unopened::Refused)
    }

    fn alive(&self) -> bool {
        true
    }
}

/// FR-148 D96: at rest the task takes the span's word once a span, at
/// its end, and wakes for nothing else but its tick: with the least at 80
/// ms a span is 50 ms, 20 takes a second; at 150 ms, 75 ms, 13.3 (an earlier
/// read woke each 1 ms, 1,000 a second). It never takes the gauges' least,
/// the delivery sampler's, and never peeks. No least, no take. After a
/// probe, the first take opens a span and counts nothing: the probe's
/// samples are in it.
#[tokio::test(start_paused = true)]
async fn at_rest_the_task_takes_the_span_word_once_a_span() {
    for (least, span, in_two_seconds) in [
        (Duration::from_millis(80), 50 * MS, 40),
        (Duration::from_millis(150), 75 * MS, 26),
    ] {
        let at_rest = std::sync::Arc::new(AtRest::default());
        let link = RestLink(std::sync::Arc::clone(&at_rest));
        let token = tokio_util::sync::CancellationToken::new();
        let (life, _guard) = Lifetime::new(&token);
        let mut noise = RestNoise::default();
        rest(&link, &life, &mut noise, None).await.unwrap();
        assert!(at_rest.takes().is_empty(), "{least:?}: no least, no take");
        // Two seconds at rest, eight ticks; each span's least 2 ms over.
        let rest_over = Some(least + 2 * MS);
        *at_rest.script.lock().unwrap() = std::iter::repeat_n(rest_over, 64).collect();
        let t0 = Instant::now();
        for _ in 0..8 {
            rest(&link, &life, &mut noise, Some(least)).await.unwrap();
        }
        let takes = at_rest.takes();
        assert_eq!(
            takes[0], t0,
            "{least:?}: the first take opens a span at once"
        );
        assert!(
            takes.windows(2).all(|w| w[1] - w[0] == span),
            "{least:?}: one take a span: {takes:?}"
        );
        assert_eq!(takes.len(), 1 + in_two_seconds, "{least:?}");
        assert_eq!(noise.spans(), in_two_seconds, "{least:?}");
        assert_eq!(noise.noise(least), Some(2 * MS), "{least:?}");
        assert_eq!(
            at_rest.reads(),
            0,
            "{least:?}: no take or peek of the least"
        );
        // A probe: the span open is cut; two seconds of it and its drain,
        // whose least, 0.1 ms over, the first take after it reads.
        noise.cut();
        tokio::time::advance(Duration::from_secs(2)).await;
        let probe = Some(least + MS / 10);
        *at_rest.script.lock().unwrap() = std::iter::once(probe)
            .chain(std::iter::repeat_n(Some(least + 3 * MS), 64))
            .collect();
        let after = Instant::now();
        rest(&link, &life, &mut noise, Some(least)).await.unwrap();
        let since: Vec<Instant> = at_rest
            .takes()
            .into_iter()
            .filter(|&t| t >= after)
            .collect();
        assert_eq!(since[0], after, "{least:?}");
        assert_eq!(noise.spans(), in_two_seconds + since.len() - 1, "{least:?}");
        assert_eq!(noise.noise(least), Some(2 * MS), "{least:?}");
        assert_eq!(at_rest.reads(), 0, "{least:?}");
    }
}
