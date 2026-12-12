//! roomler (FR-148 P0): the association's congestion state, stored where it
//! changes and read without the association's lock.
//!
//! The acknowledgement clock (`delivery.rs`) says what the peer received.
//! These say why the sender sent what it did: the congestion window and the
//! slow start threshold, the peer's receive window, the bytes in flight and
//! the bytes waiting in the pending queue, the loss events (fast
//! retransmissions and T3-rtx expiries), and how long the peer took to
//! acknowledge the newest chunk a SACK newly acknowledged. Each is one relaxed
//! store, add or min, where the association already holds its lock; the
//! pending bytes where the pending queue counts its own bytes. One more,
//! stored once when the association is made, says what one DATA chunk
//! carries, so a writer can size a message to one packet. Nothing in the
//! association reads them back, so a reader changes nothing it sends: the
//! twin test in `association_internal_test.rs` shows it packet by packet.
//!
//! roomler (FR-148 P4b-1, D55): one more counts the FORWARD TSN packets sent,
//! for O-k's measure of the deadline-limited channel.
//!
//! roomler (FR-148 P3-3, D95): one more keeps the acknowledgement delay's
//! sample whole, [`AckSample`]: the delay of the newest chunk a SACK newly
//! acknowledged, of those sent once, and the bytes in flight once that chunk
//! had left, both of one chunk and both from its first transmission. The
//! least of them since a reader's last take is one word, so a delay is never
//! paired with another chunk's in flight.
//!
//! roomler (FR-148 D96): one more keeps the same least sample in a second
//! word, which only its own take resets ([`GaugeReader::take_span`]): the
//! probe session's, once a span at rest. The two takes take nothing from each
//! other, so the delivery sampler's stays the one take of the first.

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use portable_atomic::{AtomicU32, AtomicU64};

/// An acknowledgement delay not taken yet, or none since the last take.
const NONE: u64 = u64::MAX;

/// The gauges, kept by the association under its lock and by the pending
/// queue.
#[derive(Debug)]
pub(crate) struct GaugeCounters {
    cwnd: AtomicU32,
    ssthresh: AtomicU32,
    rwnd: AtomicU32,
    inflight_bytes: AtomicU64,
    pending_bytes: AtomicU64,
    fast_retransmits: AtomicU64,
    t3_expiries: AtomicU64,
    /// roomler (FR-148 P4b-1, D55).
    forward_tsns: AtomicU64,
    /// Microseconds; [`NONE`] before the first.
    ack_delay_us: AtomicU64,
    /// Microseconds; [`NONE`] when none came since the reader's last take.
    ack_delay_min_us: AtomicU64,
    /// roomler (FR-148 P3-3, D95): the [`AckSample`] with the least delay
    /// since the reader's last take, packed ([`pack`]); [`NONE`] when none
    /// came since.
    ack_sample_min: AtomicU64,
    /// roomler (FR-148 D96): the [`AckSample`] with the least delay since
    /// the last [`GaugeReader::take_span`], packed as `ack_sample_min` is and
    /// fed by the same SACKs; [`NONE`] when none came since. `take` and
    /// `peek` never touch it.
    span_sample_min: AtomicU64,
    /// Bytes of user data one DATA chunk carries; stored once.
    max_payload: AtomicU32,
}

impl Default for GaugeCounters {
    fn default() -> Self {
        Self {
            max_payload: AtomicU32::new(0),
            cwnd: AtomicU32::new(0),
            ssthresh: AtomicU32::new(0),
            rwnd: AtomicU32::new(0),
            inflight_bytes: AtomicU64::new(0),
            pending_bytes: AtomicU64::new(0),
            fast_retransmits: AtomicU64::new(0),
            t3_expiries: AtomicU64::new(0),
            forward_tsns: AtomicU64::new(0),
            ack_delay_us: AtomicU64::new(NONE),
            ack_delay_min_us: AtomicU64::new(NONE),
            ack_sample_min: AtomicU64::new(NONE), // roomler (FR-148 P3-3)
            span_sample_min: AtomicU64::new(NONE), // roomler (FR-148 D96)
        }
    }
}

