// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! The machine beside a stream alone, on readings made up by hand, and on a
//! packet model of a link that it drives tick by tick. These are CI's gates
//! (D44): nothing here waits on a clock.

use std::collections::VecDeque;

use webrtc::sctp::association::gauges::AckSample;
use webrtc::sctp::association::pacer::PaceSwitch;

use super::super::PACKET_OVERHEAD;
use super::*;

const MSG: u64 = 1_200;

/// Where the association's acknowledgement clock stands when a probe starts:
/// the probe counts from it.
const BASE: u64 = 7_000_000;

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// 2 Mbit/s of stream over a least of 60 ms, toward 8 Mbit/s, the stream
/// delivering its rate over the last second: a first target of 312,500 B/s,
/// and a first pipe of a message and F₀ = 70/60 times what it delivered over
/// the least less two messages (D95, R1″), 1,200 + 7/6 × 247,600 × 0.06:
/// 18,532 bytes.
fn given() -> Given {
    Given {
        rate_bps: 2_000_000,
        least: ms(60),
        top_bps: 8_000_000,
        delivered: (250_000, Duration::from_secs(1)),
        noise: None,
    }
}

const FIRST_TARGET: u64 = 312_500;
const FIRST_PIPE: u64 = 18_532;

/// The gauges of an association with `inflight` and `pending` bytes, its
/// windows wide open.
fn gauges(inflight: u64, pending: u64) -> Gauges {
    Gauges {
        max_payload: 1_200,
        cwnd: 1 << 20,
        ssthresh: 1 << 20,
        rwnd: 1 << 20,
        inflight_bytes: inflight,
        pending_bytes: pending,
        ..Gauges::default()
    }
}

/// The gauges with one sample of `delay`, its packet having left with
/// `inflight` in flight (D95, R1‴: the association's pair).
fn sampled(inflight: u64, delay: Duration) -> Gauges {
    Gauges {
        ack_delay_min: Some(delay),
        ack_sample_min: Some(AckSample { delay, inflight }),
        ..gauges(inflight, 0)
    }
}

fn acked(bytes: u64) -> Delivery {
    Delivery {
        acked_bytes: BASE + bytes,
        ..Delivery::default()
    }
}

fn quiet(frame: u64) -> Seen {
    Seen {
        frame,
        events: Events::default(),
    }
}

fn probed(step: BesideStep) -> Probed {
    match step {
        BesideStep::Stopped(p) => *p,
        BesideStep::Write(n) => panic!("still probing ({n} bytes)"),
    }
}

/// A probe after its first step, with `inflight` of the stream's bytes out.
fn started(inflight: u64) -> Beside {
    let mut b = Beside::new(1_200, given());
    assert_eq!(
        b.step(ms(0), &acked(0), &gauges(inflight, 0), quiet(4_000)),
        BesideStep::Write(0)
    );
    b
}

#[test]
fn its_first_target_is_a_quarter_above_the_rate_it_is_given() {
    let b = Beside::new(1_200, given());
    assert_eq!(b.message_len(), 1_200);
    assert_eq!(b.target_bps(), FIRST_TARGET * 8);
    // D95 (R1″): the pipe is what the stream delivered, grown as a sample
    // grows it, not the first target's (21,875 bytes, a quarter above).
    assert_eq!(b.pipe, FIRST_PIPE);
    assert_eq!(start_pipe(given().delivered, ms(60), MSG), FIRST_PIPE);
    assert_eq!(b.judged, None);
    let b = started(0);
    assert_eq!(b.cap(), FIRST_PIPE + 4_000 + 2 * MSG);
    assert_eq!(
        b.pace(),
        Some(Pace {
            share: WHOLE,
            cap: Some(FIRST_PIPE + 4_000 + 2 * MSG)
        })
    );
}

/// Nothing else offered: the padding follows the target, a message as soon
/// as the round's target carries one more, and no further.
#[test]
fn it_tops_the_association_up_to_the_round_s_target() {
    let mut b = started(0);
    let mut written = 0;
    for t in 1..=40 {
        let step = b.step(ms(t), &acked(0), &gauges(written, 0), quiet(4_000));
        let BesideStep::Write(n) = step else {
            panic!("{step:?}")
        };
        written += n;
        assert!(
            written <= bytes_in(FIRST_TARGET, ms(t)),
            "{written} at {t} ms"
        );
    }
    // 12,500 bytes carried in 40 ms: ten whole messages.
    assert_eq!(written, 10 * MSG);
}

#[test]
fn padding_waits_for_an_empty_pending_queue_and_goes_a_message_a_step() {
    let mut b = started(0);
    // 30 ms in, the target has carried six messages and nothing was offered:
    // the meter holds two.
    assert_eq!(
        b.step(ms(30), &acked(0), &gauges(0, 1), quiet(4_000)),
        BesideStep::Write(0),
        "one byte pending holds the padding"
    );
    assert_eq!(
        b.step(ms(31), &acked(0), &gauges(0, 0), quiet(4_000)),
        BesideStep::Write(MSG),
        "an empty queue takes one message, not six"
    );
}

/// D94 P3-2 item 7: the stream's bytes count first; a round they fill writes
/// no padding, and closes and counts all the same.
#[test]
fn a_round_whose_stream_bytes_pass_the_target_writes_no_padding_and_still_counts() {
    // 5,000 bytes of the stream in flight at the start: the round ends when
    // the first byte after them is acknowledged.
    let mut b = started(5_000);
    let mut padding = 0;
    for t in 1..70 {
        // The stream writes 30,000 bytes over the round: 428 kB/s against a
        // target of 312.5 kB/s.
        let stream = 5_000 + 30_000 * t / 70;
        let step = b.step(ms(t), &acked(0), &gauges(stream, 0), quiet(4_000));
        let BesideStep::Write(n) = step else {
            panic!("{step:?}")
        };
        padding += n;
    }
    assert_eq!(padding, 0, "the stream filled the round");
    // The first byte after the start's 5,000 is acknowledged at 70 ms.
    let step = b.step(ms(70), &acked(6_000), &gauges(29_000, 0), quiet(4_000));
    assert!(matches!(step, BesideStep::Write(_)), "{step:?}");
    assert_eq!(b.train.rounds, 1, "the round closed and counted");
    assert_eq!(b.train.best, rate(6_000, ms(70)));
    // A burst lifts nothing: the next target is a quarter above the target.
    assert_eq!(b.target, grow(FIRST_TARGET));
}

/// D94 P3-2 item 3: a quarter a round at most, above what the association
/// offered over the round and the one before it where that is less than the
/// target, and never under the first round's target.
#[test]
fn the_target_grows_a_quarter_a_round_at_most() {
    // The stream offers 243 kB/s, a pending byte holds the padding: the round
    // offers 17,001 bytes in its 70 ms, less than the target.
    let mut b = started(5_000);
    for t in 1..70 {
        let stream = 5_000 + 17_000 * t / 70;
        b.step(ms(t), &acked(0), &gauges(stream, 1), quiet(4_000));
    }
    b.step(ms(70), &acked(6_000), &gauges(16_000, 1), quiet(4_000));
    assert_eq!(b.train.rounds, 1);
    let offered = rate(17_001, ms(70));
    assert!(grow(offered) < FIRST_TARGET, "{offered}");
    assert_eq!(
        b.target, FIRST_TARGET,
        "a quarter above 243 kB/s is under the first target, which holds"
    );
    // A second round that offers 407 kB/s, the target's 312.5 and more: the
    // next is a quarter above the target, 390.6 kB/s, not above the 407.
    for t in 71..140 {
        let stream = 16_000 + 28_000 * (t - 70) / 70;
        b.step(ms(t), &acked(6_000), &gauges(stream, 1), quiet(4_000));
    }
    b.step(ms(140), &acked(23_000), &gauges(27_500, 1), quiet(4_000));
    assert_eq!(b.train.rounds, 2);
    assert_eq!(b.target, grow(FIRST_TARGET));
    // A third round that offers 140 kB/s, so that the second and the third
    // offer 273.6 kB/s together, less than the target: the next is a quarter
    // above that, 342 kB/s, under the target it had.
    for t in 141..210 {
        let stream = 27_500 + 9_800 * (t - 140) / 70;
        b.step(ms(t), &acked(23_000), &gauges(stream, 1), quiet(4_000));
    }
    b.step(ms(210), &acked(51_000), &gauges(9_300, 1), quiet(4_000));
    assert_eq!(b.train.rounds, 3);
    // 22,001 offered at the first round's close, 60,301 now.
    let offered = rate(60_301 - 22_001, ms(140));
    assert_eq!(offered, 273_571);
    assert_eq!(b.target, grow(offered));
    assert!(b.target < grow(FIRST_TARGET));
    // A round with no frame in it, after one with a frame: the two together
    // carry the stream, and the target grows on them.
    let mut b = started(0);
    // The first round: a frame of 50,000 bytes, then nothing.
    b.step(ms(1), &acked(0), &gauges(50_000, 1), quiet(4_000));
    b.step(ms(70), &acked(1_200), &gauges(48_800, 1), quiet(4_000));
    assert_eq!(b.train.rounds, 1);
    assert_eq!(
        b.target,
        grow(FIRST_TARGET),
        "714 kB/s: a quarter above the target"
    );
    // The second: nothing new in its 70 ms.
    b.step(ms(140), &acked(50_001), &gauges(0, 1), quiet(4_000));
    assert_eq!(b.train.rounds, 2);
    // Alone it offered one byte, and the target would fall back to the
    // first; with the round before it, 357 kB/s.
    assert_eq!(b.target, grow(rate(50_002, ms(140))));
    assert!(b.target > grow(FIRST_TARGET));
}

/// D94 P3-2 item 5: padding keeps what is in flight within the pipe, and the
/// cap leaves the frame's room above it, and the acknowledgement clock's
/// grain of two messages.
#[test]
fn padding_leaves_room_under_the_cap_for_the_next_frame() {
    let mut b = started(0);
    // 80 ms in, the target carries far more than the pipe.
    assert_eq!(
        b.step(
            ms(80),
            &acked(0),
            &gauges(FIRST_PIPE - MSG + 1, 0),
            quiet(16_000)
        ),
        BesideStep::Write(0),
        "a message more would pass the pipe"
    );
    assert_eq!(b.cap(), FIRST_PIPE + 16_000 + 2 * MSG);
    assert!(b.fits(16_000, FIRST_PIPE + 2 * MSG));
    assert!(!b.fits(16_001, FIRST_PIPE + 2 * MSG));
    let mut b = started(0);
    assert_eq!(
        b.step(
            ms(80),
            &acked(0),
            &gauges(FIRST_PIPE - MSG, 0),
            quiet(16_000)
        ),
        BesideStep::Write(MSG)
    );
}

/// Feeds `b` SACKs of two messages from `from` on, one every `every` ms, each
/// with the delay `delay`, until it stops or `upto` ms; answers the stop.
fn sack_until(
    b: &mut Beside,
    from: (u64, u64),
    every: u64,
    upto: u64,
    delay: Duration,
) -> Option<Probed> {
    let (mut t, mut a) = from;
    while t < upto {
        t += every;
        a += 2 * MSG;
        if let BesideStep::Stopped(p) =
            b.step(ms(t), &acked(a), &sampled(20_000, delay), quiet(4_000))
        {
            return Some(*p);
        }
    }
    None
}

/// D94 P3-2 item 4: the first round is judged against the session's least,
/// which the probe never saw itself.
#[test]
fn rounds_are_judged_against_the_session_s_least_from_the_first() {
    // Every sample 25 ms above the session's 60 ms.
    let mut b = started(20_000);
    let p = sack_until(&mut b, (0, 0), 10, 400, ms(85)).expect("a stop");
    assert_eq!(p.ended, Ended::Stop(Stop::Delay));
    assert!(!p.floor_only);
    assert_eq!(p.least, ms(60));
    assert_eq!(p.queue, Some(ms(25)));
    assert!(p.low_bps > 0);
    // The same samples at the least never stop it on delay.
    let mut b = started(20_000);
    let p = sack_until(&mut b, (0, 0), 10, 400, ms(60));
    assert!(
        p.as_ref()
            .is_none_or(|p| p.ended != Ended::Stop(Stop::Delay)),
        "{p:?}"
    );
}

#[test]
fn a_sample_under_the_given_least_lowers_it() {
    let mut b = started(20_000);
    b.step(
        ms(10),
        &acked(2 * MSG),
        &sampled(20_000, ms(48)),
        quiet(4_000),
    );
    let p = probed(b.step(
        ms(11),
        &acked(2 * MSG),
        &gauges(20_000, 0),
        Seen {
            frame: 4_000,
            events: Events {
                channel: true,
                ..Events::default()
            },
        },
    ));
    assert_eq!(p.least, ms(48));
}

/// D94 P3-2 item 8: each event stops the probe at the step that is told of
/// it, writes nothing, and its reading is a floor; a carrier move voids it.
#[test]
fn each_event_stops_it_at_its_next_step() {
    let events = [
        (
            Events {
                viewer: true,
                ..Events::default()
            },
            Event::Viewer,
        ),
        (
            Events {
                carrier: true,
                ..Events::default()
            },
            Event::Carrier,
        ),
        (
            Events {
                key_frame: true,
                ..Events::default()
            },
            Event::KeyFrame,
        ),
        (
            Events {
                no_room: true,
                ..Events::default()
            },
            Event::NoRoom,
        ),
        (
            Events {
                channel: true,
                ..Events::default()
            },
            Event::Channel,
        ),
    ];
    for (seen, event) in events {
        let mut b = started(0);
        // Steps that write padding, then the event.
        for t in 1..=20 {
            b.step(ms(t), &acked(0), &gauges(0, 0), quiet(4_000));
        }
        // The event's step carries samples that stand: the event wins.
        let p = probed(b.step(
            ms(21),
            &acked(4 * MSG),
            &sampled(0, ms(200)),
            Seen {
                frame: 4_000,
                events: seen,
            },
        ));
        assert_eq!(p.ended, Ended::Event(event), "{event:?}");
        assert!(p.floor_only, "{event:?}");
        assert_eq!(p.void, event == Event::Carrier, "{event:?}");
        assert_eq!(p.high_bps, None, "{event:?}");
        assert_eq!(
            p.queue, None,
            "{event:?}: the event's samples are no reading"
        );
        assert_eq!(b.pace(), None, "{event:?}: the pacer's pace ends with it");
        assert_eq!(
            b.step(ms(22), &acked(0), &gauges(0, 0), quiet(4_000)),
            BesideStep::Stopped(Box::new(p)),
            "{event:?}: a stopped probe answers its reading again"
        );
    }
    // An event at the very first step stops it there.
    let mut b = Beside::new(1_200, given());
    let p = probed(b.step(
        ms(0),
        &acked(0),
        &gauges(0, 0),
        Seen {
            frame: 4_000,
            events: Events {
                key_frame: true,
                ..Events::default()
            },
        },
    ));
    assert_eq!(p.ended, Ended::Event(Event::KeyFrame));
}

#[test]
fn a_carrier_move_is_named_first_whatever_else_was_seen() {
    let all = Events {
        viewer: true,
        carrier: true,
        key_frame: true,
        no_room: true,
        channel: true,
    };
    assert_eq!(all.first(), Some(Event::Carrier));
    assert_eq!(
        Events {
            carrier: false,
            ..all
        }
        .first(),
        Some(Event::Channel)
    );
    assert_eq!(Events::default().first(), None);
}

#[test]
fn only_its_own_losses_count() {
    let mut b = Beside::new(1_200, given());
    let before = Gauges {
        fast_retransmits: 5,
        t3_expiries: 2,
        ..gauges(4_000, 0)
    };
    b.step(ms(0), &acked(0), &before, quiet(4_000));
    assert!(matches!(
        b.step(ms(1), &acked(0), &before, quiet(4_000)),
        BesideStep::Write(_)
    ));
    let p = probed(b.step(
        ms(2),
        &acked(0),
        &Gauges {
            t3_expiries: 3,
            ..before
        },
        quiet(4_000),
    ));
    assert_eq!((p.ended, p.floor_only), (Ended::Stop(Stop::Loss), false));
    assert_eq!((p.fast_retransmits, p.t3_expiries), (0, 1));
}

#[test]
fn nothing_acknowledged_for_a_delayed_ack_and_two_round_trips_is_a_stall() {
    // 2 x (200 + 60) ms, counted from the start: nothing came since.
    let mut b = started(8_000);
    assert!(matches!(
        b.step(ms(520), &acked(0), &gauges(8_000, 0), quiet(4_000)),
        BesideStep::Write(_)
    ));
    let p = probed(b.step(ms(521), &acked(0), &gauges(8_000, 0), quiet(4_000)));
    assert_eq!((p.ended, p.floor_only), (Ended::Stop(Stop::Stall), true));
}

