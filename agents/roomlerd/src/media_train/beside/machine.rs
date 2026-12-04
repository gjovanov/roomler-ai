// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! The machine beside a stream alone, on readings made up by hand, and on a
//! packet model of a link that it drives tick by tick. These are CI's gates
//! (D44): nothing here waits on a clock.

use std::collections::VecDeque;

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

/// 2 Mbit/s of stream over a least of 60 ms, toward 8 Mbit/s: a first
/// target of 312,500 B/s, whose pipe over 70 ms is 21,875 bytes.
fn given() -> Given {
    Given {
        rate_bps: 2_000_000,
        least: ms(60),
        top_bps: 8_000_000,
    }
}

const FIRST_TARGET: u64 = 312_500;
const FIRST_PIPE: u64 = 21_875;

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

fn sampled(inflight: u64, delay: Duration) -> Gauges {
    Gauges {
        ack_delay_min: Some(delay),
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
        BesideStep::Stopped(p) => p,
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
    let b = started(0);
    assert_eq!(b.cap(), FIRST_PIPE + 4_000);
    assert_eq!(
        b.pace(),
        Some(Pace {
            share: WHOLE,
            cap: Some(FIRST_PIPE + 4_000)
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

/// D94 P3-2 item 5: padding keeps what is in flight within the target's pipe,
/// and the cap leaves the frame's room above it.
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
    assert_eq!(b.cap(), FIRST_PIPE + 16_000);
    assert!(b.fits(16_000, FIRST_PIPE));
    assert!(!b.fits(16_001, FIRST_PIPE));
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
            return Some(p);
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
            BesideStep::Stopped(p),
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
            break p;
        }
    };
    assert_eq!(p.padding_bytes, 0);
    assert_eq!((p.ended, p.floor_only), (Ended::Stop(Stop::Deadline), true));
    assert!(p.duration < DEADLINE, "{:?}", p.duration);
    assert!(p.duration + DEADLINE_LEAD >= DEADLINE, "{:?}", p.duration);
}

/// The per-probe budget (P3's design §2.1): the target curve's surplus over
/// the rounds to the top, at most D38's.
#[test]
fn the_padding_budget_is_the_targets_surplus_up_to_the_top() {
    // 2 Mbit/s to 6 at 100 ms: five rounds, 144.6 kB.
    let b = padding_budget(250_000, 750_000, ms(100));
    assert!((144_000..145_000).contains(&b), "{b}");
    // 0.4 Mbit/s to 0.8 at 250 ms: four rounds, 41.7 kB, inside P-f's 64 kB.
    let b = padding_budget(50_000, 100_000, ms(250));
    assert!((41_000..42_000).contains(&b), "{b}");
    // A top under the start: one round's surplus.
    assert_eq!(padding_budget(250_000, 0, ms(60)), bytes_in(62_500, ms(70)));
    // Never more than D38's budget.
    assert_eq!(padding_budget(6_250_000, u64::MAX, ms(250)), BUDGET);
}

#[test]
fn a_spent_padding_budget_ends_it_with_a_floor() {
    // A top at the stream's rate: one round's surplus, 4,375 bytes, three
    // messages.
    let mut b = Beside::new(
        1_200,
        Given {
            top_bps: 2_000_000,
            ..given()
        },
    );
    assert_eq!(b.budget(), 4_375);
    b.step(ms(0), &acked(0), &gauges(0, 0), quiet(4_000));
    let mut written = 0;
    let mut t = 0;
    let p = loop {
        t += 1;
        match b.step(ms(t), &acked(0), &gauges(written, 0), quiet(4_000)) {
            BesideStep::Write(n) => written += n,
            BesideStep::Stopped(p) => break p,
        }
    };
    assert_eq!((p.ended, p.floor_only), (Ended::Stop(Stop::Budget), true));
    assert_eq!(p.padding_bytes, 3 * MSG);
    assert_eq!(p.wire_bytes, 3 * (MSG + PACKET_OVERHEAD));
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
/// at once, in the order it was written (no congestion window, no pacer
/// tokens: the probe's rules do not read them); a bottleneck of `bps` (wire
/// bits a second) serialises each packet, the payload and SCTP's 28 bytes,
/// after the one before, and drops at its tail a packet that would wait more
/// than `queue`; each way takes `one_way`; the viewer acknowledges every
/// second packet at once and a lone one after [`DELAYED_ACK`], each SACK
/// carrying the delay of the newest packet it acknowledges; a packet lost
/// is reported as a fast retransmission by the first arrival after it.
mod model {
    use super::*;

    #[derive(Debug, Clone, Copy)]
    pub(super) struct Packet {
        pub(super) at: Duration,
        pub(super) len: u64,
        pub(super) wait: Duration,
        pub(super) arrives: Option<Duration>,
        pub(super) padding: bool,
    }

    #[derive(Debug, Clone, Copy)]
    enum Back {
        Sack {
            at: Duration,
            bytes: u64,
            delay: Duration,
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

    pub(super) struct Link {
        bps: u64,
        one_way: Duration,
        queue: Duration,
        /// Written, not yet sent: each message's bytes, and whether it is
        /// padding.
        pending: VecDeque<(u64, bool)>,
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
    }

    impl Link {
        pub(super) fn new(bps: u64, one_way: Duration, queue: Duration) -> Self {
            Self {
                bps,
                one_way,
                queue,
                pending: VecDeque::new(),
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
            }
        }

        pub(super) fn write(&mut self, bytes: u64, padding: bool) {
            let mut left = bytes;
            while left > 0 {
                let len = left.min(MSG);
                self.pending.push_back((len, padding));
                left -= len;
            }
        }

        pub(super) fn pending_bytes(&self) -> u64 {
            self.pending.iter().map(|&(len, _)| len).sum()
        }

        /// Whether a frame's bytes wait in the pending queue.
        pub(super) fn frame_waits(&self) -> bool {
            self.pending.iter().any(|&(_, padding)| !padding)
        }

        fn inflight(&self) -> u64 {
            self.sent - self.acked
        }

        /// Sends what the cap lets out at `now`.
        pub(super) fn send(&mut self, now: Duration, cap: Option<u64>) {
            while let Some(&(len, padding)) = self.pending.front() {
                if cap.is_some_and(|c| self.inflight() >= c) {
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
                });
            }
        }

        /// Everything that happened by `now`: the viewer's arrivals and
        /// SACKs, in time order, and what reached the agent.
        pub(super) fn advance(&mut self, now: Duration) {
            loop {
                let next = self.log.get(self.rx).map(|p| p.arrives);
                if let Some(None) = next {
                    self.gap = true;
                    self.rx += 1;
                    continue;
                }
                let arrival = next.flatten().filter(|&t| t <= now);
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
            while self.back.front().is_some_and(|b| b.at() <= now) {
                match self.back.pop_front() {
                    Some(Back::Sack { bytes, delay, .. }) => {
                        self.acked += bytes;
                        self.delay_min = Some(self.delay_min.map_or(delay, |d| d.min(delay)));
                    }
                    Some(Back::Loss { .. }) => self.fast_retransmits += 1,
                    None => {}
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
                });
            }
        }

        /// The gauges as the probe reads them: the least delay since the
        /// last read is taken.
        pub(super) fn gauges(&mut self) -> Gauges {
            Gauges {
                fast_retransmits: self.fast_retransmits,
                ack_delay_min: self.delay_min.take(),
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
/// offered in it, and how long it ran.
#[derive(Debug, Clone, Copy)]
struct Kept {
    target: u64,
    offered: u64,
    span: Duration,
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
}

/// The stream alone for 3 s, then the probe beside it until it stops.
fn run(shape: &Shape) -> Outcome {
    const WARM: u64 = 3_000;
    let mut link = model::Link::new(shape.bps, shape.rtt / 2, shape.queue);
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
    let given = Given {
        rate_bps: (link.delivery().acked_bytes - acked_at_2s) * 8,
        least: least.expect("the stream's samples"),
        top_bps: shape.top_bps,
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
    let mut t = WARM;
    let probed = loop {
        link.advance(ms(t));
        // The writer steps the machine every `tick`; the link and the
        // stream go on every millisecond.
        if (t - WARM).is_multiple_of(shape.tick) {
            let g = link.gauges();
            let d = link.delivery();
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
            if b.train.rounds != before.0 {
                rounds.push(Kept {
                    target: before.1,
                    offered: b.round_offered - before.2,
                    span: b.train.round.at - before.3,
                });
            }
            match step {
                BesideStep::Write(n) => link.write(n, true),
                BesideStep::Stopped(p) => break p,
            }
        }
        if t.is_multiple_of(every) {
            link.write(frame, false);
        }
        link.send(ms(t), b.pace().and_then(|p| p.cap));
        if link.frame_waits() {
            no_room = true;
            frames_held += 1;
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

/// The grid's push-backs read the link, so P-a is proven and not skipped:
/// every cell at 2 Mbit/s and at 8 Mbit/s under 250 ms ends on `delay` or
/// `loss`. The other three end on their budget with a floor within 20 % of
/// the link, P-a's margin. At 0.4 Mbit/s a standing queue is 10 ms and one message's
/// serialisation, 34.6 ms, and the per-probe budget is spent before the
/// queue stands so long (at 20 ms the planned rounds' surplus is 15.8 kB).
/// At 8 Mbit/s and 250 ms D38's 512 KiB is spent first, as the open train
/// nearly spends it there (D66: 523,200 B).
#[test]
fn the_grid_pushes_back() {
    for bps in [400_000, 2_000_000, 8_000_000] {
        for rtt in [20, 80, 250] {
            let shape = Shape::grid(bps, rtt);
            let o = run(&shape);
            let floors = bps == 400_000 && rtt < 250 || bps == 8_000_000 && rtt == 250;
            if floors {
                let c = payload_bps(bps);
                assert!(
                    o.probed.floor_only && o.probed.low_bps.abs_diff(c) <= c / 5,
                    "{}",
                    describe(&shape, &o)
                );
            } else {
                assert!(o.probed.ended.is_push_back(), "{}", describe(&shape, &o));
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
#[test]
fn a_step_longer_than_a_message_of_the_target_still_tops_up_to_it() {
    let o = assert_shape(Shape {
        tick: 2,
        ..Shape::grid(8_000_000, 80)
    });
    assert!(o.probed.ended.is_push_back(), "{:?}", o.probed.ended);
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