impl GaugeCounters {
    /// The windows and the bytes in flight, as the association holds them
    /// now: after a SACK, a send, the handshake's INIT ACK and a T3-rtx
    /// expiry, the places that change them.
    pub(crate) fn store_windows(&self, cwnd: u32, ssthresh: u32, rwnd: u32, inflight: usize) {
        self.cwnd.store(cwnd, Ordering::Relaxed);
        self.ssthresh.store(ssthresh, Ordering::Relaxed);
        self.rwnd.store(rwnd, Ordering::Relaxed);
        self.inflight_bytes
            .store(inflight as u64, Ordering::Relaxed);
    }

    /// What one DATA chunk carries, which the association fixes when it is
    /// made.
    pub(crate) fn set_max_payload(&self, n: u32) {
        self.max_payload.store(n, Ordering::Relaxed);
    }

    /// `n` bytes of user data queued to send.
    pub(crate) fn on_pending(&self, n: usize) {
        self.pending_bytes.fetch_add(n as u64, Ordering::Relaxed);
    }

    /// `n` bytes of user data popped from the queue to be sent.
    pub(crate) fn on_popped(&self, n: usize) {
        self.pending_bytes.fetch_sub(n as u64, Ordering::Relaxed);
    }

    /// One chunk fast-retransmitted, where the association's stats count it.
    pub(crate) fn on_fast_retransmit(&self) {
        self.fast_retransmits.fetch_add(1, Ordering::Relaxed);
    }

    /// One T3-rtx expiry, where the association's stats count it.
    pub(crate) fn on_t3_expiry(&self) {
        self.t3_expiries.fetch_add(1, Ordering::Relaxed);
    }

    /// roomler (FR-148 P4b-1, D55): one FORWARD TSN packet sent.
    pub(crate) fn on_forward_tsn(&self) {
        self.forward_tsns.fetch_add(1, Ordering::Relaxed);
    }

    /// How long the newest chunk one SACK newly acknowledged, of those sent
    /// once, took from its send to that SACK.
    pub(crate) fn on_ack_delay(&self, delay: Duration) {
        let us = u64::try_from(delay.as_micros()).map_or(NONE - 1, |us| us.min(NONE - 1));
        self.ack_delay_us.store(us, Ordering::Relaxed);
        self.ack_delay_min_us.fetch_min(us, Ordering::Relaxed);
    }

    /// roomler (FR-148 P3-3, D95): the same SACK's sample whole: that
    /// chunk's `delay`, and the bytes in flight once it had left, its own
    /// among them, `inflight`. One `fetch_min` of one word keeps the least
    /// delay's pair; roomler (FR-148 D96): one more keeps it in the span's
    /// word.
    pub(crate) fn on_ack_sample(&self, delay: Duration, inflight: u64) {
        let word = pack(delay, inflight);
        self.ack_sample_min.fetch_min(word, Ordering::Relaxed);
        // roomler (FR-148 D96): the same sample, in the span's word.
        self.span_sample_min.fetch_min(word, Ordering::Relaxed);
    }

    /// roomler (FR-148 D96): the least sample since this take last ran,
    /// taken: the span's word alone ([`GaugeReader::take_span`]).
    pub(crate) fn take_span(&self) -> Option<AckSample> {
        unpack(self.span_sample_min.swap(NONE, Ordering::Relaxed))
    }

    /// The gauges now; `take` resets the least acknowledgement delay, and
    /// its sample (roomler, FR-148 P3-3).
    pub(crate) fn read(&self, take: bool) -> Gauges {
        let min = if take {
            self.ack_delay_min_us.swap(NONE, Ordering::Relaxed)
        } else {
            self.ack_delay_min_us.load(Ordering::Relaxed)
        };
        // roomler (FR-148 P3-3, D95): one word, so one chunk's pair.
        let sample = if take {
            self.ack_sample_min.swap(NONE, Ordering::Relaxed)
        } else {
            self.ack_sample_min.load(Ordering::Relaxed)
        };
        let us = |v: u64| (v != NONE).then_some(Duration::from_micros(v));
        Gauges {
            max_payload: self.max_payload.load(Ordering::Relaxed),
            cwnd: self.cwnd.load(Ordering::Relaxed),
            ssthresh: self.ssthresh.load(Ordering::Relaxed),
            rwnd: self.rwnd.load(Ordering::Relaxed),
            inflight_bytes: self.inflight_bytes.load(Ordering::Relaxed),
            pending_bytes: self.pending_bytes.load(Ordering::Relaxed),
            fast_retransmits: self.fast_retransmits.load(Ordering::Relaxed),
            t3_expiries: self.t3_expiries.load(Ordering::Relaxed),
            forward_tsns: self.forward_tsns.load(Ordering::Relaxed),
            ack_delay: us(self.ack_delay_us.load(Ordering::Relaxed)),
            ack_delay_min: us(min),
            ack_sample_min: unpack(sample), // roomler (FR-148 P3-3)
        }
    }
}