#[test]
fn the_deadline_ends_it_with_a_floor() {
    let mut b = started(8_000);
    // A lone packet's SACK every 10 ms: never a sample, never a stall; a
    // pending byte holds the padding, so the budget is never spent.
    let mut t = 0;
    let p = loop {
        t += 10;
        if let BesideStep::Stopped(p) =
            b.step(ms(t), &acked(t / 10 * MSG), &gauges(8_000, 1), quiet(4_000))
        {
            break *p;
        }
    };
    assert_eq!(p.padding_bytes, 0);
    assert_eq!((p.ended, p.floor_only), (Ended::Stop(Stop::Deadline), true));
    assert!(p.duration < DEADLINE, "{:?}", p.duration);
    assert!(p.duration + DEADLINE_LEAD >= DEADLINE, "{:?}", p.duration);
}

/// The per-probe budget (P3's design §2.1, R2): each planned pipe's surplus
/// over the stream's own pipe until it is judged, F a judgement, up to the
/// top, and the last pipe's two full judgements; at most D38's.
#[test]
fn the_padding_budget_is_each_pipe_s_surplus_until_it_is_judged() {
    let second = Duration::from_secs(1);
    // A top under the start: the start's pipe (D95, R1″, as `Beside::new`
    // starts it), a message and STANDING above the stream's own less two
    // messages' share, 3,532 bytes, judged once and full twice.
    let start = start_pipe((250_000, second), ms(60), PLAN_MESSAGE);
    let surplus = start - bytes_in(250_000, ms(60));
    assert_eq!(surplus, 3_532);
    assert_eq!(padding_budget((250_000, second), 0, ms(60)), 3 * surplus);
    // D95 item 7: at 0.4 Mbit/s a message's serialisation at the rate the
    // start's pipe delivers, 22 ms, passes STANDING; F is under 1 and the
    // plan is the start's pipe alone, 3,228 bytes.
    let start = start_pipe((50_000, second), ms(250), PLAN_MESSAGE);
    assert_eq!(
        padding_budget((50_000, second), 100_000, ms(250)),
        3 * (start - bytes_in(50_000, ms(250)))
    );
    // The harness's relay, its stream delivering 3 Mbit/s over the last
    // second, toward 6 Mbit/s: at 80 ms a start of 36.2 kB and nine pipes,
    // 269.9 kB; at 150 ms, 62.3 kB and sixteen, D38's budget. The start
    // from the held rate (W-207's, 3.696 Mbit/s) planned six and ten, 203.2
    // and 404.8 kB: the start lower, the growth to the top longer.
    let b = padding_budget((375_000, second), 750_000, ms(84));
    assert!((269_000..271_000).contains(&b), "{b}");
    assert_eq!(padding_budget((375_000, second), 750_000, ms(154)), BUDGET);
    // R2's case, a fresh high edge 1.22 times the held rate: at 80 ms six
    // pipes, 128.9 kB, where a quarter a round planned one round, 10.8 kB;
    // at 150 ms ten, 270.0 kB.
    let b = padding_budget((375_000, second), 563_640, ms(84));
    assert!((128_000..130_000).contains(&b), "{b}");
    let b = padding_budget((375_000, second), 563_640, ms(154));
    assert!((269_000..271_000).contains(&b), "{b}");
    // Never more than D38's budget.
    assert_eq!(
        padding_budget((6_250_000, second), u64::MAX, ms(250)),
        BUDGET
    );
}

#[test]
fn a_spent_padding_budget_ends_it_with_a_floor() {
    // A top at the stream's rate: the start's pipe, its 3,532 bytes over the
    // stream's own 15,000 judged once and full twice: 10,596 bytes, eight
    // messages.
    let mut b = Beside::new(
        1_200,
        Given {
            top_bps: 2_000_000,
            ..given()
        },
    );
    assert_eq!(b.budget(), 10_596);
    b.step(ms(0), &acked(0), &gauges(0, 0), quiet(4_000));
    let mut written = 0;
    let mut t = 0;
    let p = loop {
        t += 1;
        match b.step(ms(t), &acked(0), &gauges(written, 0), quiet(4_000)) {
            BesideStep::Write(n) => written += n,
            BesideStep::Stopped(p) => break *p,
        }
    };
    assert_eq!((p.ended, p.floor_only), (Ended::Stop(Stop::Budget), true));
    assert_eq!(p.padding_bytes, 8 * MSG);
    assert_eq!(p.wire_bytes, 8 * (MSG + PACKET_OVERHEAD));
}

/// What the association's windows do, as `WindowHandle::try_lower` writes
/// them: in fast recovery for `recovering` more tries, then the lowering.
struct Assoc {
    cwnd: u32,
    inflight: u32,
    mtu: u32,
    recovering: u32,
    busy: u32,
}

impl Assoc {
    fn try_lower(&mut self, to: &Windows) -> Result<Lowered, RestoreRefusal> {
        if self.busy > 0 {
            self.busy -= 1;
            return Err(RestoreRefusal::Busy);
        }
        if self.recovering > 0 {
            self.recovering -= 1;
            return Err(RestoreRefusal::FastRecovery);
        }
        let before = self.cwnd;
        let after = before.min(to.cwnd.max(self.inflight).max(self.mtu));
        self.cwnd = after;
        Ok(Lowered { before, after })
    }
}

fn snapshot(cwnd: u32) -> Windows {
    Windows {
        cwnd,
        ssthresh: 1 << 20,
        partial_bytes_acked: 0,
    }
}

#[test]
fn the_exit_lowers_the_window_then_turns_the_pacer_off() {
    let switch = PaceSwitch::default();
    let mut exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    assert!(switch.is_on() && exit.is_pacing());
    let mut a = Assoc {
        cwnd: 120_000,
        inflight: 18_000,
        mtu: 1_228,
        recovering: 0,
        busy: 0,
    };
    let mut on_at_lowering = None;
    let e = exit
        .step(ms(0), |to| {
            on_at_lowering = Some(switch.is_on());
            a.try_lower(to)
        })
        .expect("done at once");
    assert_eq!(
        on_at_lowering,
        Some(true),
        "the window first, then the pacer"
    );
    assert!(!switch.is_on() && !exit.is_pacing());
    assert_eq!(
        e.lowered,
        Some(Lowered {
            before: 120_000,
            after: 30_000
        })
    );
    assert_eq!((e.refused, e.busy, e.recovery), (None, 0, 0));
    assert_eq!(exit.step(ms(5), |_| unreachable!()), Some(e));
}

#[test]
fn the_exit_never_raises_the_window_nor_goes_under_what_is_in_flight() {
    for (cwnd, inflight, to, after) in [
        // Under the snapshot already: left where it is.
        (12_000, 4_000, 30_000, 12_000),
        // In flight above the snapshot: lowered to what is in flight.
        (120_000, 45_000, 30_000, 45_000),
        // Never under one MTU.
        (120_000, 0, 600, 1_228),
    ] {
        let switch = PaceSwitch::default();
        let mut exit = Exit::new(snapshot(to), Pacing::on(switch.clone()));
        let mut a = Assoc {
            cwnd,
            inflight,
            mtu: 1_228,
            recovering: 0,
            busy: 0,
        };
        let e = exit.step(ms(0), |to| a.try_lower(to)).unwrap();
        let l = e.lowered.unwrap();
        assert_eq!((l.before, l.after), (cwnd, after));
        assert!(l.after <= l.before);
        assert!(!switch.is_on());
    }
}

/// D94 E2: SCTP refuses the lowering in fast recovery. The pacer goes off at
/// once, the lowering is tried again each step, and the first step after
/// recovery ends writes it.
#[test]
fn an_exit_in_fast_recovery_lowers_the_window_once_recovery_ends() {
    let switch = PaceSwitch::default();
    let mut exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    // Recovery cut the window to half, 60 kB, and lasts three more tries.
    let mut a = Assoc {
        cwnd: 60_000,
        inflight: 20_000,
        mtu: 1_228,
        recovering: 3,
        busy: 0,
    };
    assert_eq!(exit.step(ms(0), |to| a.try_lower(to)), None);
    assert!(!switch.is_on(), "off at the first refusal");
    assert_eq!(a.cwnd, 60_000, "recovery owns the window");
    assert_eq!(exit.step(ms(1), |to| a.try_lower(to)), None);
    assert_eq!(exit.step(ms(2), |to| a.try_lower(to)), None);
    let e = exit
        .step(ms(3), |to| a.try_lower(to))
        .expect("recovery ended");
    assert_eq!(
        e.lowered,
        Some(Lowered {
            before: 60_000,
            after: 30_000
        })
    );
    assert_eq!(a.cwnd, 30_000);
    assert_eq!((e.recovery, e.busy, e.refused), (3, 0, None));
    assert_eq!((e.paced_off, e.took), (ms(0), ms(3)));
}

#[test]
fn an_exit_whose_recovery_never_ends_gives_up_at_its_bound_with_the_pacer_off() {
    let switch = PaceSwitch::default();
    let mut exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    let mut a = Assoc {
        cwnd: 60_000,
        inflight: 20_000,
        mtu: 1_228,
        recovering: u32::MAX,
        busy: 0,
    };
    let mut t = 0;
    let e = loop {
        if let Some(e) = exit.step(ms(t), |to| a.try_lower(to)) {
            break e;
        }
        t += 1;
    };
    assert_eq!(ms(t), RECOVERY_WAIT);
    assert_eq!(
        (e.lowered, e.refused),
        (None, Some(RestoreRefusal::FastRecovery))
    );
    assert!(!switch.is_on());
}

#[test]
fn a_held_lock_is_tried_again_and_the_pacer_waits_for_it_only_so_long() {
    let switch = PaceSwitch::default();
    let mut exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    let mut a = Assoc {
        cwnd: 90_000,
        inflight: 20_000,
        mtu: 1_228,
        recovering: 0,
        busy: 2,
    };
    assert_eq!(exit.step(ms(0), |to| a.try_lower(to)), None);
    assert!(switch.is_on(), "a held lock is waited for");
    assert_eq!(exit.step(ms(1), |to| a.try_lower(to)), None);
    let e = exit.step(ms(2), |to| a.try_lower(to)).unwrap();
    assert_eq!(e.busy, 2);
    assert_eq!(e.lowered.map(|l| l.after), Some(30_000));
    assert!(!switch.is_on());
    // A lock held past the wait: the pacer goes off, the lowering still
    // tried.
    let switch = PaceSwitch::default();
    let mut exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    let mut a = Assoc { busy: 50, ..a };
    for t in 0..LOCK_WAIT.as_millis() as u64 {
        assert_eq!(exit.step(ms(t), |to| a.try_lower(to)), None);
        assert!(switch.is_on());
    }
    assert_eq!(exit.step(LOCK_WAIT, |to| a.try_lower(to)), None);
    assert!(!switch.is_on(), "off once the wait is out");
}

#[test]
fn an_exit_on_a_gone_association_ends_at_once_with_the_pacer_off() {
    let switch = PaceSwitch::default();
    let mut exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    let e = exit
        .step(ms(0), |_| Err(RestoreRefusal::Gone))
        .expect("nothing to wait for");
    assert_eq!((e.lowered, e.refused), (None, Some(RestoreRefusal::Gone)));
    assert!(!switch.is_on());
}

#[test]
fn a_dropped_exit_turns_the_pacer_off() {
    let switch = PaceSwitch::default();
    let exit = Exit::new(snapshot(30_000), Pacing::on(switch.clone()));
    assert!(switch.is_on());
    drop(exit);
    assert!(!switch.is_on());
}

/// The packet model: the association sends what the in-flight cap lets out
/// at once, in the order it was written (no congestion window, and no pacer
/// tokens unless a cell gives the link a `hold`: the probe's rules do not
/// read them); a bottleneck of `bps` (wire bits a second) serialises each
/// packet, the payload and SCTP's 28 bytes, after the one before, and drops
/// at its tail a packet that would wait more than `queue`; each way takes
/// `one_way`; the viewer acknowledges every second packet at once and a lone
/// one after [`DELAYED_ACK`], each SACK carrying the sample of the newest
/// packet it acknowledges, its delay and what it left with in flight, as the
/// association's gauges pair them (D95, R1‴); a packet lost is reported as a
/// fast retransmission by the first arrival after it.
mod model {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    pub(super) struct Packet {
        pub(super) at: Duration,
        pub(super) len: u64,
        pub(super) wait: Duration,
        pub(super) arrives: Option<Duration>,
        pub(super) padding: bool,
        /// The bytes in flight once it left, its own among them: what the
        /// association records where it stamps the chunk's send.
        pub(super) left_with: u64,
    }

    #[derive(Debug, Clone, Copy)]
    enum Back {
        Sack {
            at: Duration,
            bytes: u64,
            delay: Duration,
            left_with: u64,
        },
        Loss {
            at: Duration,
        },
    }

    impl Back {
        fn at(&self) -> Duration {
            match *self {
                Back::Sack { at, .. } | Back::Loss { at } => at,
            }
        }
    }

    /// FR-148 D98 — the acknowledgement clock stops for `len` from `from`, on
    /// the link's time: a SACK due at the agent in it reaches the agent at
    /// its end, the first, and [`STALL_GAP`] after it, the rest, as the
    /// harness's host stall hands them (`shaped_link::HostStall`), and what
    /// comes after them waits behind them. With `receiver`, what reaches the
    /// viewer in it waits for its end too, so the viewer acknowledges it one
    /// way later: the receiver's tail. The bottleneck goes on.
    #[derive(Debug, Clone, Copy)]
    pub(super) struct Stall {
        pub(super) from: Duration,
        pub(super) len: Duration,
        pub(super) receiver: bool,
    }

    /// How long after the first SACK a [`Stall`] held the others reach the
    /// agent.
    const STALL_GAP: Duration = Duration::from_millis(5);

    pub(super) struct Link {
        bps: u64,
        one_way: Duration,
        queue: Duration,
        /// The pacer's tokens, as a cell gives them: a padding message at the
        /// head of the pending queue leaves this long after its write at the
        /// earliest, and what was written after it waits behind it.
        hold: Duration,
        /// The link's time, as `advance` last brought it.
        now: Duration,
        /// Written, not yet sent: each message's bytes, whether it is
        /// padding, and when it was written.
        pending: VecDeque<(u64, bool, Duration)>,
        /// The last [`Link::send`] stopped at the cap: what waits, waits on it.
        capped: bool,
        pub(super) log: Vec<Packet>,
        next_free: Duration,
        sent: u64,
        acked: u64,
        /// The next packet the viewer has not had.
        rx: usize,
        /// The packet the viewer holds unacknowledged, and since when.
        lone: Option<(Duration, Packet)>,
        /// A packet was lost since the viewer's last arrival.
        gap: bool,
        back: VecDeque<Back>,
        fast_retransmits: u64,
        delay_min: Option<Duration>,
        /// The least delay's sample since the last read, whole (D95, R1‴).
        sample_min: Option<AckSample>,
        /// FR-148 D98 — the stall, if any ([`Stall`]); the SACKs it held so
        /// far; and when the last SACK reached the agent.
        stall: Option<Stall>,
        held: u32,
        released: Duration,
    }

    impl Link {
        pub(super) fn new(bps: u64, one_way: Duration, queue: Duration) -> Self {
            Self {
                bps,
                one_way,
                queue,
                hold: Duration::ZERO,
                now: Duration::ZERO,
                pending: VecDeque::new(),
                capped: false,
                log: Vec::new(),
                next_free: Duration::ZERO,
                sent: 0,
                acked: 0,
                rx: 0,
                lone: None,
                gap: false,
                back: VecDeque::new(),
                fast_retransmits: 0,
                delay_min: None,
                sample_min: None,
                stall: None,
                held: 0,
                released: Duration::ZERO,
            }
        }

        /// The link with the pacer's tokens holding each padding message
        /// `hold` after its write ([`Link::hold`]).
        pub(super) fn held(self, hold: Duration) -> Self {
            Self { hold, ..self }
        }

        /// FR-148 D98 — the acknowledgement clock stops as `stall` says
        /// ([`Stall`]).
        pub(super) fn stall(&mut self, stall: Stall) {
            self.stall = Some(stall);
        }

        /// When an arrival due at the viewer at `t` reaches it.
        fn viewer_at(&self, t: Duration) -> Duration {
            match self.stall {
                Some(s) if s.receiver && t >= s.from && t < s.from + s.len => s.from + s.len,
                _ => t,
            }
        }

        /// When a SACK due at the agent at `t` reaches it, behind the one
        /// before it, and whether the stall held it.
        fn agent_at(&self, t: Duration) -> (Duration, bool) {
            let (due, held) = match self.stall {
                Some(s) if t >= s.from && t < s.from + s.len => {
                    let end = s.from + s.len;
                    (if self.held == 0 { end } else { end + STALL_GAP }, true)
                }
                _ => (t, false),
            };
            (due.max(self.released), held)
        }

        pub(super) fn write(&mut self, bytes: u64, padding: bool) {
            let mut left = bytes;
            while left > 0 {
                let len = left.min(MSG);
                self.pending.push_back((len, padding, self.now));
                left -= len;
            }
        }

        pub(super) fn pending_bytes(&self) -> u64 {
            self.pending.iter().map(|&(len, _, _)| len).sum()
        }

        /// Whether a frame's bytes wait in the pending queue on the cap, the
        /// writer's `Beside::fits`: bytes behind a padding message the
        /// pacer's tokens hold wait on the tokens, not on the cap.
        pub(super) fn frame_waits(&self) -> bool {
            self.capped && self.pending.iter().any(|&(_, padding, _)| !padding)
        }

        fn inflight(&self) -> u64 {
            self.sent - self.acked
        }

        /// Sends what the cap, and the pacer's tokens where the link holds
        /// padding, let out at `now`.
        pub(super) fn send(&mut self, now: Duration, cap: Option<u64>) {
            self.capped = false;
            while let Some(&(len, padding, written)) = self.pending.front() {
                if cap.is_some_and(|c| self.inflight() >= c) {
                    self.capped = true;
                    break;
                }
                if padding && now < written + self.hold {
                    break;
                }
                self.pending.pop_front();
                let wire_ns = (len + PACKET_OVERHEAD) * 8_000_000_000 / self.bps;
                let start = self.next_free.max(now);
                let wait = start - now;
                let arrives = if wait > self.queue {
                    None
                } else {
                    self.next_free = start + Duration::from_nanos(wire_ns);
                    Some(self.next_free + self.one_way)
                };
                self.sent += len;
                self.log.push(Packet {
                    at: now,
                    len,
                    wait,
                    arrives,
                    padding,
                    left_with: self.inflight(),
                });
            }
        }

        /// Everything that happened by `now`: the viewer's arrivals and
        /// SACKs, in time order, and what reached the agent.
        pub(super) fn advance(&mut self, now: Duration) {
            self.now = now;
            loop {
                let next = self.log.get(self.rx).map(|p| p.arrives);
                if let Some(None) = next {
                    self.gap = true;
                    self.rx += 1;
                    continue;
                }
                let arrival = next
                    .flatten()
                    .map(|t| self.viewer_at(t))
                    .filter(|&t| t <= now);
                let timer = self
                    .lone
                    .map(|(since, _)| since + DELAYED_ACK)
                    .filter(|&t| t <= now);
                match (arrival, timer) {
                    (Some(a), Some(d)) if d < a => self.fire(d),
                    (Some(a), _) => self.arrive(a),
                    (None, Some(d)) => self.fire(d),
                    (None, None) => break,
                }
            }
            while let Some(&b) = self.back.front() {
                let (due, held) = self.agent_at(b.at());
                if due > now {
                    break;
                }
                self.back.pop_front();
                self.held += u32::from(held);
                self.released = due;
                match b {
                    Back::Sack {
                        at,
                        bytes,
                        delay,
                        left_with,
                    } => {
                        // A SACK the stall held stood the longer.
                        let delay = delay + (due - at);
                        self.acked += bytes;
                        self.delay_min = Some(self.delay_min.map_or(delay, |d| d.min(delay)));
                        // The gauges' order: the least delay, and of two
                        // equal ones the less in flight.
                        let sample = AckSample {
                            delay,
                            inflight: left_with,
                        };
                        self.sample_min = Some(self.sample_min.map_or(sample, |s| {
                            if (sample.delay, sample.inflight) < (s.delay, s.inflight) {
                                sample
                            } else {
                                s
                            }
                        }));
                    }
                    Back::Loss { .. } => self.fast_retransmits += 1,
                }
            }
        }

        fn arrive(&mut self, t: Duration) {
            let p = self.log[self.rx];
            self.rx += 1;
            let back = t + self.one_way;
            if std::mem::take(&mut self.gap) {
                self.back.push_back(Back::Loss { at: back });
            }
            match self.lone.take() {
                Some((_, first)) => self.back.push_back(Back::Sack {
                    at: back,
                    bytes: first.len + p.len,
                    delay: back - p.at,
                    left_with: p.left_with,
                }),
                None => self.lone = Some((t, p)),
            }
        }

        fn fire(&mut self, d: Duration) {
            if let Some((_, p)) = self.lone.take() {
                let back = d + self.one_way;
                self.back.push_back(Back::Sack {
                    at: back,
                    bytes: p.len,
                    delay: back - p.at,
                    left_with: p.left_with,
                });
            }
        }

        /// The gauges as the probe reads them: the least delay since the
        /// last read is taken, and its sample with it.
        pub(super) fn gauges(&mut self) -> Gauges {
            Gauges {
                fast_retransmits: self.fast_retransmits,
                ack_delay_min: self.delay_min.take(),
                ack_sample_min: self.sample_min.take(),
                ..gauges(self.inflight(), self.pending_bytes())
            }
        }

        pub(super) fn delivery(&self) -> Delivery {
            acked(self.acked)
        }
    }
}

/// One model cell: the link, and the stream beside the probe.
#[derive(Debug, Clone, Copy)]
struct Shape {
    /// The bottleneck, wire bits a second.
    bps: u64,
    rtt: Duration,
    queue: Duration,
    /// The stream: payload bits a second, in frames of whole messages.
    stream_bps: u64,
    fps: u64,
    /// The want's top, payload bits a second.
    top_bps: u64,
    /// An event the writer sees at this time into the probe.
    event_at: Option<(Duration, Events)>,
    /// The writer's step, ms: the probe task's 1 ms tick, which a Windows
    /// host stretches to about 2.3 ms.
    tick: u64,
    /// The pacer's tokens: each padding message leaves this long after its
    /// write at the earliest ([`model::Link::held`]); zero is none.
    hold: Duration,
    /// FR-148 D97 (R14) — the path's noise the probe is given, N
    /// ([`Given::noise`]); `None` is none, as the line's `noise=none`.
    noise: Option<Duration>,
    /// FR-148 D98 — a stall of the acknowledgement clock in the probe
    /// ([`GapAt`]); `None` is none.
    gap: Option<GapAt>,
}

/// FR-148 D98 — where a model cell's acknowledgement clock stops: at the
/// writer's first step once `rounds` rounds have closed, for as long as the
/// link takes to carry the pipe then, so the stall holds about a pipe's
/// worth of SACKs ([`model::Stall`]). With `receiver`, what reaches the
/// viewer waits as well; with `writer`, the writer stands too, no step, no
/// frame and no send, as the harness's whole process stood still.
#[derive(Debug, Clone, Copy)]
struct GapAt {
    rounds: u32,
    receiver: bool,
    writer: bool,
}

/// FR-148 D98 — the stall a cell's [`GapAt`] made: when it began, into the
/// probe; how long it held; and the pipe, the rounds closed and the path's
/// shown delivery then ([`Beside::slack`]).
#[derive(Debug, Clone, Copy)]
struct Stalled {
    from: Duration,
    len: Duration,
    pipe: u64,
    rounds: u32,
    shown: u64,
}

impl Shape {
    /// A grid cell: a queue no probe fills, the stream at half the link, and a
    /// top at twice it.
    fn grid(bps: u64, rtt_ms: u64) -> Self {
        let payload = payload_bps(bps);
        Self {
            bps,
            rtt: ms(rtt_ms),
            queue: Duration::from_secs(1),
            stream_bps: payload / 2,
            fps: if bps < 1_000_000 { 10 } else { 30 },
            top_bps: 2 * payload,
            event_at: None,
            tick: 1,
            hold: Duration::ZERO,
            noise: None,
            gap: None,
        }
    }

    fn name(&self) -> String {
        format!(
            "{}/{}/q{} stream {} step {} ms",
            self.bps as f64 / 1e6,
            self.rtt.as_millis(),
            self.queue.as_millis(),
            self.stream_bps as f64 / 1e6,
            self.tick
        )
    }
}

/// The link's payload rate, bits a second (D42).
fn payload_bps(bps: u64) -> u64 {
    bps * MSG / (MSG + PACKET_OVERHEAD)
}

/// One closed round as the probe kept it: its target, what the association
/// offered in it, and how long it ran; FR-148 D97 (R14): its delivery, the
/// pipe at its close, and the full-pipe rule's stalls and full judgements
/// then.
#[derive(Debug, Clone, Copy)]
struct Kept {
    target: u64,
    offered: u64,
    span: Duration,
    delivered: u64,
    pipe: u64,
    stalled: u32,
    fulls: u32,
}

#[derive(Debug)]
struct Outcome {
    given: Given,
    budget: u64,
    probed: Probed,
    /// The queue that stood: the most, over the probe, of the least wait of
    /// the packets sent in any span of max(the least, 50 ms, a frame
    /// interval). Beside a stream a queue stands when it outlasts a frame
    /// interval: a frame's own packets queue behind one another (at 0.4
    /// Mbit/s a frame of 2.4 kB is 50 ms of wire), and that queue drains
    /// before the next frame on a link the stream alone does not fill, with
    /// a probe beside it or without.
    standing: Duration,
    /// The longest any packet waited during the probe, and any of the
    /// stream's; and any packet in the last second before it, the stream's
    /// alone.
    peak: Duration,
    stream_peak: Duration,
    alone_peak: Duration,
    rounds: Vec<Kept>,
    /// Frames the cap held in the pending queue during the probe.
    frames_held: u32,
    /// FR-148 D98 — the stall the cell's [`GapAt`] made, if it came before
    /// the stop; the most the pipe stood over what the link carries over the
    /// given least, STANDING and a packet's serialisation, bytes (0 is
    /// never); and the writer's steps that took acknowledgements, into the
    /// probe.
    stalled: Option<Stalled>,
    over_link: u64,
    acks: Vec<Duration>,
}

/// The stream alone for 3 s, then the probe beside it until it stops.
fn run(shape: &Shape) -> Outcome {
    const WARM: u64 = 3_000;
    let mut link = model::Link::new(shape.bps, shape.rtt / 2, shape.queue).held(shape.hold);
    let frame = frame_of(shape);
    let every = 1_000 / shape.fps;
    let mut least: Option<Duration> = None;
    let mut acked_at_2s = 0;
    for t in 0..WARM {
        link.advance(ms(t));
        if t.is_multiple_of(every) {
            link.write(frame, false);
        }
        link.send(ms(t), None);
        if let Some(d) = link.gauges().ack_delay_min {
            least = Some(least.map_or(d, |l| l.min(d)));
        }
        if t == 2_000 {
            acked_at_2s = link.delivery().acked_bytes;
        }
    }
    let delivered = link.delivery().acked_bytes - acked_at_2s;
    let given = Given {
        rate_bps: delivered * 8,
        least: least.expect("the stream's samples"),
        top_bps: shape.top_bps,
        delivered: (delivered, Duration::from_secs(1)),
        noise: shape.noise,
    };
    let mut b = Beside::new(1_200, given);
    let budget = b.budget();
    let (mut rounds, mut no_room, mut frames_held) = (Vec::new(), false, 0);
    let first_packet = link.log.len();
    let alone_peak = link.log[..first_packet]
        .iter()
        .filter(|p| p.at >= ms(WARM - 1_000))
        .map(|p| p.wait)
        .max()
        .unwrap_or_default();
    let room = bytes_in(
        payload_bps(shape.bps) / 8,
        given.least + STANDING + packet_time(shape),
    );
    let (mut stalled, mut over_link, mut acks) = (None::<Stalled>, 0, Vec::new());
    let mut last_acked = link.delivery().acked_bytes;
    let mut t = WARM;
    let probed = loop {
        link.advance(ms(t));
        // FR-148 D98: where the cell's writer stands in its stall, nothing
        // of the agent's runs: no step, no frame and no send.
        let into = ms(t - WARM);
        let stood = shape.gap.is_some_and(|g| g.writer)
            && stalled.is_some_and(|s| into >= s.from && into < s.from + s.len);
        // The writer steps the machine every `tick`; the link and the
        // stream go on every millisecond.
        if !stood && (t - WARM).is_multiple_of(shape.tick) {
            if let Some(gap) = shape.gap
                && stalled.is_none()
                && b.train.rounds >= gap.rounds
            {
                let len = time_of(b.pipe, payload_bps(shape.bps) / 8);
                link.stall(model::Stall {
                    from: ms(t),
                    len,
                    receiver: gap.receiver,
                });
                stalled = Some(Stalled {
                    from: into,
                    len,
                    pipe: b.pipe,
                    rounds: b.train.rounds,
                    shown: b.shown,
                });
            }
            let g = link.gauges();
            let d = link.delivery();
            if d.acked_bytes > last_acked {
                acks.push(into);
                last_acked = d.acked_bytes;
            }
            let mut events = Events {
                no_room: std::mem::take(&mut no_room),
                ..Events::default()
            };
            if let Some((at, e)) = shape.event_at
                && ms(t - WARM) >= at
            {
                events = Events {
                    no_room: events.no_room,
                    ..e
                };
            }
            let before = (b.train.rounds, b.target, b.round_offered, b.train.round.at);
            let step = b.step(ms(t), &d, &g, Seen { frame, events });
            over_link = over_link.max(b.pipe.saturating_sub(room));
            if b.train.rounds != before.0 {
                rounds.push(Kept {
                    target: before.1,
                    offered: b.round_offered - before.2,
                    span: b.train.round.at - before.3,
                    delivered: b.train.last_round,
                    pipe: b.pipe,
                    stalled: b.stalled,
                    fulls: b.fulls,
                });
            }
            match step {
                BesideStep::Write(n) => link.write(n, true),
                BesideStep::Stopped(p) => break *p,
            }
        }
        if !stood {
            if t.is_multiple_of(every) {
                link.write(frame, false);
            }
            link.send(ms(t), b.pace().and_then(|p| p.cap));
            if link.frame_waits() {
                no_room = true;
                frames_held += 1;
            }
        }
        t += 1;
    };
    let stop = ms(t);
    let sent: Vec<_> = link.log[first_packet..]
        .iter()
        .filter(|p| p.at <= stop)
        .copied()
        .collect();
    let span = given.least.max(ms(50)).max(ms(every));
    let mut standing = Duration::ZERO;
    for (i, p) in sent.iter().enumerate() {
        if p.at + span > stop {
            break;
        }
        let least_wait = sent[i..]
            .iter()
            .take_while(|q| q.at <= p.at + span)
            .map(|q| q.wait)
            .min()
            .unwrap_or_default();
        standing = standing.max(least_wait);
    }
    Outcome {
        given,
        budget,
        probed,
        standing,
        peak: sent.iter().map(|p| p.wait).max().unwrap_or_default(),
        alone_peak,
        stream_peak: sent
            .iter()
            .filter(|p| !p.padding)
            .map(|p| p.wait)
            .max()
            .unwrap_or_default(),
        rounds,
        frames_held,
        stalled,
        over_link,
        acks,
    }
}

/// D32's properties, restated beside a stream, that `o` breaks.
fn broken(shape: &Shape, o: &Outcome) -> Vec<&'static str> {
    let p = &o.probed;
    let c = payload_bps(shape.bps);
    let mut out = Vec::new();
    // P-a: on a push-back the low edge is within 20 % of the link.
    if p.ended.is_push_back() && p.low_bps.abs_diff(c) > c / 5 {
        out.push("P-a");
    }
    // P-b: otherwise it is a floor, never more than 20 % above the link.
    if !p.ended.is_push_back() && (!p.floor_only || p.low_bps > c + c / 5) {
        out.push("P-b");
    }
    // P-c: never inverted.
    if p.high_bps.is_some_and(|h| h < p.low_bps) {
        out.push("P-c");
    }
    // P-d: no delay stop while no packet waited 10 ms.
    if p.ended == Ended::Stop(Stop::Delay) && o.peak < STANDING {
        out.push("P-d");
    }
    // P-e: the standing queue at most max(one round trip, 50 ms), and the
    // peak wait no more above the stream's own peak; the bytes within the
    // probe's budget and D38's; the time within D38's.
    if o.standing > shape.rtt.max(ms(50)) {
        out.push("P-e: queue");
    }
    if o.peak.saturating_sub(o.alone_peak) > shape.rtt.max(ms(50)) {
        out.push("P-e: peak over the stream's");
    }
    if p.padding_bytes > o.budget || o.budget > BUDGET {
        out.push("P-e: bytes");
    }
    if p.duration > DEADLINE {
        out.push("P-e: time");
    }
    // P-f: at 0.4 Mbit/s, 64 kB at most, and a bound per round: no round
    // offers more than its target carries over it, what the meter holds,
    // and a frame of the stream's written in its last tick.
    if shape.bps == 400_000 && p.padding_bytes > 64_000 {
        out.push("P-f");
    }
    if o.rounds
        .iter()
        .any(|r| r.offered > bytes_in(r.target, r.span) + METER_MESSAGES * MSG + frame_of(shape))
    {
        out.push("P-f: a round past its target");
    }
    if p.floor_only == p.ended.is_push_back() {
        out.push("floor-only is not the end's");
    }
    out
}