/// roomler (FR-148 P3-3, D95): an [`AckSample`] as one word, its delay's
/// microseconds in the high 32 bits and its bytes in flight in the low 32,
/// each saturated, the delay under `u32::MAX` (71 minutes) so that no sample
/// is [`NONE`]. The least word is the least delay's, and of two equal delays
/// the one with less in flight.
fn pack(delay: Duration, inflight: u64) -> u64 {
    const MOST_US: u64 = u32::MAX as u64 - 1;
    let us = u64::try_from(delay.as_micros()).map_or(MOST_US, |us| us.min(MOST_US));
    (us << 32) | inflight.min(u64::from(u32::MAX))
}

/// roomler (FR-148 P3-3, D95): the [`AckSample`] a word holds; `None` for
/// [`NONE`].
fn unpack(word: u64) -> Option<AckSample> {
    (word != NONE).then(|| AckSample {
        delay: Duration::from_micros(word >> 32),
        inflight: word & u64::from(u32::MAX),
    })
}

/// roomler (FR-148 P3-3, D95): one acknowledgement sample, both halves of
/// one chunk at one instant: the newest chunk one SACK newly acknowledged, of
/// those sent once (Karn), as the gauges' `ack_delay` reads it.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AckSample {
    /// From the chunk's first transmission to that SACK.
    pub delay: Duration,
    /// The bytes of user data in flight once the chunk had left: those sent
    /// and not yet acknowledged (cumulatively or in a gap block) ahead of it
    /// at its first transmission, the instant `delay` runs from, and its own.
    /// Chunks marked for retransmission and abandoned ones not yet passed by
    /// the cumulative point are among them, as the inflight queue counts
    /// them. Saturates at `u32::MAX`.
    pub inflight: u64,
}

/// One reading of an association's gauges. Each field is what the association
/// last stored; the fields are not one consistent snapshot.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Gauges {
    /// Bytes of user data one DATA chunk carries: the path MTU less the
    /// common and DATA chunk headers, fixed when the association is made.
    pub max_payload: u32,
    /// The congestion window, bytes.
    pub cwnd: u32,
    /// The slow start threshold, bytes. 0 until the peer's INIT ACK sets it to
    /// the peer's receive window, so 0 on an association its peer's COOKIE
    /// ECHO established, until a loss sets it.
    pub ssthresh: u32,
    /// The peer's receive window, less what is in flight, bytes. 0 until the
    /// peer's INIT ACK or first SACK says it.
    pub rwnd: u32,
    /// Bytes of user data sent and not yet acknowledged.
    pub inflight_bytes: u64,
    /// Bytes of user data written and not yet sent, over every stream.
    pub pending_bytes: u64,
    /// Chunks fast-retransmitted since the association began.
    pub fast_retransmits: u64,
    /// T3-rtx expiries since the association began.
    pub t3_expiries: u64,
    /// roomler (FR-148 P4b-1, D55): FORWARD TSN packets sent since the
    /// association began.
    pub forward_tsns: u64,
    /// The latest acknowledgement delay: from the send of the newest chunk a
    /// SACK newly acknowledged, among the chunks it acknowledged that were
    /// sent once (Karn), to that SACK. A browser's delayed acknowledgement is
    /// in it. `None` before the first.
    pub ack_delay: Option<Duration>,
    /// The least of those delays since this reader last took the gauges;
    /// `None` when no SACK gave one since.
    pub ack_delay_min: Option<Duration>,
    /// roomler (FR-148 P3-3, D95): of those SACKs' samples, the one with the
    /// least delay, whole: its delay, and the bytes in flight once its chunk
    /// had left ([`AckSample`]); never one chunk's delay with another's in
    /// flight. `None` when no SACK gave one since. Its delay is
    /// `ack_delay_min` over the same SACKs; the two are taken one after the
    /// other, so a SACK between the two can fall in one take's least delay
    /// and the next take's sample.
    pub ack_sample_min: Option<AckSample>,
}