/// The stream's frame in the model, bytes, at the stream's rate: a round's
/// target may be passed by one frame written in its last tick. The link
/// sends it as whole messages and the rest.
fn frame_of(shape: &Shape) -> u64 {
    shape.stream_bps / 8 / shape.fps
}

fn describe(shape: &Shape, o: &Outcome) -> String {
    let p = &o.probed;
    let c = payload_bps(shape.bps);
    format!(
        "beside model {}: {} low {:.3} ({:.2}) high {} floor_only {} rounds {} padding {} \
         (budget {}) offered {} start {:.3} target {:.3} least {:?} (given {:?}) queue {:?} \
         standing {:.1} ms peak {:.1} ms (stream {:.1}, alone {:.1}) frames held {} t {} ms",
        shape.name(),
        p.ended.as_str(),
        p.low_bps as f64 / 1e6,
        p.low_bps as f64 / c as f64,
        p.high_bps
            .map_or("-".to_owned(), |h| format!("{:.3}", h as f64 / 1e6)),
        p.floor_only,
        p.rounds,
        p.padding_bytes,
        o.budget,
        p.offered_bytes,
        p.start_bps as f64 / 1e6,
        p.target_bps as f64 / 1e6,
        p.least,
        o.given.least,
        p.queue,
        o.standing.as_secs_f64() * 1e3,
        o.peak.as_secs_f64() * 1e3,
        o.stream_peak.as_secs_f64() * 1e3,
        o.alone_peak.as_secs_f64() * 1e3,
        o.frames_held,
        p.duration.as_millis(),
    )
}

fn assert_shape(shape: Shape) -> Outcome {
    let o = run(&shape);
    let line = describe(&shape, &o);
    println!("{line}");
    let b = broken(&shape, &o);
    assert!(b.is_empty(), "{line}: breaks {b:?}");
    o
}

macro_rules! grid {
    ($($name:ident: $bps:expr, $rtt:expr;)*) => {$(
        /// D32's P-a to P-g beside a stream at half the link, on a queue no
        /// probe fills: it ends on push-back within 20 % of the link, or on a
        /// floor, and holds the rest.
        #[test]
        fn $name() {
            assert_shape(Shape::grid($bps, $rtt));
        }
    )*};
}

grid! {
    beside_a_stream_at_0_4_mbps_20_ms: 400_000, 20;
    beside_a_stream_at_0_4_mbps_80_ms: 400_000, 80;
    beside_a_stream_at_0_4_mbps_250_ms: 400_000, 250;
    beside_a_stream_at_2_mbps_20_ms: 2_000_000, 20;
    beside_a_stream_at_2_mbps_80_ms: 2_000_000, 80;
    beside_a_stream_at_2_mbps_250_ms: 2_000_000, 250;
    beside_a_stream_at_8_mbps_20_ms: 8_000_000, 20;
    beside_a_stream_at_8_mbps_80_ms: 8_000_000, 80;
    beside_a_stream_at_8_mbps_250_ms: 8_000_000, 250;
}

/// The grid's readings under D95, so P-a is proven and not skipped. At 2 and
/// 8 Mbit/s under 250 ms every probe reads the link within 20 %, P-a's
/// margin: a push-back (`plateau`) whose low edge is within it, or a floor
/// there (2 Mbit/s at 80 ms reaches 1.00 of the link and ends on its
/// deadline: its trough's queue never stood over the slack for a round, so
/// no judgement found the pipe full). At 250 ms a sample grows the pipe by
/// (least + STANDING) over the least, 4 % a round trip, and DEADLINE ends
/// the probe on a floor above the stream's rate and under the link (0.66
/// and 0.76 of it at 2 and 8 Mbit/s; 0.74 at 2 Mbit/s before R1″ started
/// the pipe from what the stream delivered): its reach is O32's. At 0.4 Mbit/s a
/// message's serialisation, 24.6 ms, passes STANDING, so a pair's second
/// packet proves no growth (D95 item 7): the probe ends on a floor no lower
/// than the stream's rate where a round closed (0.79 and 0.77 of the link at
/// 20 and 80 ms, the stream at 0.49), and at 250 ms its budget, the start's
/// surplus judged once and full twice, 2,283 bytes since R1″ (its start is
/// a message over the stream's pipe and STANDING), is under two messages, so
/// it writes one and ends on its budget before any round closes, with no
/// reading (R3).
#[test]
fn the_grid_pushes_back() {
    for bps in [400_000, 2_000_000, 8_000_000] {
        for rtt in [20, 80, 250] {
            let shape = Shape::grid(bps, rtt);
            let o = run(&shape);
            let line = describe(&shape, &o);
            let p = &o.probed;
            let c = payload_bps(bps);
            if bps == 400_000 && rtt == 250 {
                assert_eq!((p.rounds, p.padding_bytes), (0, MSG), "{line}");
                assert_eq!(p.ended, Ended::Stop(Stop::Budget), "{line}");
                assert!(p.floor_only, "{line}");
            } else if bps == 400_000 || rtt == 250 {
                assert!(p.floor_only, "{line}");
                assert!(p.low_bps >= p.start_bps && p.low_bps <= c, "{line}");
            } else {
                assert!(p.ended.is_push_back() || p.floor_only, "{line}");
                assert!(p.low_bps.abs_diff(c) <= c / 5, "{line}");
            }
        }
    }
}

/// P-d beside a stream: a link far above the top never queues, and the probe
/// ends on its budget, a floor, never on `delay`.
#[test]
fn a_link_far_above_the_top_ends_on_a_floor_and_never_on_delay() {
    let o = assert_shape(Shape {
        top_bps: 4_000_000,
        stream_bps: 2_000_000,
        ..Shape::grid(50_000_000, 80)
    });
    assert_eq!(o.probed.ended, Ended::Stop(Stop::Budget));
    assert!(o.probed.floor_only);
}

/// A shallow queue, D43's path I's 20 ms at 8 Mbit/s and 80 ms: the probe
/// ends on the first loss or before it, and holds P-c and P-e.
#[test]
fn a_shallow_queue_ends_it_by_its_first_loss() {
    let o = assert_shape(Shape {
        queue: ms(20),
        ..Shape::grid(8_000_000, 80)
    });
    assert!(o.probed.ended.is_push_back(), "{:?}", o.probed.ended);
}

/// P3-2 items 3, 6 and 7 at the step a Windows host gives the probe task's
/// 1 ms tick (about 2.3 ms): at 8 Mbit/s the target carries more than the
/// message a step the padding may write, and the stream's frame, 16 kB at
/// once, takes from the meter what the target carried over half the steps
/// to the next frame. The padding still tops the association up to the
/// target, and the probe reads the link. With a meter of two messages, what
/// the target carried past the message of each step was lost: the padding
/// wrote in half the steps, the association was offered 0.8 of the target,
/// and the target, which grows from what was offered, stayed under the link
/// until the budget ran out (the real-time cell at 8 Mbit/s and 80 ms read
/// 0.80 of the link on a floor).
///
/// FR-148 D97's cost: a clean sample comes in every round here (the
/// rounds' least stood 0.23 ms over the least at most), so under the
/// slack's message at the shown delivery two full judgements never come in
/// a row, and the probe spends its padding budget at the link, after 15
/// rounds and 523,200 B, its low edge 0.99 C, where master plateaued. It
/// still reads the link, which is what this cell is for: a push-back, or a
/// floor at 0.95 C or over (D96's bar for a budget end).
#[test]
fn a_step_longer_than_a_message_of_the_target_still_tops_up_to_it() {
    let o = assert_shape(Shape {
        tick: 2,
        ..Shape::grid(8_000_000, 80)
    });
    let c = payload_bps(8_000_000);
    assert!(
        o.probed.ended.is_push_back() || o.probed.low_bps * 100 >= c * 95,
        "{:?}",
        o.probed
    );
}

/// FR-148 D97: a least shorter than the stream's frame interval, a LAN or a
/// same-city path: 8 Mbit/s at 20 ms, the stream 30 frames a second at 0.7
/// of the link. A round can then hold no frame, and its offer reads the
/// stream as nothing, while the full-pipe rule asks the round before a
/// stall to have offered the delivery at the last growth. Before the
/// deadline the probe reaches a plateau at the link (a high edge at 0.95 C
/// or over) or ends on a floor at 0.95 C or over; never a plateau under
/// 0.95 C. Here the rounds' offer swings from 0.90 to 1.19 C with the frames
/// they hold. The rule's first reading, the delivery over the second and
/// third rounds, is 0.96 C; over the third and fourth it is 1.005 C, where
/// the pipe the rounds answer grew 11 % (at 20 ms F is up to [`GROWTH`]),
/// and over the fourth and fifth 1.01 C against 24 %: two stalls, and the
/// plateau comes in the sixth round, 191 ms in, its low edge 0.99 C and its
/// high 1.42 C. The fourth round's raw delivery read 1.017 C, and showed
/// 0.947 C.
#[test]
fn a_least_shorter_than_the_frame_interval_still_reads_the_link() {
    let c = payload_bps(8_000_000);
    let o = assert_shape(Shape {
        stream_bps: c * 7 / 10,
        ..Shape::grid(8_000_000, 20)
    });
    let p = &o.probed;
    assert_ne!(p.ended, Ended::Stop(Stop::Deadline), "{p:?}");
    if p.ended == Ended::Stop(Stop::Plateau) {
        assert!(p.high_bps.is_some_and(|h| h * 100 >= c * 95), "{p:?}");
    } else {
        assert!(p.floor_only && p.low_bps * 100 >= c * 95, "{p:?}");
    }
}

/// P-g beside a stream: an event 0.3 s in ends it with a floor, whatever it
/// read.
#[test]
fn an_event_three_tenths_of_a_second_in_reads_a_floor() {
    let o = assert_shape(Shape {
        event_at: Some((
            ms(300),
            Events {
                viewer: true,
                ..Events::default()
            },
        )),
        ..Shape::grid(2_000_000, 80)
    });
    assert_eq!(o.probed.ended, Ended::Event(Event::Viewer));
    assert!(o.probed.floor_only);
    assert!(o.probed.duration <= ms(301), "{:?}", o.probed.duration);
}

/// D94 P3-2 items 5 and 6 in the model: padding never takes the cap's room
/// above the pipe, so the stream's frames never wait for the cap on the
/// grid.
#[test]
fn the_stream_s_frames_never_wait_for_the_cap_on_the_grid() {
    for bps in [400_000, 2_000_000, 8_000_000] {
        for rtt in [20, 80, 250] {
            let shape = Shape::grid(bps, rtt);
            let o = run(&shape);
            assert_eq!(o.frames_held, 0, "{}", describe(&shape, &o));
        }
    }
}

/// D95 on the model: what a probe beside a stream does to the stream's
/// frames, and how its pipe grows.
struct Explored {
    probed: Probed,
    start: u64,
    /// What the stream delivered over its last second, and the pipe the
    /// probe started from (D95, R1″).
    delivered: (u64, Duration),
    pipe0: u64,
    /// The pipe's growths, their F, the least and the most, and when the
    /// last came, into the probe.
    growths: u32,
    f: (f64, f64),
    grown_at: Duration,
    /// When the pipe first carried twice the rate it started from.
    twice_at: Option<Duration>,
    /// The most the pipe stood over a message and F times J of its last
    /// growth, and over what the link carries over the least, STANDING and a
    /// packet's serialisation, bytes: 0 is never.
    over_fj: u64,
    over_link: u64,
    /// The most a frame waited, from its write to its first packet's turn at
    /// the bottleneck: during the probe, and in the second after it.
    frame_q: Duration,
    frame_q_after: Duration,
    least: Duration,
}

/// The stream's frames in the model's log: frame k's first packet is the
/// stream's packet k times the messages a frame.
struct Frames {
    per_frame: usize,
    written: Vec<Duration>,
    sent: usize,
    read: usize,
}

impl Frames {
    fn new(frame: u64) -> Self {
        Self {
            per_frame: frame.div_ceil(MSG) as usize,
            written: Vec::new(),
            sent: 0,
            read: 0,
        }
    }

    /// The most a frame waited whose first packet left since the last read:
    /// from its write to its turn at the bottleneck.
    fn worst(&mut self, log: &[model::Packet]) -> Duration {
        let mut worst = Duration::ZERO;
        for p in log[self.read..].iter().filter(|p| !p.padding) {
            if self.sent.is_multiple_of(self.per_frame) {
                let written = self.written[self.sent / self.per_frame];
                worst = worst.max(p.at - written + p.wait);
            }
            self.sent += 1;
        }
        self.read = log.len();
        worst
    }
}

/// The stream alone for 3 s, then the probe beside it until it stops, then
/// the stream alone for a second; `rate_bps` the rate it is given, the
/// stream's delivery over the last second where `None`.
fn explore(shape: &Shape, rate_bps: Option<u64>) -> Explored {
    const WARM: u64 = 3_000;
    let mut link = model::Link::new(shape.bps, shape.rtt / 2, shape.queue).held(shape.hold);
    let frame = frame_of(shape);
    let every = 1_000 / shape.fps;
    let mut frames = Frames::new(frame);
    let mut least: Option<Duration> = None;
    let mut acked_at_2s = 0;
    for t in 0..WARM {
        link.advance(ms(t));
        if t.is_multiple_of(every) {
            link.write(frame, false);
            frames.written.push(ms(t));
        }
        link.send(ms(t), None);
        frames.worst(&link.log);
        if let Some(d) = link.gauges().ack_delay_min {
            least = Some(least.map_or(d, |l| l.min(d)));
        }
        if t == 2_000 {
            acked_at_2s = link.delivery().acked_bytes;
        }
    }
    // What the stream delivered over its last second: the acknowledgement
    // clock's newest figure, the pipe's start (D95, R1″), whatever rate
    // the probe is given.
    let delivered = link.delivery().acked_bytes - acked_at_2s;
    let given = Given {
        rate_bps: rate_bps.unwrap_or(delivered * 8),
        least: least.expect("the stream's samples"),
        top_bps: shape.top_bps,
        delivered: (delivered, Duration::from_secs(1)),
        noise: shape.noise,
    };
    let room = bytes_in(
        payload_bps(shape.bps) / 8,
        given.least + STANDING + packet_time(shape),
    );
    let mut b = Beside::new(1_200, given);
    let start = b.start_rate;
    let pipe0 = b.pipe;
    let (mut no_room, mut frame_q) = (false, Duration::ZERO);
    let (mut growths, mut f, mut grown_at) = (0, (f64::MAX, 0.0_f64), Duration::ZERO);
    let mut twice_at = None;
    let (mut over_fj, mut over_link) = (0, 0);
    let mut t = WARM;
    let probed = loop {
        link.advance(ms(t));
        if (t - WARM).is_multiple_of(shape.tick) {
            let g = link.gauges();
            let d = link.delivery();
            let events = Events {
                no_room: std::mem::take(&mut no_room),
                ..Events::default()
            };
            let pipe = b.pipe;
            let step = b.step(ms(t), &d, &g, Seen { frame, events });
            if b.pipe != pipe {
                growths += 1;
                grown_at = ms(t - WARM);
                if b.carried(b.pipe) >= 2 * start {
                    twice_at.get_or_insert(grown_at);
                }
                if let Some((_, by)) = b.grown {
                    let by = by.0 as f64 / by.1 as f64;
                    f = (f.0.min(by), f.1.max(by));
                }
            }
            if let Some((j, by)) = b.grown {
                over_fj = over_fj.max(b.pipe.saturating_sub(MSG + times(j, by)));
            }
            over_link = over_link.max(b.pipe.saturating_sub(room));
            match step {
                BesideStep::Write(n) => link.write(n, true),
                BesideStep::Stopped(p) => break *p,
            }
        }
        if t.is_multiple_of(every) {
            link.write(frame, false);
            frames.written.push(ms(t));
        }
        link.send(ms(t), b.pace().and_then(|p| p.cap));
        frame_q = frame_q.max(frames.worst(&link.log));
        if link.frame_waits() {
            no_room = true;
        }
        t += 1;
    };
    let mut frame_q_after = Duration::ZERO;
    for t in t..t + 1_000 {
        link.advance(ms(t));
        if t.is_multiple_of(every) {
            link.write(frame, false);
            frames.written.push(ms(t));
        }
        link.send(ms(t), None);
        frame_q_after = frame_q_after.max(frames.worst(&link.log));
    }
    Explored {
        probed,
        start,
        delivered: given.delivered,
        pipe0,
        growths,
        f: if growths == 0 { (1.0, 1.0) } else { f },
        grown_at,
        twice_at,
        over_fj,
        over_link,
        frame_q,
        frame_q_after,
        least: given.least,
    }
}