/// A handle onto one association's [`Gauges`]. It keeps the gauges alive, and
/// nothing else of the association.
#[derive(Debug, Clone)]
pub struct GaugeReader(Arc<GaugeCounters>);

impl GaugeReader {
    pub(crate) fn new(counters: Arc<GaugeCounters>) -> Self {
        Self(counters)
    }

    /// The gauges now, lock-free. The least acknowledgement delay is the
    /// reader's to take: this take resets it, so it covers the SACKs since the
    /// previous take, and a second reader of the same association would take
    /// from the first. Its sample, `ack_sample_min`, is taken with it
    /// (roomler, FR-148 P3-3). A reader that only looks uses
    /// [`GaugeReader::peek`].
    pub fn take(&self) -> Gauges {
        self.0.read(true)
    }

    /// roomler (FR-148 O10): the gauges now, lock-free, as [`GaugeReader::take`]
    /// reads them, but resetting nothing: the least acknowledgement delay stays
    /// for the next take, so a reader that only looks takes nothing from the
    /// one that takes.
    pub fn peek(&self) -> Gauges {
        self.0.read(false)
    }

    /// roomler (FR-148 D96): the [`AckSample`] with the least delay since the
    /// previous `take_span`, taken: a word of its own, fed by the same SACKs
    /// as `ack_sample_min` and packed as it is, which [`GaugeReader::take`]
    /// and [`GaugeReader::peek`] never touch, and which touches neither. Its
    /// one taker is the probe session, once a span at rest. `None` when no
    /// SACK gave one since.
    pub fn take_span(&self) -> Option<AckSample> {
        self.0.take_span()
    }

    /// Whether `self` and `other` read the same association.
    pub fn same(&self, other: &GaugeReader) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

/// roomler (FR-148 D96): the span's word and its take.
#[cfg(test)]
mod span_word_test {
    use super::*;

    const MS: Duration = Duration::from_millis(1);

    fn gauges() -> (Arc<GaugeCounters>, GaugeReader) {
        let counters = Arc::new(GaugeCounters::default());
        (Arc::clone(&counters), GaugeReader::new(counters))
    }

    /// The least sample across the SACKs since a take lands in each word,
    /// whole: of two equal delays, the one with less in flight.
    #[test]
    fn the_least_across_sacks_lands_in_each_word() {
        let (counters, reader) = gauges();
        assert_eq!(reader.take_span(), None);
        assert_eq!(reader.take().ack_sample_min, None);
        for (delay, inflight) in [(30, 9_000), (12, 4_000), (25, 1_200), (12, 2_400)] {
            counters.on_ack_sample(delay * MS, inflight);
        }
        let least = Some(AckSample {
            delay: 12 * MS,
            inflight: 2_400,
        });
        assert_eq!(reader.take().ack_sample_min, least);
        assert_eq!(reader.take_span(), least);
        assert_eq!(reader.take_span(), None, "the take reset it");
    }

    /// The two takes are independent: the delivery sampler's take, and a
    /// peek, leave the span's word; the span's take leaves `ack_sample_min`.
    #[test]
    fn a_take_of_one_word_leaves_the_other() {
        let (counters, reader) = gauges();
        counters.on_ack_sample(20 * MS, 3_000);
        counters.on_ack_sample(15 * MS, 6_000);
        let delay = |g: Gauges| g.ack_sample_min.map(|s| s.delay);
        assert_eq!(delay(reader.take()), Some(15 * MS));
        assert_eq!(delay(reader.take()), None);
        counters.on_ack_sample(18 * MS, 1_200);
        assert_eq!(delay(reader.peek()), Some(18 * MS));
        // The span's word holds its least since its own last take, over the
        // delivery take between.
        assert_eq!(
            reader.take_span(),
            Some(AckSample {
                delay: 15 * MS,
                inflight: 6_000
            })
        );
        assert_eq!(reader.take_span(), None);
        assert_eq!(
            delay(reader.take()),
            Some(18 * MS),
            "the span's take left it"
        );
        counters.on_ack_sample(40 * MS, 100);
        assert_eq!(delay(reader.peek()), Some(40 * MS));
        assert_eq!(delay(reader.take()), Some(40 * MS));
        assert_eq!(reader.take_span().map(|s| s.delay), Some(40 * MS));
    }
}