/// One packet's serialisation on the model's link, the payload and SCTP's 28
/// bytes: m.
fn packet_time(shape: &Shape) -> Duration {
    Duration::from_nanos((MSG + PACKET_OVERHEAD) * 8_000_000_000 / shape.bps)
}

fn ms_f(d: Duration) -> f64 {
    d.as_secs_f64() * 1e3
}

fn shown(what: &str, shape: &Shape, e: &Explored) -> String {
    let p = &e.probed;
    let c = payload_bps(shape.bps) as f64;
    let of_c = |bps: u64| format!("{:.3}C", bps as f64 / c);
    let delivered = rate(e.delivered.0, e.delivered.1);
    let link_pipe = bytes_in(payload_bps(shape.bps) / 8, e.least) as f64;
    format!(
        "d95 {what} {}: {} at {} ms, rounds {}; {} growths (the last at {} ms, \
         twice the start's at {}), F {:.4} to {:.4}, over F x J {} B, over the link {} B; start {} \
         delivered {} pipe0 {} B ({:.3} C x least) pipe {} (x{:.3} the start) judged {}; \
         low {} high {}; a frame waited {:.2} ms (after {:.2}; STANDING + 2m {:.2}), least {:.2} ms; \
         padding {} B of {}",
        shape.name(),
        p.ended.as_str(),
        p.duration.as_millis(),
        p.rounds,
        e.growths,
        e.grown_at.as_millis(),
        e.twice_at
            .map_or("-".to_owned(), |t| format!("{} ms", t.as_millis())),
        e.f.0,
        e.f.1,
        e.over_fj,
        e.over_link,
        of_c(e.start * 8),
        of_c(delivered * 8),
        e.pipe0,
        e.pipe0 as f64 / link_pipe,
        of_c(p.pipe_bps),
        p.pipe_bps as f64 / (e.start as f64 * 8.0),
        p.judged_bps.map_or("-".to_owned(), of_c),
        of_c(p.low_bps),
        p.high_bps.map_or("-".to_owned(), of_c),
        ms_f(e.frame_q),
        ms_f(e.frame_q_after),
        ms_f(STANDING + 2 * packet_time(shape)),
        ms_f(e.least),
        p.padding_bytes,
        padding_budget(e.delivered, shape.top_bps / 8, e.least),
    )
}

/// D95's invariant on the model, at 20, 80, 150 and 250 ms: on a link far
/// under the top (4 Mbit/s, the stream at half of it, the top at four times
/// the link), the pipe grows on what its samples proved, never past a
/// message and F times J nor past what the link carries over the least,
/// STANDING and a packet's serialisation m; F is never more than GROWTH; no
/// sample proves more than the link carries; and a frame waits for STANDING
/// and 2m at most, from its write to its first packet's turn at the
/// bottleneck: the message the pipe's bound allows over the least and
/// STANDING, and the one padding message ahead of it.
#[test]
fn the_pipe_follows_what_a_judged_round_proved() {
    for rtt in [20, 80, 150, 250] {
        let shape = Shape {
            top_bps: 4 * payload_bps(4_000_000),
            tick: 2,
            ..Shape::grid(4_000_000, rtt)
        };
        let e = explore(&shape, None);
        let line = shown("invariant", &shape, &e);
        println!("{line}");
        assert!(e.growths > 0, "{line}");
        assert_eq!((e.over_fj, e.over_link), (0, 0), "{line}");
        assert!(e.f.1 <= 1.25, "{line}");
        let c = payload_bps(shape.bps);
        assert!(e.probed.judged_bps.is_some_and(|j| j <= c), "{line}");
        assert!(e.frame_q <= STANDING + 2 * packet_time(&shape), "{line}");
    }
}

/// D95 (R1″) on the model: the start obeys D95's bound as every growth does.
/// On the harness's relay, a 4 Mbit/s link under a 3 Mbit/s stream,
/// application-limited at 0.77 of the link, and given the held rate its
/// budget would read, 0.94 of it: the probe starts at a message and F₀ times
/// what the stream delivered over the least at most (F₀ = (least +
/// STANDING)/least, at most GROWTH), never from the held rate, and what it
/// stands behind a frame, from the frame's write to its first packet's turn
/// at the bottleneck, stays within STANDING and 2m at 20, 80, 150 and
/// 250 ms. From the held rate's pipe over the least and STANDING (W-207's
/// start), the frame waited 22.04 ms at 250 ms.
#[test]
fn the_start_obeys_the_bound_whatever_rate_the_budget_holds() {
    let mut broken = Vec::new();
    for rtt in [20, 80, 150, 250] {
        let relay = Shape {
            stream_bps: 3_000_000,
            top_bps: 6_000_000,
            tick: 2,
            ..Shape::grid(4_000_000, rtt)
        };
        let held = payload_bps(relay.bps) * 94 / 100;
        let e = explore(&relay, Some(held));
        let line = shown("start", &relay, &e);
        println!("{line}");
        let r_new = rate(e.delivered.0, e.delivered.1);
        assert!(
            r_new * 8 * 100 <= payload_bps(relay.bps) * 80,
            "{line}: the stream is application-limited under the link"
        );
        let bound = MSG + times(bytes_in(r_new, e.least), factor_of(e.least, e.least));
        if e.pipe0 > bound {
            broken.push(format!("{rtt} ms: a start of {} over {bound}", e.pipe0));
        }
        let most = STANDING + 2 * packet_time(&relay);
        if e.frame_q > most {
            broken.push(format!(
                "{rtt} ms: a frame waited {:?} over {most:?}",
                e.frame_q
            ));
        }
    }
    assert!(broken.is_empty(), "{broken:?}");
}

/// D95 (R1‴) on the model: the sample is one packet's, at one instant. The
/// writer steps every 5 ms (a Windows host stretches the probe task's step
/// to 2.3 ms and at times to 7.67), the pacer's tokens hold each padding
/// message 4 ms after its write while the acknowledgements come, and the
/// stream runs at 0.77 of the link, as it delivered on the harness's relay,
/// so the padding fills the link. A sample's J, what its packet left in
/// flight less two messages, is the association's own reading at the
/// packet's departure, so it proves no more than the link carried in the
/// time the sample stood: J's best carried rate stays at or under the link,
/// and the pipe within what the link carries over the least, STANDING and a
/// packet, at 20, 80, 150 and 250 ms. Read at the step that wrote the
/// padding (the flight log's note, before R1‴), the acknowledgements of the
/// hold counted as still in flight: J's carried rate read 1.034, 1.045 and
/// 1.015 times the link at 20, 80 and 150 ms, and the pipe stood 2,028 B
/// over the link's at 80 ms.
#[test]
fn a_padding_message_the_pacer_held_is_sampled_at_its_departure() {
    let mut broken = Vec::new();
    for rtt in [20, 80, 150, 250] {
        let shape = Shape {
            stream_bps: payload_bps(4_000_000) * 77 / 100,
            top_bps: 4 * payload_bps(4_000_000),
            tick: 5,
            hold: ms(4),
            ..Shape::grid(4_000_000, rtt)
        };
        let e = explore(&shape, None);
        let line = shown("held", &shape, &e);
        println!("{line}");
        let c = payload_bps(shape.bps);
        if e.probed.judged_bps.is_none_or(|j| j > c) {
            broken.push(format!("{rtt} ms: J's carried rate over the link: {line}"));
        }
        if e.over_link > 0 {
            broken.push(format!("{rtt} ms: the pipe over the link's: {line}"));
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// D95 item 4 on the model: at 150 ms a probe with room is not stopped while
/// it grows. Its pipe grows about 5 % a judgement there, so the open train's
/// plateau, two held rounds each delivering less than 10 % more than the one
/// before (`Train::close_round`), would stop it with the room unread. On a
/// link four times the stream, it grows at every judgement to its deadline
/// and ends on a floor, never on `plateau`.
#[test]
fn a_probe_with_room_is_not_stopped_while_it_grows() {
    let shape = Shape {
        stream_bps: 2_000_000,
        top_bps: 16_000_000,
        tick: 2,
        ..Shape::grid(8_000_000, 150)
    };
    let e = explore(&shape, None);
    let line = shown("room", &shape, &e);
    println!("{line}");
    assert_ne!(e.probed.ended, Ended::Stop(Stop::Plateau), "{line}");
    assert!(!e.probed.ended.is_push_back(), "{line}");
    assert!(e.growths >= 5, "{line}");
}

/// R2 on the model: a probe whose top is 1.22 times its rate, a fresh high
/// edge there, gets a reading at 80 and at 150 ms: a round closes, or the
/// link pushes back, before its budget ends it. The open train's quarter a
/// round planned one round's surplus there, 10.8 kB on the harness's relay
/// at 80 ms, spent before the first round closed: three probes in a row
/// ended on `budget` in round 0 with no reading (W-204's up-step run).
#[test]
fn a_probe_toward_a_top_near_its_rate_gets_a_reading() {
    for rtt in [80, 150] {
        let rate = payload_bps(4_000_000) * 94 / 100;
        let shape = Shape {
            stream_bps: 3_000_000,
            top_bps: rate * 122 / 100,
            tick: 2,
            ..Shape::grid(4_000_000, rtt)
        };
        let e = explore(&shape, Some(rate));
        let line = shown("near top", &shape, &e);
        println!("{line}");
        let p = &e.probed;
        assert!(p.rounds > 0 || p.ended.is_push_back(), "{line}");
    }
}

/// D95's numbers (an exploration, not a gate), at 20, 80, 150 and 250 ms:
/// on the harness's relay, a 4 Mbit/s link under a 3 Mbit/s stream given
/// 0.94 of the link, as its budget reads it, toward 6 Mbit/s, and the same
/// relay given what the stream delivered as its rate too (since R1″ both
/// start their pipe from what it delivered; the rate moves the pace and the
/// slack alone); and on a 20 Mbit/s link under a 2 Mbit/s stream, a probe
/// from its rate to twice it. The queue a frame met, the pipe's growth, when
/// it carried twice its start and its reach at the stop, inside DEADLINE.
#[test]
#[ignore = "D95's numbers, an exploration"]
fn r1_numbers() {
    for rtt in [20, 80, 150, 250] {
        let relay = Shape {
            stream_bps: 3_000_000,
            top_bps: 6_000_000,
            tick: 2,
            ..Shape::grid(4_000_000, rtt)
        };
        let rate = payload_bps(relay.bps) * 94 / 100;
        let e = explore(&relay, Some(rate));
        println!("{}", shown("relay", &relay, &e));
        // The same relay given what the stream delivered over its last
        // second, 0.77 of the link, as its rate, where the budget's 0.94 is
        // more.
        let e = explore(&relay, None);
        println!("{}", shown("relay as delivered", &relay, &e));
        let double = Shape {
            stream_bps: 2_000_000,
            top_bps: 4_000_000,
            tick: 2,
            ..Shape::grid(20_000_000, rtt)
        };
        let e = explore(&double, None);
        println!("{}", shown("double", &double, &e));
    }
}

/// FR-148 D96 — a probe given `noise` at 8 Mbit/s of stream, which the
/// stream delivered over the clock's last second (less the two messages of
/// [`start_pipe`]'s bound): its slack at the start is one message at
/// 1,000,000 B/s, 1.2 ms.
fn noisy(noise: Option<Duration>) -> Beside {
    Beside::new(
        1_200,
        Given {
            rate_bps: 8_000_000,
            delivered: (1_002_400, Duration::from_secs(1)),
            noise,
            ..given()
        },
    )
}

/// Samples every 20 ms from 20 ms to `upto`, each `over` the least of 60 ms
/// and within the first pipe: where each stands over the slack, every four
/// over half the least are a full judgement, and two in a row the plateau.
fn over_the_least(b: &mut Beside, over: Duration, upto: u64) -> Option<Probed> {
    b.step(ms(0), &acked(0), &gauges(10_000, 0), quiet(4_000));
    let mut t = 0;
    while t < upto {
        t += 20;
        let g = sampled(10_000, ms(60) + over);
        if let BesideStep::Stopped(p) = b.step(ms(t), &acked(t * MSG), &g, quiet(4_000)) {
            return Some(*p);
        }
    }
    None
}

/// FR-148 D96: N under one message leaves the slack one message,
/// and samples that stand over it still reach the plateau.
#[test]
fn noise_under_one_message_leaves_the_slack_one_message() {
    let message = Duration::from_micros(1_200);
    assert_eq!(noisy(None).slack(), message);
    assert_eq!(noisy(Some(Duration::from_micros(800))).slack(), message);
    assert_eq!(noisy(Some(message)).slack(), message);
    let mut b = noisy(Some(Duration::from_micros(800)));
    let p = over_the_least(&mut b, Duration::from_micros(2_500), 400).expect("a stop");
    assert_eq!(p.ended, Ended::Stop(Stop::Plateau), "{p:?}");
    assert_eq!(
        Noise::of(Some(Duration::from_micros(800))).to_string(),
        "0.800"
    );
}

/// FR-148 D96: N over one message is the slack. Samples 2.5 ms
/// over the least, the harness's noise at rest, read as two full judgements
/// with today's slack, and as clean with N at 3 ms.
#[test]
fn noise_over_one_message_is_the_slack() {
    let noise = Duration::from_micros(3_000);
    assert_eq!(noisy(Some(noise)).slack(), noise);
    let mut b = noisy(None);
    let p = over_the_least(&mut b, Duration::from_micros(2_500), 400).expect("a stop");
    assert_eq!(p.ended, Ended::Stop(Stop::Plateau), "{p:?}");
    let mut b = noisy(Some(noise));
    let p = over_the_least(&mut b, Duration::from_micros(2_500), 400);
    assert!(
        p.as_ref()
            .is_none_or(|p| p.ended != Ended::Stop(Stop::Plateau)),
        "{p:?}"
    );
    assert_eq!((b.full, b.fulls), (None, 0));
    assert_eq!(Noise::of(Some(noise)).to_string(), "3.000");
}

/// FR-148 D96: N over half of STANDING takes the cap, so a queue
/// of the cap and more still counts, and the plateau stays reachable; the
/// line says `capped`.
#[test]
fn noise_over_half_of_standing_takes_the_cap_and_the_line_says_capped() {
    assert_eq!(NOISE_CAP, STANDING / 2);
    for noise in [NOISE_CAP + Duration::from_micros(1), STANDING, 4 * STANDING] {
        assert_eq!(noisy(Some(noise)).slack(), NOISE_CAP, "{noise:?}");
        assert_eq!(Noise::of(Some(noise)), Noise::Capped);
        assert_eq!(Noise::of(Some(noise)).to_string(), "capped");
    }
    assert_eq!(Noise::of(Some(NOISE_CAP)), Noise::Within(NOISE_CAP));
    let mut b = noisy(Some(STANDING));
    let p = over_the_least(&mut b, NOISE_CAP + Duration::from_micros(500), 400).expect("a stop");
    assert_eq!(p.ended, Ended::Stop(Stop::Plateau), "{p:?}");
}

/// FR-148 D97 (red first): the slack holds one message at the link's rate,
/// whatever the estimate reads. Beside a stream the estimate is the most,
/// over the probe, of the rate over the newest 4 SACKs and 10 ms
/// (`Train::disperse`): an upper bound by design, which one bunch of SACKs
/// lifts over the link (on the harness, 4 SACKs in 13.1 to 16.1 ms where
/// their bytes take 18.2 to 19.7 ms at C, and the estimate ends at 1.19 to
/// 1.39 C). Timed at it, the slack's message is short of one at the link,
/// so where N is under a message a sample that waited behind one message of
/// the stream's, at the link's own rate, reads over the slack and counts
/// toward the plateau. Here the link is the rate the probe is given and the
/// stream delivered, 1,000,000 B/s, a message 1.2 ms, and N 0.8 ms; a frame
/// of 48 messages left at once and its 24 SACKs come a message pair at a
/// time, 2.4 ms apart, or with seven of them 1.8 ms apart and the next late
/// by what they saved. Then samples 1.1 ms over the least, within one
/// message at the link, every 15 ms.
#[test]
fn the_slack_holds_one_message_at_the_link_whatever_the_estimate_reads() {
    let message = Duration::from_micros(1_200);
    let run = |bunched: bool| {
        let mut b = noisy(Some(Duration::from_micros(800)));
        b.step(ms(0), &acked(0), &gauges(48 * MSG, 0), quiet(4_000));
        let mut gaps = [2_400u64; 24];
        if bunched {
            gaps[5..12].fill(1_800);
            gaps[12] = 2_400 + 7 * 600;
        }
        let (mut t, mut a) = (0, 0);
        for gap in gaps {
            t += gap;
            a += 2 * MSG;
            let g = gauges(48 * MSG - a, 0);
            let step = b.step(Duration::from_micros(t), &acked(a), &g, quiet(4_000));
            assert!(matches!(step, BesideStep::Write(_)), "{step:?}");
        }
        let (estimate, slack) = (b.train.estimate(), b.slack());
        let mut stop = None;
        for _ in 0..27 {
            t += 15_000;
            a += 2 * MSG;
            let g = sampled(10_000, ms(60) + Duration::from_micros(1_100));
            if let BesideStep::Stopped(p) =
                b.step(Duration::from_micros(t), &acked(a), &g, quiet(4_000))
            {
                stop = Some(*p);
                break;
            }
        }
        let plateau = stop
            .as_ref()
            .is_some_and(|p| p.ended == Ended::Stop(Stop::Plateau));
        (estimate, slack, plateau, stop)
    };
    // Evenly spaced: the estimate is the link's, the slack one message at
    // it, and the samples within it read clean.
    let (estimate, slack, plateau, stop) = run(false);
    assert_eq!((estimate, slack), (1_000_000, message));
    assert!(!plateau, "{stop:?}");
    // Bunched: the estimate reads a third over the link, by design. The
    // slack must still hold one message at the link, and the same samples
    // must not plateau.
    let (estimate, slack, plateau, stop) = run(true);
    assert_eq!(estimate, 1_333_333);
    assert!(
        slack >= message && !plateau,
        "the slack {slack:?} under one message at the link ({message:?}), the estimate at \
         {estimate} B/s over the link's 1,000,000; the samples 1.1 ms over the least: {stop:?}"
    );
}

/// FR-148 D97: the slack's message is timed at the path's shown delivery,
/// what the stream delivered over the clock's newest window and then the
/// best closed round's, each less [`start_pipe`]'s two messages: never the
/// held rate the probe starts from, which no delivery showed. Given
/// 8 Mbit/s held where the stream delivered 250,000 B over a second, the
/// message is 1,200 B at 247,600 B/s, 4,846 µs (at the held rate it read
/// 1.2 ms); a round that delivers 24,000 B in 50 ms (480,000 B/s) shows
/// 21,600 B over it, 432,000 B/s, a message of 2,777 µs; a round that
/// delivers less after it lowers nothing.
#[test]
fn the_slack_s_message_is_timed_at_the_path_s_shown_delivery() {
    let mut b = Beside::new(
        1_200,
        Given {
            rate_bps: 8_000_000,
            ..given()
        },
    );
    assert_eq!(b.start_rate, 1_000_000);
    assert_eq!(b.slack(), Duration::from_micros(4_846));
    b.step(ms(0), &acked(0), &gauges(20_000, 0), quiet(4_000));
    b.step(ms(50), &acked(24_000), &gauges(10_000, 0), quiet(4_000));
    assert_eq!(
        (b.train.rounds, b.train.last_round, b.shown),
        (1, 480_000, 432_000)
    );
    assert_eq!(b.slack(), Duration::from_micros(2_777));
    b.step(ms(100), &acked(36_000), &gauges(10_000, 0), quiet(4_000));
    assert_eq!((b.train.rounds, b.shown), (2, 432_000));
    assert_eq!(b.slack(), Duration::from_micros(2_777));
}

/// FR-148 D97: a closed round shows the link at most. Its delivery is read
/// between two SACKs, so its bytes hold the message the bottleneck began
/// before the first and the one the receiver held at the last, and at a
/// short least its raw figure reads over the link; what it shows is less
/// those two messages over its span, as the stream's figure is
/// ([`start_pipe`]). On a link of 1,000,000 B/s, rounds of 20 ms whose SACKs
/// acknowledge 22,400 B, the link's 20,000 B and the two messages, read
/// 1,120,000 B/s raw, 1.12 C: `shown` stays at the link, and the slack one
/// message at it, 1.2 ms (at the raw figure, 1,071 µs).
#[test]
fn a_round_read_over_the_link_shows_the_link_at_most() {
    let mut b = Beside::new(1_200, given());
    assert_eq!(b.shown, 247_600);
    b.step(ms(0), &acked(0), &gauges(20_000, 0), quiet(4_000));
    for k in 1..=3_u32 {
        let t = u64::from(k);
        b.step(
            ms(20 * t),
            &acked(22_400 * t),
            &gauges(20_000, 0),
            quiet(4_000),
        );
        assert_eq!((b.train.rounds, b.train.last_round), (k, 1_120_000));
        assert_eq!(b.shown, 1_000_000);
    }
    assert_eq!(b.slack(), Duration::from_micros(1_200));
}

/// FR-148 D97: with nothing shown, the slack's message is timed at 1 B/s,
/// so no sample judges full before a round closes and shows a delivery;
/// after it, the plateau still comes. A probe beside a still screen, whose
/// stream delivered two messages over the clock's last second, with
/// 20,000 B in flight at the start; samples 2.5 ms over the least of 60 ms,
/// of packets within the pipe, every 20 ms. Over 160 ms, while the bytes in
/// flight at the start are acknowledged 2,400 B a step and the first round
/// stays open, none counts, where on a probe whose stream showed
/// 1,000,000 B/s the same samples make two full judgements. At 180 ms the
/// round closes on 43,200 B over 180 ms and shows 226,666 B/s, a slack of
/// 5.29 ms; rounds of 24,000 B in 20 ms then show 1,080,000 B/s, a slack of
/// 1.11 ms, and stall from the fourth (the rule's first reading is over the
/// second and third): the plateau at 340 ms.
#[test]
fn with_nothing_shown_no_sample_judges_full_until_a_round_shows_a_delivery() {
    let sample = || sampled(3_600, ms(60) + Duration::from_micros(2_500));
    let early = |b: &mut Beside| {
        b.step(ms(0), &acked(0), &gauges(20_000, 0), quiet(4_000));
        for t in 1..=8 {
            let step = b.step(ms(20 * t), &acked(2_400 * t), &sample(), quiet(4_000));
            assert!(matches!(step, BesideStep::Write(_)), "{step:?}");
        }
        (b.train.rounds, b.fulls)
    };
    assert_eq!(early(&mut noisy(None)), (0, 2));
    let mut b = Beside::new(
        1_200,
        Given {
            rate_bps: 19_200,
            delivered: (2_400, Duration::from_secs(1)),
            ..given()
        },
    );
    assert_eq!((b.shown, b.slack()), (0, Duration::from_secs(1_200)));
    assert_eq!(early(&mut b), (0, 0));
    assert_eq!(b.full, None);
    let (mut a, mut stop) = (19_200, None);
    for t in 9..=30 {
        a += 24_000;
        if let BesideStep::Stopped(p) = b.step(ms(20 * t), &acked(a), &sample(), quiet(4_000)) {
            stop = Some((20 * t, *p));
            break;
        }
        if t == 9 {
            assert_eq!((b.train.rounds, b.shown, b.fulls), (1, 226_666, 0));
            assert_eq!(b.slack(), Duration::from_micros(5_294));
        }
    }
    let (t, p) = stop.expect("a stop");
    assert_eq!((t, p.ended, p.rounds), (340, Ended::Stop(Stop::Plateau), 9));
    assert_eq!(b.shown, 1_080_000);
}

/// FR-148 D97 — a probe at 8 Mbit/s of stream that delivered it (a message
/// at 1,000,000 B/s, 1.2 ms), stepped every 20 ms with a sample 2.5 ms over
/// the least of 60 ms, over the slack at every delivery here, of a packet
/// within the pipe: every four over half the least are a full judgement.
/// `round(k)` is what the k-th step acknowledges and what is in flight
/// after it; each step acknowledges more than was in flight at the step
/// before, so each closes a round of 20 ms. Its stop and when, if any.
fn rounds(round: impl Fn(u64) -> (u64, u64), upto: u64) -> (Beside, Option<(u64, Probed)>) {
    let mut b = noisy(None);
    b.step(ms(0), &acked(0), &gauges(round(0).1, 0), quiet(4_000));
    let (mut t, mut a) = (0, 0);
    while t < upto {
        t += 20;
        let (step, inflight) = round(t / 20);
        a += step;
        let g = sampled(inflight, ms(60) + Duration::from_micros(2_500));
        if let BesideStep::Stopped(p) = b.step(ms(t), &acked(a), &g, quiet(4_000)) {
            return (b, Some((t, *p)));
        }
    }
    (b, None)
}

/// 24,000 bytes grown 5 % a step for `growing` steps, then held.
fn grown(k: u64, growing: u64) -> u64 {
    (24_000.0 * 1.05_f64.powi(k.min(growing) as i32)) as u64
}

/// FR-148 D97: no plateau while the delivery grows. Every sample stands
/// over the slack and the full judgements come every 80 ms, which made the
/// plateau at 160 ms; each round delivers 5 % more than the one before, so
/// the link was never shown full (the pipe here never grows, its samples'
/// packets having left well within it, so E stays 1: each reading is 5 %
/// over D, a growth past the grain, and past D·E·(1 + g), so D takes it).
/// And none where the delivery stops growing while the two rounds it
/// answers offered less than it by more than the grain: 72,000 B
/// acknowledged a step and what is in flight falling 3,000 B a step,
/// 3.45 MB/s offered and 3.6 MB/s delivered, a stream short of offer (BBR's
/// app-limited round).
#[test]
fn a_plateau_waits_for_the_delivery_to_stop_growing() {
    let (b, stop) = rounds(|k| (grown(k, u64::MAX), 10_000), 400);
    assert!(stop.is_none(), "{stop:?}");
    assert!(b.fulls >= 4, "{}", b.fulls);
    assert_eq!((b.train.rounds, b.stalled), (20, 0));
    let (b, stop) = rounds(|k| (72_000, 70_000 - 3_000 * k), 400);
    assert!(stop.is_none(), "{stop:?}");
    assert!(b.fulls >= 4, "{}", b.fulls);
    assert_eq!((b.train.rounds, b.followed, b.stalled), (20, 3_600_000, 0));
}

/// FR-148 D97: a true plateau is still reached. Where the delivery never
/// grows past its first round, the rule's first reading is over rounds 2
/// and 3, rounds 4 and 5 stall by 100 ms, and the plateau comes at the
/// second full judgement, at 160 ms, as before D97. Where it grows 5 % a
/// round for eight rounds and then holds, the delivery over rounds 8 and 9
/// is 2.4 % over the one over rounds 7 and 8, under the grain: rounds 9 and
/// 10 stall by 200 ms, the full judgements made at 80 and 160 ms wait, and
/// the plateau comes at the third, at 240 ms, with its edges. Those rounds
/// deliver 12,000 B grown to 17,729 B, showing 766,450 B/s at most, under
/// the full pipe's offer, 1,163,398 B/s, which its full judgements say the
/// link did not carry. Rounds of twice as much showed 1,652,900 B/s, a link
/// that carried more than that offer, and since the low edge reads what the
/// rounds showed (FR-148 D97, R16), the bracket closed on it.
#[test]
fn a_plateau_comes_once_the_delivery_stops_growing() {
    let (_, stop) = rounds(|_| (24_000, 10_000), 400);
    let (t, p) = stop.expect("a stop");
    assert_eq!((t, p.ended, p.rounds), (160, Ended::Stop(Stop::Plateau), 8));
    let (b, stop) = rounds(|k| (grown(k, 8) / 2, 10_000), 400);
    let (t, p) = stop.expect("a stop");
    assert_eq!(
        (t, p.ended, p.rounds),
        (240, Ended::Stop(Stop::Plateau), 12)
    );
    assert_eq!((b.fulls, b.stalled), (3, 4));
    assert!(p.high_bps.is_some_and(|h| h > p.low_bps), "{p:?}");
}

/// FR-148 D97 (O33): one carried rate a sample serves, the low edge's and
/// the pipe's growth's, J/(s + N). A sample 2 ms over the least of 60 ms
/// whose packet left with 40,000 B in flight: J is 37,600 B. With N at
/// 2 ms it carried 37,600 B over 64 ms, 587,500 B/s, and the pipe grows to
/// a message and 37,600 × 70/64, 42,325 B. With no N (`noise=none`) it is
/// J/s: 606,451 B/s, and the pipe 43,651 B. N over the cap counts the cap,
/// 5 ms: 561,194 B/s and 40,483 B.
#[test]
fn a_sample_s_carried_rate_counts_the_path_s_noise() {
    let read = |noise: Option<Duration>| {
        let mut b = Beside::new(1_200, Given { noise, ..given() });
        b.step(ms(0), &acked(0), &gauges(10_000, 0), quiet(4_000));
        b.step(
            ms(20),
            &acked(24_000),
            &sampled(40_000, ms(62)),
            quiet(4_000),
        );
        (b.judged, b.pipe)
    };
    assert_eq!(read(Some(ms(2))), (Some(587_500), 42_325));
    assert_eq!(read(None), (Some(606_451), 43_651));
    assert_eq!(read(Some(ms(8))), (Some(561_194), 40_483));
    assert_eq!(Noise::of(None).to_string(), "none");
}

/// FR-148 D97 (R14) — the model's paths with noise, each on a 4 Mbit/s
/// link: the round trip, ms, and the path's noise N the probe is given.
/// Near the link the pipe grows F_max = (least + STANDING)/(least + N) a
/// round at most, N up to NOISE_CAP, and a delivery the pipe holds grows no
/// faster: 4.5 % at 150 ms with N 3 ms, 3.2 % with N 6 ms (the cap's 5 ms),
/// 4.0 % at 250 ms with none and 2.7 % with N 3 ms.
const NOISY_PATHS: [(u64, Option<u64>); 4] =
    [(150, Some(3)), (150, Some(6)), (250, None), (250, Some(3))];

/// A noisy path's cell, the stream at `share` % of the link.
fn on_a_noisy_path(rtt: u64, noise: Option<u64>, share: u64) -> Shape {
    Shape {
        stream_bps: payload_bps(4_000_000) * share / 100,
        noise: noise.map(ms),
        ..Shape::grid(4_000_000, rtt)
    }
}

/// The probe's line, and its closed rounds as it kept them: each one's
/// delivery over the link's, the pipe's growth at its close, and the
/// full-pipe rule's stalls and the full judgements in a row then.
fn noisy_line(shape: &Shape, o: &Outcome) -> String {
    let c = payload_bps(shape.bps) / 8;
    let mut before: Option<u64> = None;
    let rounds: Vec<String> = o
        .rounds
        .iter()
        .enumerate()
        .map(|(k, r)| {
            let grew = before.map_or("-".to_owned(), |p| {
                format!("{:+.1} %", (r.pipe as f64 / p as f64 - 1.0) * 100.0)
            });
            before = Some(r.pipe);
            format!(
                "{}: {:.3} C pipe {grew} stalled {} fulls {}",
                k + 1,
                r.delivered as f64 / c as f64,
                r.stalled,
                r.fulls
            )
        })
        .collect();
    format!(
        "{} N {:?}: {} | {}",
        describe(shape, o),
        shape.noise,
        o.probed
            .high_bps
            .map_or("no high edge".to_owned(), |h| format!(
                "high {:.3} C",
                h as f64 / 8.0 / c as f64
            )),
        rounds.join("; ")
    )
}

/// FR-148 D97 (R14 item 3) — a link with room is never shown full while its
/// pipe grows. Beside a stream at half the link and at 0.7 of it, on the
/// noisy paths, the pipe holds the delivery and grows it at the pipe's F,
/// F_max at most, round over round to the deadline: no closed round whose
/// delivery is under 0.95 C shows the link full (the full-pipe rule's
/// stalls at [`FULL_ROUNDS`]), and the probe never ends on a plateau under
/// 0.95 C. The model's queue stands over the slack at no judgement with
/// room, so no full judgement comes there and only the rule is read; on the
/// harness the full judgements came with room, of frames queued behind
/// themselves, and the rule alone refused them. With a fixed grain of 4 %
/// the rule read that growth as stalls wherever it ran under the grain, and
/// showed the link full at 0.83 C (150 ms, N 3 ms, round 4), at 0.83, 0.89
/// and 0.93 C (N 6 ms, rounds 4, 7 and 10) and at 0.89 C (250 ms, N 3 ms,
/// round 8). Read against the pipe's own growth ([`Beside::note_round`]),
/// no round under 0.95 C here stalls twice in a row.
#[test]
fn a_link_with_room_is_never_shown_full_while_its_pipe_grows() {
    let mut broken = Vec::new();
    for (rtt, noise) in NOISY_PATHS {
        for share in [50, 70] {
            let shape = on_a_noisy_path(rtt, noise, share);
            let o = run(&shape);
            let line = noisy_line(&shape, &o);
            println!("{line}");
            let c = payload_bps(shape.bps) / 8;
            let shown_full = o
                .rounds
                .iter()
                .any(|r| r.delivered < c * 95 / 100 && r.stalled >= FULL_ROUNDS);
            let p = &o.probed;
            let under = p.ended == Ended::Stop(Stop::Plateau)
                && p.high_bps.is_none_or(|h| h < 8 * c * 95 / 100);
            if shown_full || under {
                broken.push(line);
            }
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// FR-148 D97 (R14 item 3) — a full link is shown full within three rounds
/// of its pipe's stop, and the probe reads it. Beside a stream at 0.8 and
/// 0.9 of the link, on the noisy paths: the pipe's stop is the round after
/// the last that grew the pipe 2 % or more (under F_max − 1 on every path,
/// 2.7 % at the least); from the third round after it every closed round
/// shows the link full, so the plateau waits for its full judgements alone;
/// and the probe ends at the link, on a plateau whose edges are 0.95 C or
/// over, or on a floor there. With a fixed grain of 4 %, at 250 ms with no N
/// and the stream at 0.9 of the link, the pipe stopped at round 4, and the
/// rule, its delivery at the last growth left at round 2's 0.958 C, read
/// round 6's 0.998 C as a growth: shown full from round 4, then not at
/// rounds 6 and 7, and the plateau came at round 8. Read against the pipe's
/// own growth ([`Beside::note_round`]), the plateau comes there at round 6,
/// and at 7 with N 3 ms (6 with the fixed grain); at 150 ms with N 3 ms at
/// round 10 and 5 (8 and 4), the first reading being over the second and
/// third rounds. With N at the cap the full pipe's queue stands at the slack,
/// so at 0.9 of the link no full judgement comes and the probe ends on its
/// deadline at the link, with no high edge, under either rule.
#[test]
fn a_full_link_is_shown_full_within_three_rounds_of_its_pipe_s_stop() {
    let mut broken = Vec::new();
    for (rtt, noise) in NOISY_PATHS {
        for share in [80, 90] {
            let shape = on_a_noisy_path(rtt, noise, share);
            let o = run(&shape);
            let line = noisy_line(&shape, &o);
            println!("{line}");
            let c = payload_bps(shape.bps) / 8;
            // The index of the stop's round: the one after the last that
            // grew the pipe 2 % or more since the round before it.
            let stop = o
                .rounds
                .windows(2)
                .rposition(|w| w[1].pipe * 50 >= w[0].pipe * 51)
                .map_or(1, |i| i + 2);
            let late = o
                .rounds
                .iter()
                .skip(stop + 3)
                .any(|r| r.stalled < FULL_ROUNDS);
            let p = &o.probed;
            let reads_the_link = p.low_bps >= 8 * c * 95 / 100
                && match p.ended {
                    Ended::Stop(Stop::Plateau) => p.high_bps.is_some_and(|h| h >= 8 * c * 95 / 100),
                    Ended::Stop(Stop::Deadline | Stop::Budget) => p.floor_only,
                    _ => false,
                };
            if late || !reads_the_link {
                broken.push(format!("stop at round {}: {line}", stop + 1));
            }
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// FR-148 D97 (R16) — a probe on the link of
/// [`a_probe_s_low_edge_is_the_best_proof_it_holds_at_every_end`],
/// 1,000,000 B/s, whose stream delivered `shown` and two messages over the
/// clock's last second. Every 20 ms a step acknowledges `round` bytes and
/// leaves 10,000 B in flight, so each closes a round of 20 ms, and carries
/// `sample` where there is one: the bytes in flight its packet left with,
/// and its delay. It runs until it ends as `end`: on its budget, the padding
/// written at each step; on its deadline or a stall, a pending byte holding
/// the padding, and for the stall nothing acknowledged from the sixth step;
/// on the viewer or a loss at the sixth step; on `delay` and `plateau` as
/// its samples end it.
fn ended_as(
    shown: u64,
    round: u64,
    sample: Option<(u64, Duration)>,
    end: Ended,
) -> (Beside, Probed) {
    let mut b = Beside::new(
        1_200,
        Given {
            rate_bps: 8_000_000,
            delivered: (shown + 2 * MSG, Duration::from_secs(1)),
            ..given()
        },
    );
    b.step(ms(0), &acked(0), &gauges(10_000, 0), quiet(4_000));
    let held = u64::from(matches!(end, Ended::Stop(Stop::Deadline | Stop::Stall)));
    let (mut t, mut a) = (0, 0);
    loop {
        t += 20;
        let sixth = t >= 120;
        if !(sixth && end == Ended::Stop(Stop::Stall)) {
            a += round;
        }
        let mut g = Gauges {
            ack_delay_min: sample.map(|(_, delay)| delay),
            ack_sample_min: sample.map(|(inflight, delay)| AckSample { delay, inflight }),
            ..gauges(10_000, held)
        };
        let mut seen = quiet(4_000);
        if sixth && end == Ended::Event(Event::Viewer) {
            seen.events.viewer = true;
        }
        if sixth && end == Ended::Stop(Stop::Loss) {
            g.fast_retransmits = 1;
        }
        if let BesideStep::Stopped(p) = b.step(ms(t), &acked(a), &g, seen) {
            return (b, *p);
        }
        assert!(t < 3_000, "{end:?}: no end by {t} ms");
    }
}

/// FR-148 D97 (R16, red first) — a probe's low edge is the best proof it
/// holds, at every end: the most of J/(s + N)'s best sample
/// ([`Beside::judge`]) and what the path was shown to deliver, the stream
/// over the clock's newest window or the best closed round over its span,
/// each less two messages ([`Beside::note_round`]). Never `Train::best`, the
/// best round's raw delivery: its bytes hold the message the bottleneck
/// began before the round's first SACK and the one the receiver held at its
/// last, so it is no proof either way. On the harness a budget end's low
/// edge read it at 1.003 C under D96, over the link; near C, under D97
/// before this, at 0.943 to 0.966 C, where the same probes' J/(s + N) read
/// 0.961 to 0.970 C. Here the link is 1,000,000 B/s, C, and its rounds of
/// 20 ms acknowledge 22,400 B, the link's 20,000 B and the two messages:
/// 1,120,000 B/s raw (1.12 C), showing C. A probe that ends on its budget,
/// its deadline, a stall, the viewer, a loss or the delay stop read 1.12 C
/// as its low edge, over the link; one that plateaus read its samples' J/s
/// alone, 121,600 B/s for packets that left with 10,000 B in flight, under
/// what the rounds showed. With rounds of 21,000 B (1.05 C raw), a stream
/// and rounds that showed 930,000 B/s, and clean samples of packets that
/// left with 60,000 B in flight 61 ms before their SACK came, J/s
/// 944,262 B/s, the floors' low edge is the samples'. J ≤ C·s, so neither
/// proof passes C.
#[test]
fn a_probe_s_low_edge_is_the_best_proof_it_holds_at_every_end() {
    const C: u64 = 1_000_000;
    let over_the_slack = Duration::from_micros(62_500);
    let mut cases = Vec::new();
    for end in [
        Ended::Stop(Stop::Budget),
        Ended::Stop(Stop::Deadline),
        Ended::Stop(Stop::Stall),
        Ended::Event(Event::Viewer),
        Ended::Stop(Stop::Loss),
    ] {
        cases.push((C, 22_400, None, end));
        cases.push((930_000, 21_000, Some((60_000, ms(61))), end));
    }
    for (sample, end) in [
        (Some((10_000, ms(85))), Ended::Stop(Stop::Delay)),
        (Some((10_000, over_the_slack)), Ended::Stop(Stop::Plateau)),
    ] {
        cases.push((C, 22_400, sample, end));
    }
    for (sample, end) in [
        (Some((60_000, ms(85))), Ended::Stop(Stop::Delay)),
        (Some((62_000, over_the_slack)), Ended::Stop(Stop::Plateau)),
    ] {
        cases.push((930_000, 21_000, sample, end));
    }
    let mut broken = Vec::new();
    for (shown, round, sample, end) in cases {
        let (b, p) = ended_as(shown, round, sample, end);
        let proof = b.judged.unwrap_or(0).max(b.shown);
        let line = format!(
            "{} after {} rounds: low {} B/s, the raw round (Train::best) {} B/s, judged {:?}, \
             shown {} B/s, the proof {} B/s, high {:?}",
            p.ended.as_str(),
            p.rounds,
            p.low_bps / 8,
            b.train.best,
            b.judged,
            b.shown,
            proof,
            p.high_bps.map(|h| h / 8),
        );
        println!("{line}");
        assert_eq!(p.ended, end, "{line}");
        assert_eq!(
            (b.shown, b.train.best),
            (shown, rate(round, ms(20))),
            "{line}"
        );
        if p.low_bps != 8 * proof || p.low_bps > 8 * C {
            broken.push(line);
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// FR-148 D98 — the gap cells' link: 4 Mbit/s of SCTP payload, 500,000
/// bytes a second, under [`given`]'s least of 60 ms.
const GAP_LINK: u64 = 500_000;

/// FR-148 D98 — D95's bound on the pipe for a J the link carried. F·J is at
/// most (least + STANDING)/s times C·s, so the pipe is at most a message and
/// C over the least and STANDING: 1,200 + 35,000 bytes, as `pipe_bps` (over
/// the least and STANDING) 8 × 36,200 / 0.07 s.
const GAP_PIPE_BOUND_BPS: u64 = 4_137_142;

/// The gauges at a step that took a sample of `delay` whose packet left with
/// `lo` bytes in flight ahead of it (D95, R1‴: the association's pair), with
/// `inflight` out now and a frame's tail pending, so that the padding pauses
/// and no budget ends the probe: these cells read the judge.
fn read_at(lo: u64, delay: Duration, inflight: u64) -> Gauges {
    Gauges {
        ack_delay_min: Some(delay),
        ack_sample_min: Some(AckSample {
            delay,
            inflight: lo,
        }),
        ..gauges(inflight, MSG)
    }
}

/// The gauges at a step that took no acknowledgement.
fn nothing_at(inflight: u64) -> Gauges {
    gauges(inflight, MSG)
}

/// How a gap cell's acknowledgement clock stood.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gap {
    /// It ran: the control.
    Ran,
    /// For 100 ms nothing stepped, as on the harness, where the whole test
    /// process stood still: twice in one probe, 100.6 to 105.8 ms each.
    Process,
    /// For 100 ms the writer stepped and nothing came, as where a receiver
    /// or a return path stops in the field.
    Path,
}

/// One step of a gap cell at `t` ms with `a` bytes acknowledged since the
/// probe's start: `Some` once it stopped.
fn step_gap(b: &mut Beside, t: u64, a: u64, g: &Gauges) -> Option<Probed> {
    match b.step(ms(t), &acked(a), g, quiet(4_000)) {
        BesideStep::Stopped(p) => Some(*p),
        BesideStep::Write(_) => None,
    }
}

/// What a gap cell's probe read, and the rounds it had closed and the path's
/// shown delivery at its last step before the gap.
struct GapRead {
    probed: Probed,
    rounds: u32,
    shown: u64,
}

/// A stall of the acknowledgement clock by hand, on a 500,000 B/s link at a
/// least of 60 ms, from `b` after its first step with 34,500 bytes in flight.
/// The clock runs to 200 ms: two messages every 5 ms, each step's sample
/// 8 ms over the least with 34,500 bytes ahead (J/s 0.944 C); the pipe grows
/// to 34,244 bytes, under every one of those samples' lo, so none is a full
/// judgement. Then, but for the control, it stands 100 ms. At 300 ms the
/// SACKs the return held come in one step (a sample of 150 ms: its packet
/// left at 150 ms); at 340 ms the receiver's own, one return later (145 ms,
/// left at 195 ms); at 363 ms the sample of the packet that left at 300 ms,
/// the gap's end, stamped before the bunch was taken: 44,800 bytes ahead of
/// it, 42,400 of which the link had delivered in the gap, over 63 ms and an
/// empty queue: J/s 1.346 C, and the pipe would grow to 48,311 bytes. Then
/// the clock runs again: 6 ms over the least with 34,000 bytes ahead (J/s
/// 0.958 C), samples enough to judge twice. A viewer's event ends it at
/// 705 ms if nothing did before.
fn through_a_gap(mut b: Beside, gap: Gap) -> GapRead {
    let mut before = (b.train.rounds, b.shown);
    let probed = gap_walk(&mut b, gap, &mut before);
    GapRead {
        probed,
        rounds: before.0,
        shown: before.1,
    }
}

/// [`through_a_gap`]'s steps, to the stop; the rounds closed and the path's
/// shown delivery at the last step before the gap go in `before`.
fn gap_walk(b: &mut Beside, gap: Gap, before: &mut (u32, u64)) -> Probed {
    let (mut t, mut a) = (0_u64, 0_u64);
    while t < 200 {
        t += 5;
        a += 2 * MSG;
        if let Some(p) = step_gap(b, t, a, &read_at(34_500, ms(68), 34_500)) {
            return p;
        }
    }
    *before = (b.train.rounds, b.shown);
    if gap != Gap::Ran {
        if gap == Gap::Path {
            // The writer steps through the gap; a frame went out at its start.
            while t < 295 {
                t += 5;
                if let Some(p) = step_gap(b, t, a, &nothing_at(42_800)) {
                    return p;
                }
            }
        }
        // The gap's end: what the return held, in one step.
        a += 20 * MSG;
        if let Some(p) = step_gap(b, 300, a, &read_at(33_000, ms(150), 27_100)) {
            return p;
        }
        // The receiver's tail: what it held in the gap is acknowledged one
        // return later.
        t = 300;
        while t < 335 {
            t += 5;
            if let Some(p) = step_gap(b, t, a, &nothing_at(27_100)) {
                return p;
            }
        }
        a += 12 * MSG;
        if let Some(p) = step_gap(b, 340, a, &read_at(33_000, ms(145), 12_700)) {
            return p;
        }
        // The packet that left at the gap's end.
        a += 2 * MSG;
        if let Some(p) = step_gap(b, 363, a, &read_at(44_800, ms(63), 10_300)) {
            return p;
        }
        t = 363;
    }
    while t < 700 {
        t += 5;
        a += 2 * MSG;
        if let Some(p) = step_gap(b, t, a, &read_at(34_000, ms(66), 34_000)) {
            return p;
        }
    }
    probed(b.step(
        ms(t + 5),
        &acked(a),
        &nothing_at(34_000),
        Seen {
            frame: 4_000,
            events: Events {
                viewer: true,
                ..Events::default()
            },
        },
    ))
}

/// What a gap cell breaks: J's carried rate or a plateau's low edge over the
/// link, or the pipe past D95's bound for it; and the control not reading a
/// plateau, so that its readings would not be the link's.
fn gap_broken(gap: Gap, p: &Probed, line: &str) -> Vec<String> {
    let mut broken = Vec::new();
    if gap == Gap::Ran && p.ended != Ended::Stop(Stop::Plateau) {
        broken.push(format!(
            "the control reads no plateau, so the readings are not the link's: {line}"
        ));
    }
    if p.judged_bps.is_some_and(|j| j > 8 * GAP_LINK) {
        broken.push(format!("J's carried rate over the link: {line}"));
    }
    if p.ended == Ended::Stop(Stop::Plateau) && p.low_bps > 8 * GAP_LINK {
        broken.push(format!("a plateau's low edge over the link: {line}"));
    }
    if p.pipe_bps > GAP_PIPE_BOUND_BPS {
        broken.push(format!("the pipe past D95's bound for the link: {line}"));
    }
    broken
}

/// FR-148 D98 (red first) — a sample whose packet left while the
/// acknowledgement clock stood counts toward nothing: not J, not the pipe's
/// growth, not the low edge. On the harness a probe beside a stream read its
/// low edge at 1.345 C so: two stalls of the test process, about 100 ms
/// each, held the receiver's SACKs and the return's, and 51.9 kB of the
/// sample's 59.6 kB in flight had already crossed the bottleneck, 31.0 kB
/// that the receiver held and 20.9 kB late on the return (without them, J/s
/// 0.125 C). Here, by hand ([`through_a_gap`]), the gap's sample is J's
/// best, 1.346 C, and grows the pipe past D95's bound for the link, both
/// where nothing stepped in the gap (the harness's stall) and where the
/// writer stepped through it (the field's). The same probe with the clock
/// running reads a plateau at 0.958 C: the readings themselves are the
/// link's.
#[test]
fn a_sample_whose_packet_left_in_an_acknowledgement_gap_counts_toward_nothing() {
    let mut broken = Vec::new();
    for gap in [Gap::Ran, Gap::Process, Gap::Path] {
        let p = through_a_gap(started(34_500), gap).probed;
        let line = format!(
            "{gap:?}: {:?} after {:?}, low {} high {:?}, J {:?}, pipe {} bps",
            p.ended, p.duration, p.low_bps, p.high_bps, p.judged_bps, p.pipe_bps
        );
        println!("{line}");
        broken.extend(gap_broken(gap, &p, &line));
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// FR-148 D98 — a probe beside a still screen: the stream delivered two
/// messages over the clock's last second, so it showed nothing (`shown` 0),
/// and then the screen woke: a frame of 34,500 bytes in flight at the start.
fn beside_a_still_screen() -> Beside {
    let mut b = Beside::new(
        1_200,
        Given {
            rate_bps: 19_200,
            delivered: (2 * MSG, Duration::from_secs(1)),
            ..given()
        },
    );
    assert_eq!(b.shown, 0);
    assert_eq!(
        b.step(ms(0), &acked(0), &gauges(34_500, 0), quiet(4_000)),
        BesideStep::Write(0)
    );
    b
}

/// FR-148 D98 (red first) — beside a still screen, the gap comes after the
/// probe's own rounds showed a delivery. At the start nothing was shown, so a
/// gap's measure read at the start would stand over every stall for the
/// probe's life; the first two rounds close at 75 and 150 ms and show
/// 448,000 B/s, and the gap of [`through_a_gap`] comes in the third. Its
/// sample is J's best, 1.346 C, and grows the pipe past D95's bound, where
/// nothing stepped and where the writer stepped through it; with the clock
/// running the probe reads a plateau at the link.
#[test]
fn beside_a_still_screen_a_gap_after_its_first_rounds_counts_toward_nothing() {
    let mut broken = Vec::new();
    for gap in [Gap::Ran, Gap::Process, Gap::Path] {
        let r = through_a_gap(beside_a_still_screen(), gap);
        let p = &r.probed;
        let line = format!(
            "{gap:?}: rounds {} and shown {} B/s before the gap; {:?} after {:?}, low {} high {:?}, \
             J {:?}, pipe {} bps",
            r.rounds, r.shown, p.ended, p.duration, p.low_bps, p.high_bps, p.judged_bps, p.pipe_bps
        );
        println!("{line}");
        if r.rounds < 2 || r.shown == 0 {
            broken.push(format!(
                "the gap came before the third round, or with nothing shown: {line}"
            ));
        }
        broken.extend(gap_broken(gap, p, &line));
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// FR-148 D98 — a low-rate cell: `bps` at 80 ms, the stream at 0.8 of the
/// link, as the relay's near the link, so the pipe starts near what the link
/// carries over the least, and `gap` its stall ([`GapAt`]).
fn at_a_low_rate(bps: u64, gap: Option<GapAt>) -> Shape {
    Shape {
        stream_bps: payload_bps(bps) * 8 / 10,
        gap,
        ..Shape::grid(bps, 80)
    }
}

/// A stalled cell's line: the probe's, J and the low edge against C, the
/// stall, and the spacing of the writer's steps that took
/// acknowledgements: the longest that the stall or the least after it
/// touched, and the longest of the rest, with 16 packets at the path's shown
/// delivery at the stall.
fn stalled_line(shape: &Shape, o: &Outcome) -> String {
    let c = payload_bps(shape.bps);
    let p = &o.probed;
    let of_c = |bps: u64| format!("{:.3} C", bps as f64 / c as f64);
    let (mut stall_gap, mut clean_gap) = (Duration::ZERO, Duration::ZERO);
    for w in o.acks.windows(2) {
        let gap = w[1] - w[0];
        let touched = o
            .stalled
            .is_some_and(|s| w[1] >= s.from && w[0] <= s.from + s.len + o.given.least);
        if touched {
            stall_gap = stall_gap.max(gap);
        } else {
            clean_gap = clean_gap.max(gap);
        }
    }
    let stall = o.stalled.map_or("none".to_owned(), |s| {
        format!(
            "at {} ms in round {} for {:.1} ms, pipe {} B, shown {} (16 packets at it {:.1} ms)",
            s.from.as_millis(),
            s.rounds + 1,
            ms_f(s.len),
            s.pipe,
            of_c(s.shown * 8),
            ms_f(time_of(16 * MSG, s.shown)),
        )
    });
    format!(
        "{} | gap {:?} | J {} low {} pipe over the link's {} B | stall {stall} | steps that took \
         acks: the stall's longest spacing {:.1} ms, the rest's {:.1} ms",
        describe(shape, o),
        shape.gap,
        p.judged_bps.map_or("-".to_owned(), of_c),
        of_c(p.low_bps),
        o.over_link,
        ms_f(stall_gap),
        ms_f(clean_gap),
    )
}

/// FR-148 D98 — at 0.4 and 1 Mbit/s and 80 ms, beside a stream
/// at 0.8 of the link, a stall that holds about a pipe's worth of SACKs, the
/// shape of the harness's at a low rate: in the probe's second round the
/// acknowledgement clock stops for as long as the link takes to carry the
/// pipe, the receiver's arrivals and the return's SACKs held, with the
/// writer stepping through it (the field's) or standing too (the harness's).
/// J's carried rate and the low edge stay at the link or under, and the pipe
/// within what the link carries over the least, STANDING and a packet; the
/// control runs with no stall.
///
/// A guard, green on D97: at 0.4 Mbit/s the stall, 129 ms in the second
/// round, lifts J from 0.840 to 0.883 C where the writer steps through it,
/// and the budget ends the probe; at 1 Mbit/s a frame finds no room in the
/// stall where the writer steps (J 0.815 C), and the budget ends it where
/// the writer stands. The steps that took acknowledgements were 130 and 93
/// ms apart across the stall, and 69 and 26 ms at most elsewhere; 16
/// packets at the shown delivery are 523 and 201 ms.
#[test]
fn a_stall_that_holds_a_pipe_s_worth_of_sacks_at_a_low_rate_reads_within_the_link() {
    let mut broken = Vec::new();
    for bps in [400_000, 1_000_000] {
        for gap in [
            None,
            Some(GapAt {
                rounds: 1,
                receiver: true,
                writer: false,
            }),
            Some(GapAt {
                rounds: 1,
                receiver: true,
                writer: true,
            }),
        ] {
            let shape = at_a_low_rate(bps, gap);
            let o = run(&shape);
            let line = stalled_line(&shape, &o);
            println!("{line}");
            let c = payload_bps(bps);
            let p = &o.probed;
            if gap.is_some() && o.stalled.is_none() {
                broken.push(format!("the probe ended before its stall: {line}"));
            }
            if p.judged_bps.is_some_and(|j| j > c) {
                broken.push(format!("J's carried rate over the link: {line}"));
            }
            if p.low_bps > c {
                broken.push(format!("the low edge over the link: {line}"));
            }
            if o.over_link > 0 {
                broken.push(format!("the pipe over the link's: {line}"));
            }
        }
    }
    assert!(broken.is_empty(), "{broken:#?}");
}

/// The step at `t` ms that ends a probe on a viewer's event, `a` bytes
/// acknowledged: what it read.
fn viewer_at(b: &mut Beside, t: u64, a: u64) -> Probed {
    probed(b.step(
        ms(t),
        &acked(a),
        &nothing_at(34_500),
        Seen {
            frame: 4_000,
            events: Events {
                viewer: true,
                ..Events::default()
            },
        },
    ))
}

/// FR-148 D98 — a gap in the acknowledgement clock opens a window: at a step
/// that took acknowledgements more than G after the one before it, with
/// bytes in flight after that one. G is 16 packets at the 247,600 B/s shown
/// at the start, 77.544 ms: a gap of 77 ms opens none, one of 78 ms opens
/// one, from the step before it to a least (60 ms) after it, and one that
/// begins within it merges into it. The step's own sample counts toward
/// nothing: the gap's, J/s 1.346 C at [`GAP_LINK`] ([`through_a_gap`]),
/// moves neither J nor the pipe. The probe reads, for its line, the windows
/// opened, their length, overlaps once, the samples refused, and the
/// spacing of its steps.
#[test]
fn a_gap_in_the_acknowledgement_clock_opens_a_window_and_its_sample_counts_toward_nothing() {
    let mut b = started(34_500);
    assert_eq!(b.gap(), Some(Duration::from_micros(77_544)));
    let at = |lo, s| read_at(lo, ms(s), 34_500);
    assert_eq!(step_gap(&mut b, 10, 2 * MSG, &at(34_500, 68)), None);
    let (j, pipe) = (b.judged, b.pipe);
    assert_eq!(j, Some(rate(34_500 - 2 * MSG, ms(68))));
    // 77 ms: no window.
    assert_eq!(step_gap(&mut b, 87, 4 * MSG, &at(34_500, 68)), None);
    assert!(b.windows.is_empty(), "{:?}", b.windows);
    assert_eq!((b.opened, b.refused), (0, 0));
    // 78 ms: a window, from 87 ms to a least after 165 ms; its sample, a
    // packet that left at 102 ms, refused.
    assert_eq!(step_gap(&mut b, 165, 6 * MSG, &at(44_800, 63)), None);
    assert_eq!(b.windows, vec![(ms(87), ms(225))]);
    assert_eq!((b.opened, b.refused, b.judged, b.pipe), (1, 1, j, pipe));
    // 85 ms: a second window, from 165 ms, within the first: one window.
    assert_eq!(step_gap(&mut b, 250, 8 * MSG, &at(44_800, 63)), None);
    assert_eq!(b.windows, vec![(ms(87), ms(310))]);
    assert_eq!((b.opened, b.refused, b.judged, b.pipe), (2, 2, j, pipe));
    let p = viewer_at(&mut b, 255, 8 * MSG);
    assert_eq!(p.ended, Ended::Event(Event::Viewer));
    // The window to the stop, 168 ms; the steps 10, 77, 78, 85 and 5 ms
    // apart.
    assert_eq!((p.windows, p.windows_len, p.refused), (2, ms(168), 2));
    assert_eq!((p.step_p50, p.step_max), (ms(77), ms(85)));
}

/// FR-148 D98 — G is 16 packets at what the path was shown to deliver
/// (`shown`, as it stands), or 40 ms where that is less; and none while
/// nothing was shown, so beside a still screen no gap opens a window until
/// a round closes and shows a delivery. Here a gap of 290 ms with a frame in
/// flight, before any round: its sample counts.
#[test]
fn g_is_sixteen_packets_at_the_shown_delivery_or_40_ms_and_none_while_nothing_was_shown() {
    let mut b = started(34_500);
    assert_eq!(b.gap(), Some(Duration::from_micros(77_544)));
    b.shown = 448_000;
    assert_eq!(b.gap(), Some(Duration::from_micros(42_857)));
    b.shown = 600_000;
    assert_eq!(b.gap(), Some(GAP_FLOOR));
    b.shown = 0;
    assert_eq!(b.gap(), None);
    let mut b = beside_a_still_screen();
    assert_eq!(b.gap(), None);
    let at = |lo, s| read_at(lo, ms(s), 34_500);
    assert_eq!(step_gap(&mut b, 10, 2 * MSG, &at(34_500, 68)), None);
    assert_eq!(step_gap(&mut b, 300, 4 * MSG, &at(44_800, 63)), None);
    assert_eq!(b.train.rounds, 0);
    assert!(b.windows.is_empty(), "{:?}", b.windows);
    assert_eq!((b.opened, b.refused), (0, 0));
    assert_eq!(b.judged, Some(rate(44_800 - 2 * MSG, ms(63))));
}

/// FR-148 D98 — a sample whose packet was in flight across a window counts
/// toward nothing, whenever it left: before the window's start (its delay
/// holds the gap), or within the window, which ends a least after the
/// gap's last step; one that left at the window's end or after it counts.
/// Here the gap of 90 ms ends at 100 ms, its window from 10 to 160 ms: the
/// samples of the packets that left at 5 and 155 ms, either of which would
/// lift J and the pipe, move neither; the one that left at 161 ms does.
#[test]
fn a_sample_whose_packet_was_in_flight_across_a_window_counts_toward_nothing() {
    let mut b = started(34_500);
    let at = |lo, s| read_at(lo, ms(s), 34_500);
    assert_eq!(step_gap(&mut b, 10, 2 * MSG, &at(34_500, 68)), None);
    let (j, pipe) = (b.judged, b.pipe);
    assert_eq!(step_gap(&mut b, 100, 4 * MSG, &at(34_500, 68)), None);
    assert_eq!(b.windows, vec![(ms(10), ms(160))]);
    assert_eq!(b.refused, 1);
    // Left at 5 ms: J/s 480,000 B/s.
    assert_eq!(step_gap(&mut b, 150, 6 * MSG, &at(72_000, 145)), None);
    assert_eq!((b.refused, b.judged, b.pipe), (2, j, pipe));
    // Left at 155 ms: J/s 942,222 B/s.
    assert_eq!(step_gap(&mut b, 200, 8 * MSG, &at(44_800, 45)), None);
    assert_eq!((b.refused, b.judged, b.pipe), (3, j, pipe));
    assert!(b.crosses(ms(250), ms(91)), "left at 159 ms");
    assert!(
        !b.crosses(ms(250), ms(90)),
        "left at 160 ms, the window's end"
    );
    // Left at 161 ms: J/s 476,404 B/s, over the first sample's.
    assert_eq!(step_gap(&mut b, 250, 10 * MSG, &at(44_800, 89)), None);
    assert_eq!(b.refused, 3);
    assert_eq!(b.judged, Some(rate(44_800 - 2 * MSG, ms(89))));
    assert!(b.pipe > pipe, "{} over {pipe}", b.pipe);
}

/// FR-148 D98 — a closed round a window touched enters neither the path's
/// shown delivery, read over the round's own span, nor the full-pipe rule,
/// read over two rounds: its delivery holds the gap, and is neither a
/// growth nor a stall. The first two rounds close at 75 and 150 ms and show
/// 448,000 B/s (G 42.857 ms); a burst of 200,000 bytes leaves at 155 ms,
/// and the clock stands until a step takes 60,000 bytes and closes the
/// third round. After 42 ms, under G, the round shows 800,000 B/s and the
/// rule's first reading is 656,000 B/s over the second and third rounds.
/// After 45 ms a window opens from 155 to 260 ms, and neither counts; the
/// pipes the rule's next reading answers and what this round offered move
/// on all the same. The fourth round, from 200 ms, is touched too. The
/// fifth, from 320 ms, is not, and shows its delivery, but the rule's
/// reading over it and the fourth is skipped; the sixth's is its first.
#[test]
fn a_round_a_window_touched_enters_neither_the_shown_delivery_nor_the_full_pipe_rule() {
    let through = |gap: u64| {
        let mut b = started(34_500);
        let mut a = 0;
        for t in (5..=150).step_by(5) {
            a += 2 * MSG;
            assert_eq!(
                step_gap(&mut b, t, a, &read_at(34_500, ms(68), 34_500)),
                None
            );
        }
        assert_eq!((b.train.rounds, b.shown), (2, 448_000));
        assert_eq!(b.gap(), Some(Duration::from_micros(42_857)));
        a += 2 * MSG;
        assert_eq!(
            step_gap(&mut b, 155, a, &read_at(34_500, ms(68), 200_000)),
            None
        );
        let before = (b.closed_pipes, b.round_offer);
        a += 60_000;
        let g = read_at(34_500, ms(68), 140_000);
        assert_eq!(step_gap(&mut b, 155 + gap, a, &g), None);
        assert_eq!(b.train.rounds, 3);
        (b, a, before)
    };
    let (c, _, _) = through(42);
    assert!(c.windows.is_empty(), "{:?}", c.windows);
    assert_eq!((c.shown, c.followed), (800_000, 656_000));
    let (mut b, mut a, (pipes, offer)) = through(45);
    assert_eq!(b.windows, vec![(ms(155), ms(260))]);
    assert_eq!((b.shown, b.followed, b.stalled), (448_000, 0, 0));
    assert_eq!(b.closed_pipes, [pipes[1], b.pipe]);
    assert_ne!(b.round_offer, offer);
    let mut t = 200;
    for (rounds, closed, shown, followed) in [
        (4, 320, 448_000, 0),
        (5, 440, 1_180_000, 0),
        (6, 560, 1_180_000, 1_200_000),
    ] {
        while b.train.rounds < rounds {
            t += 5;
            a += 6_000;
            assert_eq!(
                step_gap(&mut b, t, a, &read_at(34_500, ms(68), 140_000)),
                None
            );
        }
        assert_eq!(
            (t, b.shown, b.followed, b.stalled),
            (closed, shown, followed, 0),
            "round {rounds}"
        );
    }
    assert_eq!(b.windows.len(), 1);
}

/// FR-148 D98 — the stall stop reads the gap that a step's acknowledgements
/// end, with what stood in flight before them. Where nothing stepped
/// through the gap, the step after it took acknowledgements, and read after
/// them the clock had never stood. 600 ms with 34,500 bytes in flight is
/// past its bound, 2 × (200 + 60) = 520 ms: a stall; 500 ms is not.
#[test]
fn the_stall_stop_reads_the_gap_a_step_s_acknowledgements_end() {
    for (gap, stall) in [(500, false), (600, true)] {
        let mut b = started(34_500);
        let g = read_at(34_500, ms(68), 34_500);
        assert_eq!(step_gap(&mut b, 50, 2 * MSG, &g), None);
        let p = step_gap(&mut b, 50 + gap, 4 * MSG, &g);
        assert_eq!(
            p.map(|p| p.ended),
            stall.then_some(Ended::Stop(Stop::Stall)),
            "{gap} ms"
        );
    }
}
