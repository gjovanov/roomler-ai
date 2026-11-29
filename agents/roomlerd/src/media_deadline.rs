// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-148 P4b-3 (D55) — the agent's half of the deadline-limited video
//! channel: which of a session's two video channels a frame goes on, and
//! whether it goes at all. FR-148 P4b-6 (D76) — a frame rides
//! `video-deadline` only if no frame predicts from it.
//!
//! A framed session's viewer opens two video channels (FR-148 P4b-2):
//! `video-bytes`, ordered and reliable, and `video-deadline` beside it,
//! unordered with `maxRetransmits: 0`. On `video-deadline` a lost chunk is
//! abandoned (FR-148 P4b-1) and its frame is gone, so only a frame the
//! decoder can do without goes there: every frame a decoder needs rides the
//! reliable, ordered channel end to end, whatever carries either end. Both
//! send tasks (the VP9-444 pump's and the FFmpeg pump's) reach either channel
//! only through a [`Lane`]:
//!
//! | Piece | Rule |
//! |---|---|
//! | the frame's kind (`FrameKind`) | from its record's flags byte: bit 0 a key frame, bit 1 a discardable frame, one no other frame predicts from (FR-148 P4b-6). A key frame with bit 1 is a key frame. A key frame, and a delta without bit 1, is a referenced frame |
//! | a referenced frame | on `video-bytes`, under every value of the switch: never dropped for its age, and it asks for nothing |
//! | a discardable frame | under `on`, on `video-deadline` when the viewer's newest `rc:decodestat` declared `lanes` of 2 or more ([`ViewerRelayReport::declared`]), the session framed its chunks, the channel is stashed and open, and its stream is marked; else on `video-bytes` |
//! | the deadline D ([`DEADLINE`]) | under `on`, a discardable frame older than D at its road, counted from its hand-off to the send task, is dropped whole, on either road, and nothing is asked: no frame needs it. A frame begun is finished |
//! | one `frame_seq` space | every frame the lane writes or drops takes the next number, on either channel |
//! | the mark | under `on`, once per stream, at the first discardable frame that wants `video-deadline`: `RTCSctpTransport::mark_deadline_stream` (FR-148 P4b-1), on the channel's id, which the vendored webrtc's accept path sets to its stream's (FR-148 P4b). Refused (no association, the slot held, no such stream), the frame rides `video-bytes`, a line names each reason once until a mark is accepted, and the mark is tried again at the next discardable frame that wants the channel |
//! | the class ([`Pump::read`]) | read from the selected pair, at the pump's start and at each 5 s transport re-check, never from `detect_constrained_transport`'s 3 s default, with the viewer's newest report of its own relay (FR-148 P4b-3b, D58: `rc:decodestat`'s `relay`, kept in [`ViewerRelayReport`]); [`TcpEnd::of`] names the end that holds a TCP leg. Both are facts on the lines, and decide nothing |
//! | the key frame rule ([`KeyframeGate`], FR-148 P4b-4) | under `on`, while the lane's discardable frames ride `video-deadline`, the viewer's `rc:keyframe` passes only once [`kf_gap`] has passed since the session's last key frame written (or since the gate's last grant, if later): `max(MIN_KF_GAP, 8 × kf_bytes / (KF_SHARE × rate))`, `kf_bytes` in bytes and `rate` in bit/s. A refused ask is owed, never forgotten: the first frame after the gap opens grants it (after rc.130's gap alone once the discardable frames have left `video-deadline`), and a key frame written answers it. Everywhere else the gate is rc.130's 500 ms gap, grant for grant |
//! | `shadow` | the rule runs and does not act: the lines and counts say the road `on` would give each discardable frame and the frames D would drop there, the key frame rule's counts included; every write and every grant is `off`'s, byte for byte |
//!
//! The switch is `ROOMLERD_VIDEO_DEADLINE`, or the config key
//! `video_deadline` (`off` · `shadow` · `on`; unset or anything else is
//! `off`, the kill value), read once per pump beside `ROOMLERD_PATH_MODEL`'s
//! read (`media_delivery::DeliverySampler::from_env`). Under `off` a send
//! task's writes, numbers and holds are today's: the lane takes
//! `video-bytes`' stash as the send task took it, and holds it through the
//! frame's chunked send as the send task's `if let` did (FR-65's `dc_lock`).
//!
//! The lines: `video channel: none -> video-bytes (carrier=<class>,
//! frame_seq=1, held_ms=0, dropped=0, tcp_end=<end>)` at a send task's first
//! frame; `video channel: discardable frames <from> -> <to> (carrier=<class>,
//! frame_seq=<n>, tcp_end=<end>)`, with `declared` and `open`, at its first
//! discardable frame and at each change of their road (`none` as `<from>` at
//! the first); each with `(shadow)` after `channel` for what `on` would do;
//! one when the stream's mark is refused, once per reason, and one when it is
//! marked after refusals; and the class line, with `viewer_relay` and
//! `tcp_end`, when a read changes the class, the report or the end that holds
//! the TCP leg. `carrier` is the agent's own class. The counts go on the
//! `path delivery` line (FR-148 P0) under `shadow` and `on`, and after them
//! FR-148 P4b-4's: the viewer's key frame asks over the line, the refusals by
//! the 500 ms gap and by the rule, the owed asks granted, and the rule's gap
//! at the line.
//!
//! FR-148 P4b-5a — the key frame ledger closes that line, from the pump's
//! start, under `shadow` and `on`: the key frames written whole by channel
//! (the send task tells the lane, [`Lane::written`]), and the viewer's newest
//! count of the key frames it completed whole (`rc:decodestat`'s `kf`, kept
//! in [`ViewerRelayReport`]); O20 read the two against each other. FR-148
//! P4b-6 — after them, the discardable frames written whole by channel, and
//! the ones D dropped. And the first write after a still stretch, a second or
//! more with no lane write from the end of the last write's sends, writes
//! [`WAKE_LINE`] with the gauges a look reads then, and the first key frame
//! after a wake on a delta [`WAKE_KEY_LINE`] (D60). Nothing they count or read
//! changes a road, a drop, an ask or a write.

use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, LazyLock, Mutex, PoisonError, Weak};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::sctp::association::gauges::{GaugeReader, Gauges};
use webrtc::sctp_transport::{DeadlineMarkRefusal, RTCSctpTransport};

use crate::session_carrier::{OverlayPath, PairView, RelayTransport, SessionCarrier};
use crate::session_telemetry::{KeyframeRefusal, KeyframeSplit, SessionCounters};

/// The switch, `ROOMLERD_VIDEO_DEADLINE`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Shadow,
    On,
}

impl Mode {
    pub fn word(self) -> &'static str {
        match self {
            Mode::Off => "off",
            Mode::Shadow => "shadow",
            Mode::On => "on",
        }
    }
}

/// The switch, read once per pump, beside `ROOMLERD_PATH_MODEL`'s read
/// (`media_delivery::DeliverySampler::from_env`). A set variable wins over the
/// config key `video_deadline`.
pub fn mode() -> Mode {
    mode_of(tunnel_core::env::node_env("VIDEO_DEADLINE").as_deref())
}

/// `shadow` and `on` as written; unset or any other value is `off`.
pub fn mode_of(value: Option<&str>) -> Mode {
    match value {
        Some("shadow") => Mode::Shadow,
        Some("on") => Mode::On,
        _ => Mode::Off,
    }
}

/// `video-bytes`: ordered and reliable, the channel every DC session has.
pub const BYTES_LABEL: &str = "video-bytes";

/// `video-deadline`: unordered with `maxRetransmits: 0`, opened beside
/// `video-bytes` on a framed session (FR-148 P4b-2). Matched by equality.
pub const DEADLINE_LABEL: &str = "video-deadline";

/// A session's two video channels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Channel {
    Bytes,
    Deadline,
}

impl Channel {
    pub fn label(self) -> &'static str {
        match self {
            Channel::Bytes => BYTES_LABEL,
            Channel::Deadline => DEADLINE_LABEL,
        }
    }

    /// FR-148 P4b-5a — its place in a pair of counts: `video-bytes` first.
    fn index(self) -> usize {
        match self {
            Channel::Bytes => 0,
            Channel::Deadline => 1,
        }
    }
}

/// D (FR-148 O-b): the oldest a discardable frame may be at its road, from
/// its hand-off to the send task. Older, it is dropped whole (FR-148 P4b-6: on
/// either channel; until then, any frame on `video-deadline`).
pub const DEADLINE: Duration = Duration::from_millis(300);

/// FR-148 P4b-6 — a frame as its record's flags byte names it to the lane: a
/// key frame (bit 0), a delta a later frame predicts from, or a discardable
/// delta (bit 1), one no later frame predicts from. A key frame and a delta
/// without bit 1 are referenced frames. Bit 0 wins: a key frame with bit 1
/// set is a key frame, and no key frame is discardable.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FrameKind {
    Key,
    Delta,
    Discardable,
}

impl FrameKind {
    /// The kind of a record as `frame_video_bytes` framed it.
    fn of(wire: &[u8]) -> Self {
        if crate::peer::video_bytes_is_keyframe(wire) {
            FrameKind::Key
        } else if crate::peer::video_bytes_is_discardable(wire) {
            FrameKind::Discardable
        } else {
            FrameKind::Delta
        }
    }

    fn is_key(self) -> bool {
        self == FrameKind::Key
    }

    fn is_discardable(self) -> bool {
        self == FrameKind::Discardable
    }
}

/// A key frame, or a referenced delta: the frames every send task made
/// before FR-148 P4b-6.
impl From<bool> for FrameKind {
    fn from(keyframe: bool) -> Self {
        match keyframe {
            true => FrameKind::Key,
            false => FrameKind::Delta,
        }
    }
}

/// The carrier of a session's selected pair, as a pump reads it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CarrierClass {
    /// No pair selected, or one whose carrier this end cannot read: the far
    /// end's relay, a relay whose gather left no stamp, a mesh pair the overlay
    /// said nothing about.
    Unknown,
    /// host · srflx · prflx, not over the mesh.
    Direct,
    /// The agent's own TURN allocation, over UDP.
    TurnUdp,
    /// The agent's own TURN allocation, over TCP.
    TurnTcp,
    /// The agent's own TURN allocation, over TLS over TCP.
    TurnTls,
    /// Over the mesh, whose tier for the peer is `Direct`.
    MeshDirect,
    /// Over the mesh, whose tier for the peer is anything but `Direct`.
    MeshRelay,
}

impl CarrierClass {
    /// Every class, in the order of its code.
    pub const ALL: [CarrierClass; 7] = [
        CarrierClass::Unknown,
        CarrierClass::Direct,
        CarrierClass::TurnUdp,
        CarrierClass::TurnTcp,
        CarrierClass::TurnTls,
        CarrierClass::MeshDirect,
        CarrierClass::MeshRelay,
    ];

    pub fn word(self) -> &'static str {
        match self {
            CarrierClass::Unknown => "unknown",
            CarrierClass::Direct => "direct",
            CarrierClass::TurnUdp => "turn_udp",
            CarrierClass::TurnTcp => "turn_tcp",
            CarrierClass::TurnTls => "turn_tls",
            CarrierClass::MeshDirect => "mesh_direct",
            CarrierClass::MeshRelay => "mesh_relay",
        }
    }

    /// TCP somewhere on the agent's own leg: the lines' `tcp_end=agent`.
    pub fn is_tcp(self) -> bool {
        matches!(
            self,
            CarrierClass::TurnTcp | CarrierClass::TurnTls | CarrierClass::MeshRelay
        )
    }

    fn code(self) -> u8 {
        self as u8
    }

    fn of_code(code: u8) -> Self {
        Self::ALL
            .get(usize::from(code))
            .copied()
            .unwrap_or(CarrierClass::Unknown)
    }
}

/// FR-148 P4b-3b (D58) — what carries the viewer's own relay, as its
/// `rc:decodestat` reports it in `relay`: the `relayProtocol` of the local
/// candidate of the pair the browser selected, when that candidate is a relay.
/// The agent cannot read the far end's leg itself ([`class_of`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerRelay {
    Udp,
    Tcp,
    Tls,
}

impl ViewerRelay {
    /// `relay` on one `rc:decodestat`, by exact equality with `udp`, `tcp` or
    /// `tls`. Anything else, a non-string or an absent key included, is no
    /// report.
    pub fn of_decodestat(val: &serde_json::Value) -> Option<Self> {
        match val.get("relay").and_then(serde_json::Value::as_str) {
            Some("udp") => Some(ViewerRelay::Udp),
            Some("tcp") => Some(ViewerRelay::Tcp),
            Some("tls") => Some(ViewerRelay::Tls),
            _ => None,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            ViewerRelay::Udp => "udp",
            ViewerRelay::Tcp => "tcp",
            ViewerRelay::Tls => "tls",
        }
    }

    /// TCP, or TLS over TCP: the viewer's leg to its relay is TCP.
    pub fn is_tcp(self) -> bool {
        matches!(self, ViewerRelay::Tcp | ViewerRelay::Tls)
    }

    /// A report's word in the class line, `none` without one.
    fn word_of(report: Option<Self>) -> &'static str {
        report.map_or("none", Self::word)
    }

    fn code(report: Option<Self>) -> u8 {
        match report {
            None => 0,
            Some(ViewerRelay::Udp) => 1,
            Some(ViewerRelay::Tcp) => 2,
            Some(ViewerRelay::Tls) => 3,
        }
    }

    fn of_code(code: u8) -> Option<Self> {
        match code {
            1 => Some(ViewerRelay::Udp),
            2 => Some(ViewerRelay::Tcp),
            3 => Some(ViewerRelay::Tls),
            _ => None,
        }
    }
}

/// FR-148 P4b-3b (D58) — the end of the selected pair that holds a TCP leg:
/// the lines' `tcp_end`. P4b-3's pick read it; since P4b-6 it is a fact on the
/// lines, and decides nothing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TcpEnd {
    None,
    Agent,
    Viewer,
    Both,
}

impl TcpEnd {
    /// The agent's own class, and the viewer's newest report where it counts:
    /// on a pair selected off the mesh (`off_mesh`). On the mesh the agent's
    /// own read decides and the report is ignored, because the browser names
    /// its local candidate there `prflx` (FR-148 §15, M0R).
    pub fn of(class: CarrierClass, off_mesh: bool, viewer: Option<ViewerRelay>) -> Self {
        Self::of_legs(
            class.is_tcp(),
            off_mesh && viewer.is_some_and(ViewerRelay::is_tcp),
        )
    }

    fn of_legs(agent: bool, viewer: bool) -> Self {
        match (agent, viewer) {
            (false, false) => TcpEnd::None,
            (true, false) => TcpEnd::Agent,
            (false, true) => TcpEnd::Viewer,
            (true, true) => TcpEnd::Both,
        }
    }

    pub fn word(self) -> &'static str {
        match self {
            TcpEnd::None => "none",
            TcpEnd::Agent => "agent",
            TcpEnd::Viewer => "viewer",
            TcpEnd::Both => "both",
        }
    }
}

/// FR-148 P4b-3b — set in a pump's read, beside the agent's own class, when
/// the viewer's report names a TCP leg that counts ([`TcpEnd::of`]), so the
/// send task's lane takes both from one load.
const VIEWER_TCP: u8 = 0x80;

/// A pump's read as its lane takes it: the agent's own class, and the end
/// that holds the TCP leg.
fn read_code(class: CarrierClass, end: TcpEnd) -> u8 {
    match end {
        TcpEnd::Viewer | TcpEnd::Both => class.code() | VIEWER_TCP,
        TcpEnd::None | TcpEnd::Agent => class.code(),
    }
}

fn read_of(code: u8) -> (CarrierClass, TcpEnd) {
    let class = CarrierClass::of_code(code & !VIEWER_TCP);
    (
        class,
        TcpEnd::of_legs(class.is_tcp(), code & VIEWER_TCP != 0),
    )
}

/// The class of a selected pair: the pair, what carries the agent's own relay
/// for it (the carrier line's `relay_transport`), whether it rides the mesh,
/// and what the overlay said about the remote's peer (`None` when nothing
/// could be learned).
pub fn class_of(
    pair: &PairView,
    relay: RelayTransport,
    rides: bool,
    overlay: Option<&OverlayPath>,
) -> CarrierClass {
    if rides {
        // `overlay_remote_is_relay_tier`'s rule (peer.rs): any tier but
        // `Direct` is a relay.
        return match overlay {
            Some(OverlayPath::Direct) => CarrierClass::MeshDirect,
            Some(OverlayPath::Relay(_) | OverlayPath::Other(_)) => CarrierClass::MeshRelay,
            None => CarrierClass::Unknown,
        };
    }
    match crate::session_carrier::carrier_on(pair, false, None) {
        SessionCarrier::Direct => CarrierClass::Direct,
        SessionCarrier::Turn | SessionCarrier::TurnLocal => match relay {
            RelayTransport::Udp => CarrierClass::TurnUdp,
            RelayTransport::Tcp => CarrierClass::TurnTcp,
            RelayTransport::Tls => CarrierClass::TurnTls,
            // The far end's relay (the agent's own candidate is none), or one
            // whose gather left no stamp: what carries it is not known here.
            RelayTransport::NoRelay | RelayTransport::Unknown => CarrierClass::Unknown,
        },
        _ => CarrierClass::Unknown,
    }
}

/// The class of the pair selected now, and whether it is off the mesh (FR-148
/// P4b-3b: where the viewer's report counts): `unknown` and not, while none
/// is. On the pump's own path: a prflx remote's read waits for nothing (#3259).
async fn class_now(pc: &RTCPeerConnection) -> (CarrierClass, bool) {
    let Some((pair, relay, rides)) =
        crate::session_carrier::nominated_pair(pc, Duration::ZERO, Duration::ZERO).await
    else {
        return (CarrierClass::Unknown, false);
    };
    // As the carrier line reads it: the ICE agent's read under `route`, the
    // remote's range otherwise.
    let rides = rides.unwrap_or_else(|| crate::peer::addr_is_overlay_range(&pair.remote_addr));
    let overlay = if rides {
        crate::session_carrier::overlay_path(&pair.remote_addr).await
    } else {
        None
    };
    (class_of(&pair, relay, rides, overlay.as_ref()), !rides)
}

/// rc.130, rc.217 — the least gap between two key frames a session forces on
/// request.
pub const MIN_KF_GAP: Duration = Duration::from_millis(500);

/// FR-148 P4b-4 (D55's Recovery, O6) — the share of the path's rate a
/// session's forced key frames may take on `video-deadline`: recovery costs at
/// most a quarter of the path, and AC24's bound is this rule's rate.
pub const KF_SHARE: f64 = 0.25;

/// FR-148 P4b-4 (D55) — the least time from a session's last key frame to a
/// forced recovery one under the rule: `max(MIN_KF_GAP, 8 × kf_bytes /
/// (KF_SHARE × rate))`, with `kf_bytes` the size of the last key frame
/// written, in bytes, and `rate` the path's, in bit/s ([`kf_rate`]). Before
/// the first key frame, or with no rate, [`MIN_KF_GAP`] alone.
pub fn kf_gap(kf_bytes: Option<u64>, rate_bps: Option<u64>) -> Duration {
    let cost = match (kf_bytes, rate_bps) {
        (Some(bytes), Some(rate)) if rate > 0 => {
            let secs = bytes as f64 * 8.0 / (KF_SHARE * rate as f64);
            Duration::try_from_secs_f64(secs).unwrap_or(Duration::MAX)
        }
        _ => Duration::ZERO,
    };
    cost.max(MIN_KF_GAP)
}

/// FR-148 P4b-4 (D59) — the rate [`kf_gap`] divides by, bit/s: the in-flight
/// budget's when this association's own figures gave it
/// (`media_inflight::Budget::rate_measured`), the encoder's current target
/// otherwise, and `None` with neither.
pub fn kf_rate(measured_bps: Option<u64>, target_bps: Option<u32>) -> Option<u64> {
    measured_bps
        .filter(|&r| r > 0)
        .or_else(|| target_bps.filter(|&t| t > 0).map(u64::from))
}

/// FR-148 P4b-4 (D59) — where a session's key frame rule stands, as its lane
/// last said: the switch's value as the pump read it, and whether the lane's
/// discardable frames ride `video-deadline` (FR-148 P4b-6; under `shadow`,
/// whether `on`'s would).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Scope {
    pub mode: Mode,
    pub deadline: bool,
}

impl Scope {
    /// Under `off`, and before any lane has said anything: rc.130's gate.
    pub const TODAY: Scope = Scope {
        mode: Mode::Off,
        deadline: false,
    };

    /// The rule acts on the viewer's asks: `on`, the lane's discardable
    /// frames on `video-deadline`.
    fn acts(self) -> bool {
        self.mode == Mode::On && self.deadline
    }

    /// Under `shadow`, the rule would act: `on`'s lane would put its
    /// discardable frames on `video-deadline`.
    fn shadows(self) -> bool {
        self.mode == Mode::Shadow && self.deadline
    }
}

/// What an ask got from the gate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Answer {
    /// It passed, and set the flag.
    Granted,
    /// Refused while the rule acts, by the 500 ms gap or by the rule's, and
    /// owed: the first frame after the gap opens grants it, unless a key
    /// frame is written before.
    Owed,
    /// Refused by rc.130's gap, outside the rule's scope, and forgotten.
    Refused,
}

/// One world's grants and its owed ask: the session's own, or under `shadow`
/// those `on` would have had.
#[derive(Clone, Copy, Debug, Default)]
struct World {
    /// When an ask last passed. rc.130's gap runs from it.
    granted: Option<Instant>,
    /// FR-148 P4b-4 — the one owed ask (asks coalesce, as the flag does):
    /// when the oldest still owed was refused.
    owed: Option<Instant>,
}

impl World {
    /// The world after an ask at `now`: one that passed is its last grant and
    /// grants the owed ask too (true when one was owed); one refused while
    /// the rule acts (`rule`) is owed.
    fn answered(&mut self, verdict: Result<(), KeyframeRefusal>, rule: bool, now: Instant) -> bool {
        match verdict {
            Ok(()) => {
                self.granted = Some(now);
                self.owed.take().is_some()
            }
            Err(_) => {
                if rule {
                    self.owed.get_or_insert(now);
                }
                false
            }
        }
    }
}

#[derive(Debug)]
struct GateState {
    /// The session's grants, and under `on` its owed ask.
    real: World,
    /// Under `shadow`: the grants and the owed ask `on` would have had.
    shadow: World,
    /// What the session's lane last said ([`Scope::TODAY`] before it said).
    scope: Scope,
    /// FR-148 P4b-4 (D59) — the last key frame the session's send task wrote,
    /// on either channel and whatever asked for it: when, and its record's
    /// size.
    key: Option<(Instant, u64)>,
}

impl GateState {
    /// Whether `world` lets an ask through at `now`. rc.130: once
    /// [`MIN_KF_GAP`] has passed since its last grant. Under the rule (`rule`):
    /// once [`kf_gap`] has passed since the later of its last grant and the
    /// last key frame written, so a grant whose key frame is still on its way
    /// is never granted again. Refused, by what: the 500 ms gap, or the rule's
    /// cost past it.
    fn verdict(
        &self,
        world: &World,
        rule: bool,
        rate_bps: Option<u64>,
        now: Instant,
    ) -> Result<(), KeyframeRefusal> {
        let since = match rule {
            true => world.granted.max(self.key.map(|(at, _)| at)),
            false => world.granted,
        };
        let Some(since) = since else {
            return Ok(());
        };
        let waited = now.saturating_duration_since(since);
        if waited < MIN_KF_GAP {
            Err(KeyframeRefusal::Gap)
        } else if rule && waited < kf_gap(self.key.map(|(_, bytes)| bytes), rate_bps) {
            Err(KeyframeRefusal::Rule)
        } else {
            Ok(())
        }
    }

    /// `world` owes an ask, and its gap has opened at `now`: the rule's while
    /// it acts (`rule`), rc.130's once the lane's discardable frames have left
    /// `video-deadline`.
    fn owes(&self, world: &World, rule: bool, rate_bps: Option<u64>, now: Instant) -> bool {
        world.owed.is_some() && self.verdict(world, rule, rate_bps, now).is_ok()
    }
}

/// rc.130 — a session's gate for forced key frames: the viewer's
/// `rc:keyframe` goes through it, and from FR-148 P4b-4 the send tasks' lanes
/// tell it of each frame. The flag it sets coalesces (a pump forces at most
/// one IDR per encode however often it is set), and the gap bounds a
/// misbehaving or old controller to one forced IDR per [`MIN_KF_GAP`], so a
/// resync storm cannot pile the largest frames onto a congested link.
///
/// FR-148 P4b-4 (D55's Recovery, D59): under `on`, while the session's lane
/// puts its discardable frames on `video-deadline` (FR-148 P4b-6), the gap is
/// [`kf_gap`], counted from the last key frame written (or the last grant, if
/// later), and a refused ask is owed instead of forgotten: the lane's next
/// frame after the gap opens grants it ([`Self::on_frame`]). Everywhere else
/// the gate is rc.130's, grant for grant; under `shadow` it also keeps the
/// grants and the owed ask `on` would have had, for N12's counts.
///
/// FR-148 P4b-6: the viewer is the only asker. The lane asked too until then,
/// after a frame D dropped on `video-deadline` and for a switch's own key
/// frame (P4b-4b); a referenced frame now never leaves `video-bytes`, so
/// neither has a cause.
#[derive(Debug)]
pub struct KeyframeGate {
    requested: Arc<AtomicBool>,
    state: Mutex<GateState>,
    /// FR-148 P4b-4 — the rate the rule divides by, bit/s, as the pump last
    /// read it ([`kf_rate`]); 0 for none.
    rate_bps: AtomicU64,
}

impl KeyframeGate {
    /// The gate over `requested`, the flag the pumps poll before each encode.
    pub fn new(requested: Arc<AtomicBool>) -> Self {
        Self {
            requested,
            state: Mutex::new(GateState {
                real: World::default(),
                shadow: World::default(),
                scope: Scope::TODAY,
                key: None,
            }),
            rate_bps: AtomicU64::new(0),
        }
    }

    /// The viewer's ask, now: whether it passed. FR-135 R0 (N12) counts every
    /// ask, and whether it was let through; FR-148 P4b-4 counts it as the
    /// viewer's, and by what refused it.
    pub fn ask(&self, session_id: ObjectId) -> bool {
        self.ask_at(session_id, Instant::now())
    }

    fn ask_at(&self, session_id: ObjectId, now: Instant) -> bool {
        self.answer(session_id, now) == Answer::Granted
    }

    fn answer(&self, session_id: ObjectId, now: Instant) -> Answer {
        let rate = self.rate();
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let scope = st.scope;
        let acts = scope.acts();
        let real = st.verdict(&st.real, acts, rate, now);
        let real_paid = st.real.answered(real, acts, now);
        // The world `on` would have had follows every ask under every value,
        // so under `shadow` it is `on`'s from the session's first ask; N12's
        // split reads it there.
        let rule = scope.shadows();
        let would = st.verdict(&st.shadow, rule, rate, now);
        let would_paid = st.shadow.answered(would, rule, now);
        let (counted, paid) = match scope.mode {
            Mode::Shadow => (would, would_paid),
            Mode::Off | Mode::On => (real, real_paid),
        };
        drop(st);
        let answer = match real {
            Ok(()) => Answer::Granted,
            Err(_) if acts => Answer::Owed,
            Err(_) => Answer::Refused,
        };
        let n12 = crate::session_telemetry::counters(session_id);
        n12.note_keyframe_ask(answer == Answer::Granted);
        n12.note_keyframe_split(counted.err());
        if paid {
            n12.note_keyframe_owed_grant();
        }
        match answer {
            Answer::Granted => {
                self.requested.store(true, Relaxed);
                n12.note_keyframe();
            }
            Answer::Owed => n12.note_keyframe_owed(),
            Answer::Refused => {}
        }
        answer
    }

    /// FR-148 P4b-4 — a frame the session's lane was handed, its road decided
    /// at `now`: the rule's scope after it, and the size of the key frame it
    /// wrote, if it wrote one. A key frame written, whatever asked for it,
    /// starts the rule's gap again and answers the owed ask. Any other frame
    /// grants the owed ask once the gap has opened: checked here, at each
    /// frame, with no timer, so a session with no frames costs nothing.
    pub fn on_frame(
        &self,
        session_id: ObjectId,
        now: Instant,
        scope: Scope,
        key_written: Option<u64>,
    ) {
        let rate = self.rate();
        let mut st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        st.scope = scope;
        if let Some(bytes) = key_written {
            st.key = Some((now, bytes));
            st.real.owed = None;
            st.shadow.owed = None;
            return;
        }
        // Only an ask the rule refused is ever owed, so under `off` and
        // `shadow`, and before the lane's discardable frames first reach
        // `video-deadline`, nothing is granted here.
        let real = st.owes(&st.real, scope.acts(), rate, now);
        if real {
            st.real.answered(Ok(()), scope.acts(), now);
        }
        let would = scope.mode == Mode::Shadow && st.owes(&st.shadow, scope.shadows(), rate, now);
        if would {
            st.shadow.answered(Ok(()), scope.shadows(), now);
        }
        drop(st);
        if real || would {
            let n12 = crate::session_telemetry::counters(session_id);
            n12.note_keyframe_owed_grant();
            if real {
                self.requested.store(true, Relaxed);
                n12.note_keyframe();
            }
        }
    }

    /// FR-148 P4b-4 — the rate the rule divides by, as the pump reads it at
    /// its budget's step ([`Counters::note_rate`]).
    pub fn set_rate(&self, rate_bps: Option<u64>) {
        self.rate_bps.store(rate_bps.unwrap_or(0), Relaxed);
    }

    fn rate(&self) -> Option<u64> {
        Some(self.rate_bps.load(Relaxed)).filter(|&r| r > 0)
    }

    /// FR-148 P4b-4 — the rule's gap as it stands: [`kf_gap`] of the last key
    /// frame written and the rate the pump last handed over. It spaces forced
    /// key frames only in the rule's scope; the `path delivery` line reads it.
    pub fn gap(&self) -> Duration {
        let rate = self.rate();
        let st = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        kf_gap(st.key.map(|(_, bytes)| bytes), rate)
    }
}

/// What a session's pumps and its control channel share: the session's
/// `video-deadline` once the viewer opened one, its key frame gate, and the
/// viewer's reports (FR-148 P4b-3b): of its own relay, of the key frames it
/// completed, and of whether it orders frames from two channels.
pub struct Session {
    deadline: tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>,
    gate: Arc<KeyframeGate>,
    viewer_relay: Arc<ViewerRelayReport>,
}

static SESSIONS: LazyLock<Mutex<HashMap<ObjectId, Weak<Session>>>> =
    LazyLock::new(Default::default);

impl Session {
    /// A session's, found by its id while the returned `Arc` lives. A later
    /// peer of the same session replaces an earlier one's.
    pub fn register(session_id: ObjectId, keyframe_requested: Arc<AtomicBool>) -> Arc<Self> {
        let session = Arc::new(Self {
            deadline: tokio::sync::Mutex::new(None),
            gate: Arc::new(KeyframeGate::new(keyframe_requested)),
            viewer_relay: Arc::default(),
        });
        let mut all = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        all.retain(|_, s| s.strong_count() > 0);
        all.insert(session_id, Arc::downgrade(&session));
        session
    }

    /// The session's, while its peer lives.
    pub fn of(session_id: ObjectId) -> Option<Arc<Self>> {
        let all = SESSIONS.lock().unwrap_or_else(PoisonError::into_inner);
        all.get(&session_id).and_then(Weak::upgrade)
    }

    /// The viewer's `video-deadline`, as it opened.
    pub async fn stash(&self, dc: Arc<RTCDataChannel>) {
        *self.deadline.lock().await = Some(dc);
    }

    /// The session's key frame gate.
    pub fn gate(&self) -> Arc<KeyframeGate> {
        Arc::clone(&self.gate)
    }

    /// FR-148 P4b-3b — the session's slot for the viewer's report of its own
    /// relay, which the control channel writes.
    pub fn viewer_relay(&self) -> Arc<ViewerRelayReport> {
        Arc::clone(&self.viewer_relay)
    }
}

/// FR-148 P4b-3b (D58) — a session's newest report of the viewer's own relay
/// (`rc:decodestat`'s `relay`), with its arrival time. The control channel
/// writes it and the pumps read it with the class. Each `rc:decodestat`
/// overwrites it, so one without the key clears it, and it has no age bound:
/// it holds until the next `rc:decodestat` replaces it. It keeps nothing until
/// a pump under `shadow` or `on` serves the session ([`Pump::start`]), so
/// under `off` nothing is kept.
///
/// FR-148 P4b-5a — beside it, the newest `kf` a report carried: the key
/// frames the viewer completed whole on `video-bytes` and on
/// `video-deadline`, from its session's start ([`Self::kf`]). A report
/// without the key, or with one that is not two counts, leaves the last, so a
/// line reads the newest count the viewer sent; kept under the same rule.
///
/// FR-148 P4b-6 (R-9) — and the newest report's declaration, `lanes`
/// ([`Self::declared`]): read from every `rc:decodestat`, as `relay` is, so
/// one without the key undeclares; kept under the same rule.
#[derive(Debug, Default)]
pub struct ViewerRelayReport {
    kept: AtomicBool,
    newest: Mutex<Option<(ViewerRelay, Instant)>>,
    kf: Mutex<Option<(u64, u64)>>,
    /// FR-148 P4b-6 (R-9) — the newest report's declaration, `lanes` of 2
    /// or more ([`Self::declared`]).
    lanes: AtomicBool,
    /// FR-148 P4b-6 step 6e — the temporal-layer switch of the newest pump
    /// that serves the session ([`Self::hold`]), which a report that stops
    /// declaring blocks.
    switch: Mutex<Option<Layering>>,
}

impl ViewerRelayReport {
    /// One `rc:decodestat`, as the control channel received it. FR-148 P4b-6
    /// step 6e — one that stops declaring `lanes` blocks layering here
    /// ([`Block::Undeclared`]), before the pump's next encode.
    pub fn note(&self, val: &serde_json::Value) {
        self.note_at(ViewerRelay::of_decodestat(val), Instant::now());
        if let Some(kf) = viewer_kf_of(val)
            && self.kept.load(Relaxed)
        {
            *self.kf.lock().unwrap_or_else(PoisonError::into_inner) = Some(kf);
        }
        if self.kept.load(Relaxed) {
            let lanes = viewer_lanes_of(val);
            if self.lanes.swap(lanes, Relaxed) && !lanes {
                let switch = self.switch.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(switch) = switch.as_ref() {
                    switch.block(Block::Undeclared);
                }
            }
        }
    }

    /// FR-148 P4b-6 step 6e — the switch of the pump that serves the session
    /// from now on, which [`Self::note`] blocks when a report stops
    /// declaring. A later pump's replaces an earlier one's.
    fn hold(&self, switch: &Layering) {
        *self.switch.lock().unwrap_or_else(PoisonError::into_inner) = Some(switch.clone());
    }

    /// FR-148 P4b-6 (R-9) — whether the viewer's newest `rc:decodestat`
    /// declared it can put frames from two channels back in order (`lanes` of
    /// 2 or more): only then may a discardable frame ride `video-deadline`.
    /// Each report overwrites it, so one without the key undeclares; `false`
    /// before the first, and under `off`, which keeps nothing.
    pub fn declared(&self) -> bool {
        self.lanes.load(Relaxed)
    }

    fn note_at(&self, report: Option<ViewerRelay>, at: Instant) {
        if !self.kept.load(Relaxed) {
            return;
        }
        *self.newest.lock().unwrap_or_else(PoisonError::into_inner) = report.map(|r| (r, at));
    }

    /// The newest report and when it arrived; `None` when the newest
    /// `rc:decodestat` carried none, or before one came.
    pub fn newest(&self) -> Option<(ViewerRelay, Instant)> {
        *self.newest.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// From now on, each `rc:decodestat` is kept.
    fn keep(&self) {
        self.kept.store(true, Relaxed);
    }

    /// FR-148 P4b-5a — the viewer's newest count of the key frames it
    /// completed whole, `(video-bytes, video-deadline)`; `None` until a
    /// report carried one.
    pub fn kf(&self) -> Option<(u64, u64)> {
        *self.kf.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// FR-148 P4b-5a — `kf` on one `rc:decodestat`: exactly two counts, each a
/// JSON integer from 0 to `u64::MAX`. Anything else, an absent key included,
/// is no report.
fn viewer_kf_of(val: &serde_json::Value) -> Option<(u64, u64)> {
    match val.get("kf")?.as_array()?.as_slice() {
        [bytes, deadline] => Some((bytes.as_u64()?, deadline.as_u64()?)),
        _ => None,
    }
}

/// FR-148 P4b-6 (R-9) — `lanes` on one `rc:decodestat`: a JSON number of 2 or
/// more declares. An absent key, a number under 2, and a value that is not a
/// number do not.
fn viewer_lanes_of(val: &serde_json::Value) -> bool {
    val.get("lanes")
        .and_then(serde_json::Value::as_f64)
        .is_some_and(|lanes| lanes >= 2.0)
}

/// FR-148 P4b-5a — two counts from a pump's start, one a [`Channel`] or one a
/// cause; a line reads them and never takes them.
#[derive(Debug, Default)]
struct Ledger([AtomicU64; 2]);

impl Ledger {
    fn add(&self, at: usize) {
        self.0[at].fetch_add(1, Relaxed);
    }

    fn read(&self) -> (u64, u64) {
        (self.0[0].load(Relaxed), self.0[1].load(Relaxed))
    }
}

/// FR-148 P4b-5a — a count pair as a line writes it, `(<a>, <b>)`, or `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PairOrNone(pub Option<(u64, u64)>);

impl std::fmt::Display for PairOrNone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some((a, b)) => write!(f, "({a}, {b})"),
            None => f.write_str("None"),
        }
    }
}

/// FR-148 P4b-5a — a count as a line writes it, or `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct NumOrNone(Option<u64>);

impl std::fmt::Display for NumOrNone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(n) => write!(f, "{n}"),
            None => f.write_str("None"),
        }
    }
}

/// A pump's counts for the `path delivery` line: the frames D dropped over
/// the line, under `shadow` the ones `on` would have dropped. FR-148 P4b-5a —
/// and the ledger, which is what the pump really did, from the pump's start:
/// the key frames written whole, and (FR-148 P4b-6) the discardable frames
/// written whole and the ones D dropped.
#[derive(Debug)]
pub struct Counters {
    mode: Mode,
    late: AtomicU64,
    /// FR-148 P4b-4 — under `shadow` and `on`, from the pump's start: the
    /// session's gate and its key frame asks.
    asks: Mutex<Option<Asks>>,
    /// FR-148 P4b-5a — key frames whose every chunk the send task sent
    /// without error, by the channel they went on ([`Channel::index`]).
    kf_written: Ledger,
    /// FR-148 P4b-6 — discardable frames whose every chunk the send task
    /// sent without error, by the channel they went on.
    disc_written: Ledger,
    /// FR-148 P4b-6 — discardable frames D dropped. Only `on` drops.
    disc_stale: AtomicU64,
    /// FR-148 P4b-6 step 6e — the layering verdict as the lane's newest window
    /// left it; `None` before one, and on a lane with no verdict.
    layers: Mutex<Option<LayersRead>>,
}

/// FR-148 P4b-4 — what a pump's line reads of its session's key frame asks:
/// the gate the pump feeds the rate, and N12's split as the last line took
/// it. FR-148 P4b-5a — and the session's report of the viewer's key frames.
#[derive(Debug)]
struct Asks {
    gate: Arc<KeyframeGate>,
    n12: Arc<SessionCounters>,
    taken: KeyframeSplit,
    viewer: Arc<ViewerRelayReport>,
}

impl Counters {
    pub fn new(mode: Mode) -> Self {
        Self {
            mode,
            late: AtomicU64::new(0),
            asks: Mutex::new(None),
            kf_written: Ledger::default(),
            disc_written: Ledger::default(),
            disc_stale: AtomicU64::new(0),
            layers: Mutex::new(None),
        }
    }

    /// The switch's value, as the pump read it.
    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// The line's part, its counts since the last take; `None` under `off`.
    /// `forward_tsns`: the association's FORWARD TSN count, from its gauges.
    /// FR-148 P4b-5a — the ledger is read, never taken: its counts run from
    /// the pump's start.
    pub fn take(&self, forward_tsns: Option<u64>) -> Option<DeadlineLine> {
        if self.mode == Mode::Off {
            return None;
        }
        let (asks, kf_gap, viewer_kf) = self.take_asks();
        Some(DeadlineLine {
            forward_tsns,
            late: self.late.swap(0, Relaxed),
            asks,
            kf_gap_ms: kf_gap.map(|gap| u64::try_from(gap.as_millis()).unwrap_or(u64::MAX)),
            kf_written: self.kf_written.read(),
            viewer_kf,
            disc_written: self.disc_written.read(),
            disc_stale: self.disc_stale.load(Relaxed),
            layers: *self.layers.lock().unwrap_or_else(PoisonError::into_inner),
        })
    }

    /// FR-148 P4b-4 — at the pump's start, under `shadow` and `on`: the
    /// session's gate, which [`Self::note_rate`] feeds, and N12's counts,
    /// whose split each line takes from here on. FR-148 P4b-5a — and the
    /// session's report of the viewer's key frames, which each line reads.
    fn follow(
        &self,
        gate: Arc<KeyframeGate>,
        n12: Arc<SessionCounters>,
        viewer: Arc<ViewerRelayReport>,
    ) {
        let taken = n12.keyframe_split();
        *self.asks.lock().unwrap_or_else(PoisonError::into_inner) = Some(Asks {
            gate,
            n12,
            taken,
            viewer,
        });
    }

    /// FR-148 P4b-4 (D59) — the rate the session's key frame rule divides by,
    /// as the pump reads it at each frame's budget step: the in-flight
    /// budget's when measured, else the encoder's current target
    /// ([`kf_rate`]). Under `off`, and with no session, nothing.
    pub fn note_rate(&self, measured_bps: Option<u64>, target_bps: Option<u32>) {
        let asks = self.asks.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(asks) = asks.as_ref() {
            asks.gate.set_rate(kf_rate(measured_bps, target_bps));
        }
    }

    /// N12's split since the last line: every key frame ask by who asked, the
    /// refusals by what refused them, and the owed asks granted (under
    /// `shadow`, what `on` would have refused, owed and granted); and the
    /// rule's gap at the line ([`KeyframeGate::gap`]), `None` with no session.
    /// FR-148 P4b-5a — and the viewer's newest count of its key frames,
    /// `None` with no session or before a report carried one.
    fn take_asks(&self) -> (KeyframeSplit, Option<Duration>, Option<(u64, u64)>) {
        let mut asks = self.asks.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(asks) = asks.as_mut() else {
            return (KeyframeSplit::default(), None, None);
        };
        let now = asks.n12.keyframe_split();
        let over = now.since(asks.taken);
        asks.taken = now;
        (over, Some(asks.gate.gap()), asks.viewer.kf())
    }

    /// FR-148 P4b-5a — a key frame whose every chunk went, on `channel`.
    /// Under `off`, nothing.
    fn wrote_key(&self, channel: Channel) {
        if self.mode != Mode::Off {
            self.kf_written.add(channel.index());
        }
    }

    /// FR-148 P4b-6 — a discardable frame whose every chunk went, on
    /// `channel`. Under `off`, nothing.
    fn wrote_disc(&self, channel: Channel) {
        if self.mode != Mode::Off {
            self.disc_written.add(channel.index());
        }
    }

    /// FR-148 P4b-6 step 6e — the layering verdict as a window left it.
    fn note_layers(&self, read: LayersRead) {
        *self.layers.lock().unwrap_or_else(PoisonError::into_inner) = Some(read);
    }
}

/// The video channel's part of the `path delivery` line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DeadlineLine {
    /// FORWARD TSN packets the association sent since it began (FR-148
    /// P4b-1's gauge); `None` with no gauges.
    pub forward_tsns: Option<u64>,
    /// Frames D dropped over the line (under `shadow`: would have). FR-148
    /// P4b-6 — discardable frames alone.
    pub late: u64,
    /// FR-148 P4b-4 (D59) — N12's split of the session's key frame asks over
    /// the line.
    pub asks: KeyframeSplit,
    /// FR-148 P4b-4 — the key frame rule's gap at the line, ms: `kf_gap` of
    /// the last key frame written and the pump's rate; `None` for a pump that
    /// serves no session's gate.
    pub kf_gap_ms: Option<u64>,
    /// FR-148 P4b-5a — key frames written whole from the pump's start, on
    /// `video-bytes` and on `video-deadline`: every chunk sent without error.
    /// Under `shadow` every write is on `video-bytes`. FR-148 P4b-6 — a key
    /// frame rides `video-bytes` under every value, so the second is 0.
    pub kf_written: (u64, u64),
    /// FR-148 P4b-5a — the viewer's newest count of the key frames it
    /// completed whole, on `video-bytes` and on `video-deadline`, from its
    /// session's start (`rc:decodestat`'s `kf`); `None` until a report
    /// carried one.
    pub viewer_kf: Option<(u64, u64)>,
    /// FR-148 P4b-6 — discardable frames written whole from the pump's
    /// start, on `video-bytes` and on `video-deadline`, counted as
    /// `kf_written` is. Under `shadow` every write is on `video-bytes`.
    pub disc_written: (u64, u64),
    /// FR-148 P4b-6 — discardable frames D dropped, from the pump's start.
    /// Under `shadow` the lane drops nothing, so it stays 0: `late` carries
    /// what `on` would have dropped.
    pub disc_stale: u64,
    /// FR-148 P4b-6 step 6e — the layering verdict as the lane's newest window
    /// left it (under `shadow`, `on`'s): on or off, and its windows in a row
    /// toward on and toward off; `None` on a lane with no verdict (the FFmpeg
    /// pump's) and before its first window.
    pub layers: Option<LayersRead>,
}

/// A pump's handle: its switch value and counters, the session it serves,
/// and what it last read: the carrier class and the end that holds the TCP
/// leg (one byte, [`read_code`]), and the viewer's report (FR-148 P4b-3b).
pub struct Pump {
    session_id: ObjectId,
    counters: Arc<Counters>,
    session: Option<Arc<Session>>,
    class: Arc<AtomicU8>,
    viewer: AtomicU8,
    /// FR-148 P4b-6 step 6d — the temporal-layer switch ([`Self::layering`]),
    /// off when made: only the lane's layering verdict turns it on (6e).
    layering: crate::encode::layering::Layering,
    /// FR-148 P4b-6 step 6e — whether the pump's pipeline has a follower, as
    /// the pump last said ([`Self::followed`]).
    followed: Arc<AtomicBool>,
}

impl Pump {
    /// At the pump's start, once `detect_constrained_transport` returned: the
    /// class of the pair selected by then, `unknown` with none.
    pub async fn start(
        session_id: ObjectId,
        pc: &RTCPeerConnection,
        counters: &Arc<Counters>,
    ) -> Self {
        let pump = Self::new(session_id, counters);
        pump.read(pc).await;
        pump
    }

    /// The handle before its first read. Under `shadow` and `on` it finds the
    /// session's, whose key frame gate its counters follow (FR-148 P4b-4) and
    /// which keeps the viewer's report of its relay from then on (FR-148
    /// P4b-3b), and holds the pump's temporal-layer switch for a report that
    /// stops declaring (FR-148 P4b-6 step 6e); under `off` it finds none.
    fn new(session_id: ObjectId, counters: &Arc<Counters>) -> Self {
        let session = match counters.mode {
            Mode::Off => None,
            Mode::Shadow | Mode::On => Session::of(session_id),
        };
        let layering = crate::encode::layering::Layering::new();
        if let Some(session) = &session {
            counters.follow(
                session.gate(),
                crate::session_telemetry::counters(session_id),
                session.viewer_relay(),
            );
            session.viewer_relay.keep();
            session.viewer_relay.hold(&layering);
        }
        Self {
            session_id,
            counters: Arc::clone(counters),
            session,
            class: Arc::new(AtomicU8::new(CarrierClass::Unknown.code())),
            viewer: AtomicU8::new(ViewerRelay::code(None)),
            layering,
            followed: Arc::new(AtomicBool::new(false)),
        }
    }

    /// The selected pair's class, read now, with the viewer's newest report;
    /// the send task's lines name them from its next frame. At the pump's
    /// start and at each transport re-check. Under `off` nothing is read.
    pub async fn read(&self, pc: &RTCPeerConnection) {
        if self.counters.mode == Mode::Off {
            return;
        }
        let (class, off_mesh) = class_now(pc).await;
        self.note(class, off_mesh);
    }

    /// FR-148 P4b-3b (D58) — one read: the agent's own class, whether the pair
    /// is selected off the mesh, and the session's newest report, which counts
    /// only there. The class line names both ends when one of the three it
    /// carries changed: the class, the report, or the end that holds the TCP
    /// leg. `from` and `to` stay the agent's own class.
    fn note(&self, class: CarrierClass, off_mesh: bool) {
        let report = self
            .session
            .as_ref()
            .and_then(|s| s.viewer_relay.newest())
            .map(|(report, _)| report);
        let end = TcpEnd::of(class, off_mesh, report);
        let (was, was_end) = read_of(self.class.swap(read_code(class, end), Relaxed));
        let was_report = ViewerRelay::of_code(self.viewer.swap(ViewerRelay::code(report), Relaxed));
        if (was, was_report, was_end) != (class, report, end) {
            info!(
                session = %self.session_id,
                from = was.word(),
                to = class.word(),
                viewer_relay = ViewerRelay::word_of(report),
                tcp_end = end.word(),
                "video channel: carrier class (FR-148 P4b-3)"
            );
        }
    }

    /// The send task's lane: `bytes` is the session's `video-bytes` stash,
    /// `framed` whether the session framed its chunks (an unframed stream on
    /// an unordered channel is garbage, so it never leaves `video-bytes`).
    pub fn lane(
        &self,
        bytes: &Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
        pc: &RTCPeerConnection,
        framed: bool,
    ) -> Lane<SessionWire> {
        let wire = SessionWire {
            bytes: Arc::clone(bytes),
            session: self.session.clone(),
            sctp: pc.sctp(),
            session_id: self.session_id,
            gauges: None,
        };
        Lane::new(
            wire,
            self.session_id,
            Arc::clone(&self.counters),
            Arc::clone(&self.class),
            framed,
        )
        .layered(self.layering.clone(), Arc::clone(&self.followed))
    }

    /// FR-148 P4b-6 step 6d — the pump's temporal-layer switch, shared: the VP9
    /// pump hands it to every encoder it builds, so a rebuilt encoder keeps it.
    pub fn layering(&self) -> crate::encode::layering::Layering {
        self.layering.clone()
    }

    /// FR-148 P4b-6 step 6e — whether the pump's pipeline has a follower now.
    /// The VP9 pump says it on every pass, from the count it takes with its
    /// pipeline's key frame requests, before the pass's encode. A follower
    /// that is new blocks layering here ([`Block::Follower`]), so the pass
    /// that takes the joiner's key frame request encodes that key frame with
    /// the switch off; the lane's layering verdict reads the fact at its
    /// window's next close, and the flag at each close after.
    pub fn followed(&self, follower: bool) {
        let was = self.followed.swap(follower, Relaxed);
        if follower && !was {
            self.layering.block(Block::Follower);
        }
    }
}

/// What a lane needs from the session: its channels, the viewer's
/// declaration, the mark, and the key frame gate.
pub trait Wire: Send + Sync {
    /// A channel to write on.
    type Dc: Clone + Send + Sync;
    /// What a frame's send holds while it writes.
    type Held: Send;

    /// `video-bytes` as today's send task took it: its stash, locked, and held
    /// through the frame's send; `None` when nothing is stashed.
    fn bytes(&self) -> impl Future<Output = (Self::Held, Option<Self::Dc>)> + Send;

    /// `video-deadline`, stashed and open.
    fn deadline(&self) -> impl Future<Output = Option<Self::Dc>> + Send;

    /// FR-148 P4b-6 (R-9) — whether the viewer's newest `rc:decodestat`
    /// declared it can put frames from two channels back in order
    /// ([`ViewerRelayReport::declared`]).
    fn declared(&self) -> bool;

    /// `dc`'s SCTP stream.
    fn stream(dc: &Self::Dc) -> u16;

    /// Marks `dc`'s stream deadline-limited; refused, why (FR-148 P4b).
    fn mark(&self, dc: &Self::Dc) -> impl Future<Output = Result<(), DeadlineMarkRefusal>> + Send;

    /// FR-148 P4b-4 — a frame's road was decided at `now`, the lane in `scope`
    /// after it: `key_written`, the size of the key frame it wrote.
    fn frame_done(&self, now: Instant, scope: Scope, key_written: Option<u64>);

    /// FR-148 P4b-5a (D60) — the association's gauges now, as a look reads
    /// them (`GaugeReader::peek`: it resets nothing the `path delivery`
    /// line's take owns); `None` with no association, or while its
    /// transport's slot is held. Never waits.
    fn gauges(&mut self) -> Option<Gauges>;
}

/// A lane's wire in a live session.
pub struct SessionWire {
    bytes: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
    session: Option<Arc<Session>>,
    sctp: Arc<RTCSctpTransport>,
    session_id: ObjectId,
    /// FR-148 P4b-5a — the association's gauges once a look found them: one
    /// association serves a transport for its life, so the reader is asked
    /// for until it comes, and then only read.
    gauges: Option<GaugeReader>,
}

impl Wire for SessionWire {
    type Dc = Arc<RTCDataChannel>;
    type Held = tokio::sync::OwnedMutexGuard<Option<Arc<RTCDataChannel>>>;

    async fn bytes(&self) -> (Self::Held, Option<Self::Dc>) {
        let held = Arc::clone(&self.bytes).lock_owned().await;
        let dc = held.clone();
        (held, dc)
    }

    async fn deadline(&self) -> Option<Self::Dc> {
        let dc = self.session.as_ref()?.deadline.lock().await.clone()?;
        (dc.ready_state() == RTCDataChannelState::Open).then_some(dc)
    }

    fn declared(&self) -> bool {
        self.session
            .as_ref()
            .is_some_and(|s| s.viewer_relay.declared())
    }

    fn stream(dc: &Self::Dc) -> u16 {
        dc.id() // its stream's, from the vendored webrtc's accept path (FR-148 P4b)
    }

    async fn mark(&self, dc: &Self::Dc) -> Result<(), DeadlineMarkRefusal> {
        self.sctp.mark_deadline_stream(dc.id()).await
    }

    fn frame_done(&self, now: Instant, scope: Scope, key_written: Option<u64>) {
        if let Some(s) = &self.session {
            s.gate.on_frame(self.session_id, now, scope, key_written);
        }
    }

    fn gauges(&mut self) -> Option<Gauges> {
        if self.gauges.is_none() {
            self.gauges = self.sctp.gauges();
        }
        self.gauges.as_ref().map(GaugeReader::peek)
    }
}

/// A frame the lane let through: write it on `dc`, numbered `frame_seq`,
/// while this lives.
pub struct Routed<W: Wire> {
    pub dc: W::Dc,
    pub frame_seq: u32,
    _held: W::Held,
    /// FR-148 P4b-5a — the channel `dc` is, and the frame's kind: what
    /// [`Lane::written`] counts. FR-148 P4b-6 step 6e — and its length, which
    /// a frame written whole adds to the layering verdict's window.
    channel: Channel,
    kind: FrameKind,
    len: u64,
}

/// FR-148 P4b-5a (D60) — a still stretch: this long or longer with no lane
/// write, from the end of the last write's sends to the next frame the lane
/// lets through. A constant, never a knob.
const STILL: Duration = Duration::from_secs(1);

/// FR-148 P4b-5a (D60) — at most one [`WAKE_LINE`] a pump in any this long;
/// and how long a wake on a delta waits for its [`WAKE_KEY_LINE`].
const WAKE_EVERY: Duration = Duration::from_secs(10);

/// FR-148 P4b-5a (D60) — the first write after a still stretch, which a field
/// read greps for.
pub const WAKE_LINE: &str = "path wake (FR-148 P4b-5a, D60)";

/// FR-148 P4b-5a (D60) — the first key frame written after a wake on a delta;
/// `grep 'path wake'` finds it beside [`WAKE_LINE`].
pub const WAKE_KEY_LINE: &str = "path wake key (FR-148 P4b-5a, D60)";

/// A write, as the wake lines name it.
#[derive(Clone, Copy, Debug)]
struct Wrote {
    key: bool,
    bytes: u64,
    channel: Channel,
}

/// FR-148 P4b-5a (D60) — a lane's still stretches: what the path held at the
/// first write after a second or more with none, and at the first key frame
/// after it. A tail loss before a still screen is found only by a T3, which
/// cuts the window to one MTU; these lines read the window there. On the
/// data-channel pumps a still screen still writes the 60 ms keepalive, so a
/// stretch is most often a pump that held its frames or a lane that dropped
/// them.
#[derive(Clone, Copy, Debug, Default)]
struct Wake {
    /// The end of the last write, and the association's fast retransmissions
    /// and T3-rtx expiries since it began, read then (`None` without gauges):
    /// when the send task said its sends ended ([`Lane::written`]), else when
    /// the lane let it through.
    last: Option<(Instant, Option<(u64, u64)>)>,
    /// The last [`WAKE_LINE`].
    said: Option<Instant>,
    /// The stretches since it that wrote none.
    skipped: u64,
    /// A wake on a delta, until its key frame or [`WAKE_EVERY`]: when, and
    /// the T3-rtx expiries then.
    keyless: Option<(Instant, Option<u64>)>,
}

impl Wake {
    /// A write at `now`, with the gauges a look read then.
    fn wrote(&mut self, session_id: ObjectId, now: Instant, wrote: Wrote, gauges: Option<Gauges>) {
        let loss = gauges.map(|g| (g.fast_retransmits, g.t3_expiries));
        if let Some((at, t3)) = self.keyless {
            let delay = now.saturating_duration_since(at);
            if delay >= WAKE_EVERY {
                self.keyless = None;
            } else if wrote.key {
                self.keyless = None;
                let since = t3
                    .zip(gauges)
                    .map(|(t3, g)| g.t3_expiries.saturating_sub(t3));
                emit_wake_key(session_id, ms(delay), wrote, gauges.as_ref(), since);
            }
        }
        if let Some((last, last_loss)) = self.last {
            let still = now.saturating_duration_since(last);
            let quiet = self
                .said
                .is_some_and(|said| now.saturating_duration_since(said) < WAKE_EVERY);
            if still >= STILL && quiet {
                self.skipped = self.skipped.saturating_add(1);
            } else if still >= STILL {
                let over = last_loss.zip(loss).map(|((fast, t3), (fast_now, t3_now))| {
                    (fast_now.saturating_sub(fast), t3_now.saturating_sub(t3))
                });
                emit_wake(
                    session_id,
                    ms(still),
                    gauges.as_ref(),
                    over,
                    wrote,
                    self.skipped,
                );
                self.said = Some(now);
                self.skipped = 0;
                self.keyless = (!wrote.key).then_some((now, gauges.map(|g| g.t3_expiries)));
            }
        }
        self.last = Some((now, loss));
    }

    /// The last write's sends ended at `now`, with the gauges a look read
    /// then: the next stretch, and the counts over it, start here.
    fn sent(&mut self, now: Instant, gauges: Option<Gauges>) {
        let loss = gauges.map(|g| (g.fast_retransmits, g.t3_expiries));
        self.last = Some((now, loss));
    }
}

/// [`WAKE_LINE`]: the stretch, the gauges at its first write, the fast
/// retransmissions and T3-rtx expiries over it (`over`, `None` when the write
/// before it read no gauges), the frame, and the stretches skipped since the
/// last line. Without gauges, the stretch and the frame alone.
fn emit_wake(
    session_id: ObjectId,
    still_ms: u64,
    gauges: Option<&Gauges>,
    over: Option<(u64, u64)>,
    wrote: Wrote,
    skipped: u64,
) {
    let kind = if wrote.key { "key" } else { "delta" };
    match gauges {
        Some(g) => info!(
            session = %session_id,
            still_ms,
            cwnd = g.cwnd,
            ssthresh = g.ssthresh,
            inflight_bytes = g.inflight_bytes,
            pending_bytes = g.pending_bytes,
            ack_delay_ms = %NumOrNone(g.ack_delay.map(ms)),
            max_payload = g.max_payload,
            t3_in_stretch = %NumOrNone(over.map(|(_, t3)| t3)),
            fast_in_stretch = %NumOrNone(over.map(|(fast, _)| fast)),
            frame = %kind,
            bytes = wrote.bytes,
            channel = %wrote.channel.label(),
            skipped,
            "{WAKE_LINE}"
        ),
        None => info!(
            session = %session_id,
            still_ms,
            frame = %kind,
            bytes = wrote.bytes,
            channel = %wrote.channel.label(),
            skipped,
            "{WAKE_LINE}"
        ),
    }
}

/// [`WAKE_KEY_LINE`]: the key frame's delay from the wake, its size and
/// channel, the gauges at its write, and the T3-rtx expiries since the wake
/// (`None` when the wake read no gauges). Without gauges, the first three.
fn emit_wake_key(
    session_id: ObjectId,
    delay_ms: u64,
    wrote: Wrote,
    gauges: Option<&Gauges>,
    t3_since_wake: Option<u64>,
) {
    match gauges {
        Some(g) => info!(
            session = %session_id,
            delay_ms,
            bytes = wrote.bytes,
            channel = %wrote.channel.label(),
            cwnd = g.cwnd,
            ssthresh = g.ssthresh,
            inflight_bytes = g.inflight_bytes,
            pending_bytes = g.pending_bytes,
            ack_delay_ms = %NumOrNone(g.ack_delay.map(ms)),
            max_payload = g.max_payload,
            t3_since_wake = %NumOrNone(t3_since_wake),
            "{WAKE_KEY_LINE}"
        ),
        None => info!(
            session = %session_id,
            delay_ms,
            bytes = wrote.bytes,
            channel = %wrote.channel.label(),
            "{WAKE_KEY_LINE}"
        ),
    }
}

/// A send task's road onto the session's video channels, with its one
/// `frame_seq` space.
pub struct Lane<W: Wire> {
    wire: W,
    session_id: ObjectId,
    counters: Arc<Counters>,
    class: Arc<AtomicU8>,
    framed: bool,
    frame_seq: u32,
    /// FR-148 P4b-6 — the road of the lane's newest discardable frame (under
    /// `shadow`, the one `on` would give it); `None` before the first.
    road: Option<Channel>,
    /// The first frame's line, said once.
    said_first: bool,
    /// The stream marked, once.
    marked: Option<u16>,
    /// FR-148 P4b — marks refused since one was accepted, and the reasons said.
    refused: u32,
    said_refused: Vec<DeadlineMarkRefusal>,
    /// FR-148 P4b-5a (D60) — its still stretches, under `shadow` and `on`.
    wake: Wake,
    /// FR-148 P4b-6 step 6e — the pump's temporal-layer switch and whether its
    /// pipeline has a follower ([`Self::layered`]), and the layering verdict
    /// with its open window: under `shadow` and `on`, from the first frame
    /// after an encoder that can layer took the switch.
    switch: Layering,
    followed: Arc<AtomicBool>,
    layers: Option<Box<Layers>>,
}

impl<W: Wire> Lane<W> {
    pub fn new(
        wire: W,
        session_id: ObjectId,
        counters: Arc<Counters>,
        class: Arc<AtomicU8>,
        framed: bool,
    ) -> Self {
        Self {
            wire,
            session_id,
            counters,
            class,
            framed,
            frame_seq: 0,
            road: None,
            said_first: false,
            marked: None,
            refused: 0,
            said_refused: Vec::new(),
            wake: Wake::default(),
            switch: Layering::new(),
            followed: Arc::new(AtomicBool::new(false)),
            layers: None,
        }
    }

    /// FR-148 P4b-6 step 6e — the pump's switch, which the lane's layering
    /// verdict reads its encoder's facts from and, under `on` alone, sets; and
    /// the pump's word on its followers.
    pub fn layered(mut self, switch: Layering, followed: Arc<AtomicBool>) -> Self {
        self.switch = switch;
        self.followed = followed;
        self
    }

    /// A frame's road, decided once, before its first write: `Some`, write it
    /// whole on the channel and under the number given, while the `Routed`
    /// lives; `None`, write nothing. `wire` is the frame as
    /// `frame_video_bytes` framed it, `enqueued_at` its hand-off to the send
    /// task.
    pub async fn route(&mut self, wire: &[u8], enqueued_at: Instant) -> Option<Routed<W>> {
        let kind = FrameKind::of(wire);
        self.route_at(kind, wire.len(), enqueued_at, Instant::now())
            .await
    }

    /// FR-148 P4b-5a — the send task's word on a frame the lane let through,
    /// once its chunk loop ended: `ok`, every chunk sent without error. A key
    /// frame written whole counts on the channel it went on, and so does a
    /// discardable frame (FR-148 P4b-6); a failed send counts on neither
    /// side, and is no drop. The write ends here, so a still stretch starts
    /// here (D60): a frame whose chunks took a second to hand over is no
    /// stretch. Returns `ok`: the condition of the send task's arm for a frame
    /// on the wire. Under `off`, nothing is counted and neither the clock nor
    /// the gauges are read.
    pub fn written(&mut self, out: &Routed<W>, ok: bool) -> bool {
        if self.counters.mode == Mode::Off {
            return ok;
        }
        self.written_at(out, ok, Instant::now())
    }

    /// [`Self::written`], the frame's sends ended at `now`.
    fn written_at(&mut self, out: &Routed<W>, ok: bool, now: Instant) -> bool {
        if self.counters.mode != Mode::Off {
            if ok {
                match out.kind {
                    FrameKind::Key => self.counters.wrote_key(out.channel),
                    FrameKind::Discardable => self.counters.wrote_disc(out.channel),
                    FrameKind::Delta => {}
                }
                if let Some(layers) = self.layers.as_deref_mut() {
                    layers.window.written += out.len; // FR-148 P4b-6 step 6e
                    if out.channel == Channel::Bytes {
                        layers.window.video_bytes += out.len; // the loss's chunks
                    }
                }
            }
            let gauges = self.wire.gauges();
            self.wake.sent(now, gauges);
        }
        ok
    }

    /// The road of a frame `len` bytes long; then, under `shadow` and `on`,
    /// the session's gate hears of it (FR-148 P4b-4): the key frame rule's
    /// clock restarts at a key frame written, and any other frame grants an
    /// owed ask once the rule's gap has opened. FR-148 P4b-5a (D60) — and a
    /// frame written is the lane's write for its still stretches, read with
    /// the association's gauges as they stand.
    async fn route_at(
        &mut self,
        kind: impl Into<FrameKind>,
        len: usize,
        enqueued_at: Instant,
        now: Instant,
    ) -> Option<Routed<W>> {
        let kind = kind.into();
        if self.counters.mode != Mode::Off {
            self.layers_at(now); // FR-148 P4b-6 step 6e: the verdict's window
        }
        let out = self.road(kind, enqueued_at, now).await;
        let out = out.map(|out| Routed {
            len: len as u64,
            ..out
        });
        if self.counters.mode != Mode::Off {
            let written = (kind.is_key() && out.is_some()).then_some(len as u64);
            self.wire.frame_done(now, self.scope(), written);
            if let Some(out) = &out {
                let wrote = Wrote {
                    key: kind.is_key(),
                    bytes: len as u64,
                    channel: out.channel,
                };
                let gauges = self.wire.gauges();
                self.wake.wrote(self.session_id, now, wrote, gauges);
            }
        }
        out
    }

    async fn road(
        &mut self,
        kind: FrameKind,
        enqueued_at: Instant,
        now: Instant,
    ) -> Option<Routed<W>> {
        // Today's take: with no `video-bytes` stashed, no write and no number.
        let (held, bytes) = self.wire.bytes().await;
        let bytes = bytes?;
        let age = now.saturating_duration_since(enqueued_at);
        if let Some(layers) = self.layers.as_deref_mut() {
            layers.window.age(age); // FR-148 P4b-6 step 6e
        }
        match self.counters.mode {
            Mode::Off => Some(self.write(Channel::Bytes, kind, bytes, held)),
            Mode::Shadow => {
                self.shadow(kind, age).await;
                Some(self.write(Channel::Bytes, kind, bytes, held))
            }
            Mode::On => self.on(kind, age, bytes, held).await,
        }
    }

    /// A frame let through on `dc`, which is `channel`.
    fn write(&mut self, channel: Channel, kind: FrameKind, dc: W::Dc, held: W::Held) -> Routed<W> {
        self.frame_seq = self.frame_seq.wrapping_add(1);
        Routed {
            dc,
            frame_seq: self.frame_seq,
            _held: held,
            channel,
            kind,
            len: 0, // `route_at`'s, once the road is decided
        }
    }

    /// The pump's last read: the agent's own class, and the end that holds
    /// the TCP leg (FR-148 P4b-3b). Facts for the lines: they decide nothing.
    fn carrier(&self) -> (CarrierClass, TcpEnd) {
        read_of(self.class.load(Relaxed))
    }

    /// FR-148 P4b-4 — the key frame rule's scope as the lane stands: its
    /// discardable frames on `video-deadline` (FR-148 P4b-6; under `shadow`,
    /// `on`'s).
    fn scope(&self) -> Scope {
        Scope {
            mode: self.counters.mode,
            deadline: self.road == Some(Channel::Deadline),
        }
    }

    /// FR-148 P4b-6 (D76) — the rule, under `on`. A referenced frame rides
    /// `video-bytes`, whatever its age and whatever carries either end, and
    /// asks for nothing. A discardable frame rides `video-deadline` when the
    /// viewer's newest report declared it orders two channels, the session
    /// framed its chunks, the channel is stashed and open, and its stream is
    /// marked (D69), and `video-bytes` otherwise; older than D at its road, it
    /// is dropped whole on either road, and nothing is asked, since no frame
    /// predicts from it.
    async fn on(
        &mut self,
        kind: FrameKind,
        age: Duration,
        bytes: W::Dc,
        held: W::Held,
    ) -> Option<Routed<W>> {
        self.say_first();
        if !kind.is_discardable() {
            return Some(self.write(Channel::Bytes, kind, bytes, held));
        }
        let declared = self.wire.declared();
        let deadline = match self.framed {
            true => self.wire.deadline().await,
            false => None,
        };
        let open = deadline.is_some();
        // The mark is tried only for a frame that would ride the channel: a
        // viewer that cannot order two channels never has its stream marked.
        let dc = match deadline {
            Some(dc) if declared && self.mark(&dc).await => Some(dc),
            _ => None,
        };
        let road = match dc {
            Some(_) => Channel::Deadline,
            None => Channel::Bytes,
        };
        self.say_road(road, declared, open);
        if age > DEADLINE {
            return self.drop_stale();
        }
        Some(match dc {
            Some(dc) => self.write(Channel::Deadline, kind, dc, held),
            None => self.write(Channel::Bytes, kind, bytes, held),
        })
    }

    /// `on`'s roads, without its writes, marks or drops: the road `on` would
    /// give each discardable frame, said as `on` says it, with the channel
    /// open read as marked, and the frames D would drop there, counted in
    /// `late`.
    async fn shadow(&mut self, kind: FrameKind, age: Duration) {
        self.say_first();
        if !kind.is_discardable() {
            return;
        }
        let declared = self.wire.declared();
        let open = self.framed && self.wire.deadline().await.is_some();
        let road = match declared && open {
            true => Channel::Deadline,
            false => Channel::Bytes,
        };
        self.say_road(road, declared, open);
        if age > DEADLINE {
            self.counters.late.fetch_add(1, Relaxed);
        }
    }

    /// Under `on`, before the first write on `video-deadline`: its stream
    /// marked, once.
    ///
    /// FR-148 P4b — a refusal is tried again at the lane's next frame that
    /// wants `video-deadline` (since FR-148 P4b-6, a declared viewer's
    /// discardable frame), and at each one after until one is accepted;
    /// meanwhile those frames ride `video-bytes`, and nothing is asked or
    /// waited for. A try never waits for the transport's slot: held, it is a
    /// refusal, tried again at the next such frame. Each reason is said once,
    /// with the stream, until a mark is accepted, and a mark accepted after
    /// refusals says how many there were.
    async fn mark(&mut self, dc: &W::Dc) -> bool {
        let stream = W::stream(dc);
        if self.marked == Some(stream) {
            return true;
        }
        match self.wire.mark(dc).await {
            Ok(()) => {
                if self.refused > 0 {
                    info!(
                        session = %self.session_id,
                        stream,
                        refused = self.refused,
                        "video channel: video-deadline's stream was marked after it was refused; discardable frames ride it (FR-148 P4b-3)"
                    );
                }
                self.marked = Some(stream);
                self.refused = 0;
                self.said_refused.clear();
                true
            }
            Err(why) => {
                self.refused = self.refused.saturating_add(1);
                if !self.said_refused.contains(&why) {
                    self.said_refused.push(why);
                    warn!(
                        session = %self.session_id,
                        stream,
                        reason = %why,
                        "video channel: video-deadline's stream was not marked; discardable frames stay on video-bytes, and it is tried again at each one (FR-148 P4b-3)"
                    );
                }
                false
            }
        }
    }

    /// FR-148 P4b-6 — a discardable frame D dropped: it consumes its number,
    /// counts in `late` and in `disc_stale`, and asks for nothing.
    fn drop_stale(&mut self) -> Option<Routed<W>> {
        self.frame_seq = self.frame_seq.wrapping_add(1);
        self.counters.late.fetch_add(1, Relaxed);
        self.counters.disc_stale.fetch_add(1, Relaxed);
        None
    }

    fn tag(&self) -> &'static str {
        match self.counters.mode {
            Mode::Shadow => " (shadow)",
            Mode::Off | Mode::On => "",
        }
    }

    /// The send task's first frame, under `shadow` and `on`: one line, with
    /// the carrier as facts. Every referenced frame rides `video-bytes`, the
    /// first one too, so the line names it; its `held_ms` and `dropped` are
    /// 0, as at every first frame since P4b-3.
    fn say_first(&mut self) {
        if self.said_first {
            return;
        }
        self.said_first = true;
        let (class, end) = self.carrier();
        info!(
            session = %self.session_id,
            "video channel{}: none -> {} (carrier={}, frame_seq={}, held_ms=0, dropped=0, tcp_end={})",
            self.tag(),
            BYTES_LABEL,
            class.word(),
            self.frame_seq.wrapping_add(1),
            end.word(),
        );
    }

    /// FR-148 P4b-6 — the road of the lane's discardable frames (under
    /// `shadow`, `on`'s), said at the first and at each change: the frame's
    /// number, the carrier as facts, whether the viewer had declared, and
    /// whether `video-deadline` was open.
    fn say_road(&mut self, road: Channel, declared: bool, open: bool) {
        if self.road == Some(road) {
            return;
        }
        let from = self.road.map_or("none", Channel::label);
        self.road = Some(road);
        let (class, end) = self.carrier();
        info!(
            session = %self.session_id,
            declared,
            open,
            "video channel{}: discardable frames {} -> {} (carrier={}, frame_seq={}, tcp_end={})",
            self.tag(),
            from,
            road.label(),
            class.word(),
            self.frame_seq.wrapping_add(1),
            end.word(),
        );
    }
}

// FR-148 P4b-6 step 6e — the layering verdict: whether the VP9 pump's encoder
// makes discardable frames, read from what the lane measures.

use crate::encode::layering::{Block, Holder, Layering, Made};

/// FR-148 P4b-6 step 6e — the window the layering verdict reads: this long or
/// longer, closed by the first frame whose turn comes at or past its end, and
/// that frame opens the next, so no timer runs. Every number of the verdict's
/// is a starting point, and FR-148's L3 sets them.
const LAYER_WINDOW: Duration = Duration::from_secs(5);

/// FR-148 P4b-6 step 6e — windows in a row over a bar that turn layering on.
const LAYER_ON_WINDOWS: u32 = 2;

/// FR-148 P4b-6 step 6e — a window is over the loss bar at 0.5 % or more.
const LAYER_ON_LOSS: f64 = 0.005;

/// FR-148 P4b-6 step 6e — a window is over the age bar when its frames' 90th
/// percentile age at their road is 100 ms or more.
const LAYER_ON_AGE: Duration = Duration::from_millis(100);

/// FR-148 P4b-6 step 6e — quiet windows this long in a row turn layering off.
const LAYER_OFF_QUIET: Duration = Duration::from_secs(30);

/// FR-148 P4b-6 step 6e — [`LAYER_OFF_QUIET`] in windows.
const LAYER_OFF_WINDOWS: u32 = (LAYER_OFF_QUIET.as_secs() / LAYER_WINDOW.as_secs()) as u32;

/// FR-148 P4b-6 step 6e — a quiet window's loss is under 0.1 %.
const LAYER_OFF_LOSS: f64 = 0.001;

/// FR-148 P4b-6 step 6e — a quiet window's 90th percentile age is under 50 ms.
const LAYER_OFF_AGE: Duration = Duration::from_millis(50);

/// FR-148 P4b-6 step 6e — a window keeps its frames' ages in 1 ms steps, the
/// last step for 1 s and more.
const AGE_STEPS: usize = 1_001;

/// FR-148 P4b-6 step 6e — why the layering verdict stands where it does: the
/// `video layers` line's `why`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LayerWhy {
    /// On: two windows in a row over a bar, the last over the loss bar.
    Loss,
    /// On: two windows in a row over a bar, the last over the age bar alone.
    Age,
    /// Off, and no fact keeps it off: since the start no two windows in a row
    /// were over a bar, or 30 s of quiet windows turned it off.
    Quiet,
    /// Off at once: the viewer's newest report did not declare `lanes` of 2 or
    /// more, or one since the last close stopped declaring.
    Undeclared,
    /// Off at once: the pump's pipeline has a follower, or took one since the
    /// last close. A follower decodes a TL1 frame as an ordinary delta, so it
    /// would pay layering's cost for nothing.
    Follower,
    /// Off at once: the encoder's rate control is not CBR, or an encoder built
    /// since the last close was not, as its build read it.
    Vbr,
    /// Off at once: the encoder cannot layer, since libvpx refused error
    /// resilience when the switch asked for it, now or since the last close.
    Cell,
    /// Off: the switch is `off`. A lane never runs a verdict under `off`, so
    /// no line says it.
    Mode,
}

impl LayerWhy {
    pub fn word(self) -> &'static str {
        match self {
            LayerWhy::Loss => "loss",
            LayerWhy::Age => "age",
            LayerWhy::Quiet => "quiet",
            LayerWhy::Undeclared => "undeclared",
            LayerWhy::Follower => "follower",
            LayerWhy::Vbr => "vbr",
            LayerWhy::Cell => "cell",
            LayerWhy::Mode => "mode",
        }
    }
}

/// FR-148 P4b-6 step 6e — `can_layer`, as a window's close finds it: layering
/// is on only while every part holds. Each part but `mode` also fails when the
/// fact that breaks it was stored since the last close and is gone by now: it
/// turned the switch off where it was stored ([`Block`]), and the close reads
/// it so that the verdict agrees.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerFacts {
    /// The switch, as the pump read it. `off` keeps layering off; `shadow`
    /// decides as `on` would, and the lane sets nothing.
    pub mode: Mode,
    /// The viewer's newest report declared `lanes` of 2 or more
    /// ([`Wire::declared`]).
    pub declared: bool,
    /// A libvpx encoder holds the switch and took error resilience when asked.
    pub cell: bool,
    /// The pump's pipeline has a follower ([`Pump::followed`]).
    pub follower: bool,
    /// The encoder's rate control is CBR, as its build read it.
    pub cbr: bool,
}

impl LayerFacts {
    /// The first part that fails, in `can_layer`'s order; `None` when all hold.
    fn blocking(self) -> Option<LayerWhy> {
        if self.mode == Mode::Off {
            Some(LayerWhy::Mode)
        } else if !self.declared {
            Some(LayerWhy::Undeclared)
        } else if !self.cell {
            Some(LayerWhy::Cell)
        } else if self.follower {
            Some(LayerWhy::Follower)
        } else if !self.cbr {
            Some(LayerWhy::Vbr)
        } else {
            None
        }
    }
}

/// FR-148 P4b-6 step 6e — one closed window as the lane read it: the verdict's
/// evidence, and the facts its line carries, which decide nothing.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayerWindow {
    /// Bytes of the frames the lane wrote whole in the window, on either
    /// channel. With none, the window is no evidence either way.
    pub written: u64,
    /// `Δ(fast_retransmits + t3_expiries) / (video_bytes / max_payload)`, from
    /// the gauges a look read at the window's two ends, where `video_bytes`
    /// counts the bytes of the frames written whole on `video-bytes` alone:
    /// SCTP's loss events over the chunks they can count ([`loss`]). `None`
    /// when either look found none, the association's `max_payload` is 0, or
    /// no frame rode `video-bytes`.
    pub loss: Option<f64>,
    /// The 90th percentile of the window's frames' age at their road, from
    /// their hand-off to the send task, in 1 ms steps up to 1 s; `None` with no
    /// frame.
    pub age_p90: Option<Duration>,
    /// The mean QP of the packets the encoder made in the window, layered or
    /// not; `None` with no QP read.
    pub qp: Option<u64>,
    /// Their mean bytes a packet; `None` with no packet.
    pub bpf: Option<u64>,
    /// The carrier as the pump last read it.
    pub carrier: CarrierClass,
    pub tcp_end: TcpEnd,
}

impl LayerWindow {
    /// Over a bar: `Some(true)` with the loss or the age over its bar,
    /// `Some(false)` with both read and under, `None` with one unread and the
    /// other under.
    fn over(&self) -> Option<bool> {
        let loss = self.loss.map(|l| l >= LAYER_ON_LOSS);
        let age = self.age_p90.map(|a| a >= LAYER_ON_AGE);
        match (loss, age) {
            (Some(true), _) | (_, Some(true)) => Some(true),
            (Some(false), Some(false)) => Some(false),
            _ => None,
        }
    }

    /// Quiet: `Some(true)` with both read and under the off bars,
    /// `Some(false)` with either over its bar, `None` with one unread and the
    /// other under.
    fn quiet(&self) -> Option<bool> {
        let loss = self.loss.map(|l| l < LAYER_OFF_LOSS);
        let age = self.age_p90.map(|a| a < LAYER_OFF_AGE);
        match (loss, age) {
            (Some(false), _) | (_, Some(false)) => Some(false),
            (Some(true), Some(true)) => Some(true),
            _ => None,
        }
    }

    /// The bar an over window is over: the loss's, else the age's.
    fn over_by(&self) -> LayerWhy {
        match self.loss.is_some_and(|l| l >= LAYER_ON_LOSS) {
            true => LayerWhy::Loss,
            false => LayerWhy::Age,
        }
    }
}

/// FR-148 P4b-6 step 6e — the layering verdict: fed one closed window and the
/// facts at its close at a time, it answers on or off, and why. It reads no
/// clock, no environment and no lock.
///
/// - **On**: [`LAYER_ON_WINDOWS`] windows in a row over a bar, loss at
///   [`LAYER_ON_LOSS`] or more or age at [`LAYER_ON_AGE`] or more.
/// - **Off**: [`LAYER_OFF_QUIET`] of quiet windows in a row, loss under
///   [`LAYER_OFF_LOSS`] and age under [`LAYER_OFF_AGE`].
/// - **Off at once**: at the first window whose facts fail
///   ([`LayerFacts`]); both runs start again from nothing.
/// - A window with no frame written is no evidence: it neither counts toward
///   either run nor breaks one. Nor does a window whose loss is unread (no
///   gauges at one of its ends) while its age is under the bar it would be
///   judged by: it counts only when its age alone decides.
/// - Each run counts toward the other state only: while off, the windows
///   toward on; while on, the windows toward off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayerVerdict {
    on: bool,
    why: LayerWhy,
    toward_on: u32,
    toward_off: u32,
}

impl Default for LayerVerdict {
    fn default() -> Self {
        Self::new()
    }
}

impl LayerVerdict {
    /// Off, and quiet.
    pub fn new() -> Self {
        Self {
            on: false,
            why: LayerWhy::Quiet,
            toward_on: 0,
            toward_off: 0,
        }
    }

    pub fn is_on(&self) -> bool {
        self.on
    }

    pub fn why(&self) -> LayerWhy {
        self.why
    }

    /// The state for the `path delivery` line: on or off, and the windows in
    /// a row toward on and toward off.
    pub fn read_out(&self) -> LayersRead {
        LayersRead {
            on: self.on,
            toward_on: self.toward_on,
            toward_off: self.toward_off,
        }
    }

    /// One closed window, and the facts at its close: whether the verdict
    /// changed between on and off.
    pub fn read(&mut self, facts: LayerFacts, window: &LayerWindow) -> bool {
        let was = self.on;
        if let Some(why) = facts.blocking() {
            *self = LayerVerdict {
                why,
                ..LayerVerdict::new()
            };
            return was;
        }
        if !self.on {
            self.why = LayerWhy::Quiet;
        }
        if window.written == 0 {
            return false;
        }
        let (bar, run) = match self.on {
            true => (window.quiet(), &mut self.toward_off),
            false => (window.over(), &mut self.toward_on),
        };
        match bar {
            Some(true) => *run += 1,
            Some(false) => *run = 0,
            None => {}
        }
        if self.on && self.toward_off >= LAYER_OFF_WINDOWS {
            *self = LayerVerdict::new();
        } else if !self.on && self.toward_on >= LAYER_ON_WINDOWS {
            *self = LayerVerdict {
                on: true,
                why: window.over_by(),
                ..LayerVerdict::new()
            };
        }
        self.on != was
    }
}

/// FR-148 P4b-6 step 6e — the layering verdict as a lane's newest window left
/// it: on or off, and its windows in a row toward on and toward off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayersRead {
    pub on: bool,
    pub toward_on: u32,
    pub toward_off: u32,
}

/// FR-148 P4b-6 step 6e — the verdict's state as the `path delivery` line
/// writes it: `on`, `off`, or `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LayersOrNone(pub Option<LayersRead>);

impl std::fmt::Display for LayersOrNone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(read) => f.write_str(if read.on { "on" } else { "off" }),
            None => f.write_str("None"),
        }
    }
}

/// FR-148 P4b-6 step 6e — the verdict's windows in a row toward on and toward
/// off as the `path delivery` line writes them, `(<on>, <off>)`, or `None`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TowardOrNone(pub Option<LayersRead>);

impl std::fmt::Display for TowardOrNone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let pair = self
            .0
            .map(|read| (u64::from(read.toward_on), u64::from(read.toward_off)));
        std::fmt::Display::fmt(&PairOrNone(pair), f)
    }
}

/// FR-148 P4b-6 step 6e — a loss as the `video layers` line writes it, a
/// percentage to three places (`0.512 %`), or `None`.
struct LossOrNone(Option<f64>);

impl std::fmt::Display for LossOrNone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(loss) => write!(f, "{:.3} %", loss * 100.0),
            None => f.write_str("None"),
        }
    }
}

/// FR-148 P4b-6 step 6e — the `video layers` line, as a value: a lane's
/// verdict after a window that changed it, and after its first. No field holds
/// a String or a str, so every word comes from an enum.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LayersLine {
    pub session_id: ObjectId,
    /// The switch as the pump read it: under `shadow`, `(shadow)` follows
    /// `layers`.
    pub mode: Mode,
    pub on: bool,
    pub why: LayerWhy,
    /// The windows the lane has read, this one included.
    pub windows: u64,
    /// The window that closed.
    pub window: LayerWindow,
}

/// FR-148 P4b-6 step 6e — `line`, at INFO.
pub fn emit_layers(line: &LayersLine) {
    let tag = match line.mode {
        Mode::Shadow => " (shadow)",
        Mode::Off | Mode::On => "",
    };
    info!(
        session = %line.session_id,
        "video layers{}: {} (why={}, loss={}, age_p90_ms={}, windows={}, qp={}, bpf={}, carrier={}, tcp_end={})",
        tag,
        if line.on { "on" } else { "off" },
        line.why.word(),
        LossOrNone(line.window.loss),
        NumOrNone(line.window.age_p90.map(ms)),
        line.windows,
        NumOrNone(line.window.qp),
        NumOrNone(line.window.bpf),
        line.window.carrier.word(),
        line.window.tcp_end.word(),
    );
}

/// FR-148 P4b-6 step 6e — a lane's layering verdict, and its open window.
struct Layers {
    verdict: LayerVerdict,
    /// The windows read, from the first.
    windows: u64,
    /// The first window's line, said.
    said: bool,
    window: Window,
}

/// FR-148 P4b-6 step 6e — an open window: from the frame that opened it, the
/// gauges and what was made as they stood then, and the bytes of its frames
/// written whole, those on `video-bytes` among them, and their ages at their
/// road, each a counter's add.
struct Window {
    start: Instant,
    gauges: Option<Gauges>,
    made: Made,
    written: u64,
    /// The bytes of the frames written whole on `video-bytes`: the chunks
    /// SCTP's loss events count ([`loss`]).
    video_bytes: u64,
    ages: [u32; AGE_STEPS],
    aged: u32,
}

impl Window {
    fn open(start: Instant, gauges: Option<Gauges>, made: Made) -> Self {
        Self {
            start,
            gauges,
            made,
            written: 0,
            video_bytes: 0,
            ages: [0; AGE_STEPS],
            aged: 0,
        }
    }

    /// The next window, from `start`, in place.
    fn reopen(&mut self, start: Instant, gauges: Option<Gauges>, made: Made) {
        self.start = start;
        self.gauges = gauges;
        self.made = made;
        self.written = 0;
        self.video_bytes = 0;
        self.ages.fill(0);
        self.aged = 0;
    }

    /// A frame's age at its road.
    fn age(&mut self, age: Duration) {
        let step = usize::try_from(ms(age)).map_or(AGE_STEPS - 1, |ms| ms.min(AGE_STEPS - 1));
        self.ages[step] = self.ages[step].saturating_add(1);
        self.aged = self.aged.saturating_add(1);
    }

    /// The ages' 90th percentile, by nearest rank; `None` with none.
    fn age_p90(&self) -> Option<Duration> {
        let rank = u64::from(self.aged).saturating_mul(9).div_ceil(10);
        if rank == 0 {
            return None;
        }
        let mut seen = 0_u64;
        let step = self.ages.iter().position(|&n| {
            seen += u64::from(n);
            seen >= rank
        })?;
        Some(Duration::from_millis(step as u64))
    }

    /// The window, read with the gauges and what was made as they stand at its
    /// close, and the carrier as the pump last read it.
    fn close(
        &self,
        gauges: Option<Gauges>,
        made: Made,
        carrier: (CarrierClass, TcpEnd),
    ) -> LayerWindow {
        let made = made.since(self.made);
        LayerWindow {
            written: self.written,
            loss: loss(self.gauges, gauges, self.video_bytes),
            age_p90: self.age_p90(),
            qp: made.qp(),
            bpf: made.bytes_per_frame(),
            carrier: carrier.0,
            tcp_end: carrier.1,
        }
    }
}

/// FR-148 P4b-6 step 6e — SCTP's loss events between two looks at the gauges
/// (fast retransmissions and T3-rtx expiries, association-wide), over the
/// chunks that `video_bytes`, the bytes of the frames written whole on
/// `video-bytes`, fill. A `video-deadline` chunk that is reported missing is
/// abandoned, never retransmitted, so the events count no chunk of that
/// channel, and its bytes are not in the count either. `None` when no byte
/// rode `video-bytes`: a window on `video-deadline` alone is decided by its
/// age, as a window with no gauges is.
fn loss(start: Option<Gauges>, end: Option<Gauges>, video_bytes: u64) -> Option<f64> {
    let (start, end) = (start?, end?);
    if end.max_payload == 0 || video_bytes == 0 {
        return None;
    }
    let events = |g: Gauges| g.fast_retransmits.saturating_add(g.t3_expiries);
    let lost = events(end).saturating_sub(events(start));
    Some(lost as f64 * f64::from(end.max_payload) / video_bytes as f64)
}

impl<W: Wire> Lane<W> {
    /// FR-148 P4b-6 step 6e — at a frame's turn, under `shadow` and `on`: the
    /// layering verdict's window. The first opens at the first frame after an
    /// encoder that can layer took the switch, so a lane whose switch no such
    /// encoder holds (the FFmpeg pump's) never runs a verdict; each closes at
    /// the first frame at or past its end, which opens the next. A closed
    /// window is read with `can_layer`'s facts; its line is said at a change
    /// and at the first window, and its state left for the `path delivery`
    /// line. Under `on` a change sets the switch, and nothing else: the
    /// encoder lands it on a key frame of its own. A fact that blocks layering
    /// turned the switch off where it was stored, before the next encode
    /// ([`Block`]); the close reads it with the facts as they stand, so a fact
    /// gone by the close still turns the verdict off and names it.
    fn layers_at(&mut self, now: Instant) {
        let holder = self.switch.holder();
        let due = match &self.layers {
            None => holder != Holder::Unheld,
            Some(layers) => now.saturating_duration_since(layers.window.start) >= LAYER_WINDOW,
        };
        if !due {
            return;
        }
        let gauges = self.wire.gauges();
        let made = self.switch.made_so_far();
        let carrier = self.carrier();
        // The facts that blocked layering where they were stored, since the
        // last close, each read as failing even when gone by now.
        let blocks = self.switch.take_blocks();
        let facts = LayerFacts {
            mode: self.counters.mode,
            declared: self.wire.declared() && !blocks.has(Block::Undeclared),
            cell: matches!(holder, Holder::Libvpx { .. }) && !blocks.has(Block::Cell),
            follower: self.followed.load(Relaxed) || blocks.has(Block::Follower),
            cbr: holder == Holder::Libvpx { cbr: true } && !blocks.has(Block::Vbr),
        };
        let Some(layers) = self.layers.as_deref_mut() else {
            self.layers = Some(Box::new(Layers {
                verdict: LayerVerdict::new(),
                windows: 0,
                said: false,
                window: Window::open(now, gauges, made),
            }));
            return;
        };
        let window = layers.window.close(gauges, made, carrier);
        let changed = layers.verdict.read(facts, &window);
        layers.windows += 1;
        if changed && self.counters.mode == Mode::On {
            self.switch.set(layers.verdict.is_on());
        }
        if changed || !layers.said {
            layers.said = true;
            emit_layers(&LayersLine {
                session_id: self.session_id,
                mode: self.counters.mode,
                on: layers.verdict.is_on(),
                why: layers.verdict.why(),
                windows: layers.windows,
                window,
            });
        }
        self.counters.note_layers(layers.verdict.read_out());
        layers.window.reopen(now, gauges, made);
    }
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session_carrier::{CandidateKind, RemoteRelay};
    use CarrierClass as C;

    /// `video-bytes`' stream in the rig, and `video-deadline`'s.
    const BYTES: u16 = 1;
    const DL: u16 = 3;

    #[derive(Default)]
    struct State {
        bytes: Option<u16>,
        deadline: Option<u16>,
        mark_ok: bool,
        /// FR-148 P4b: why a mark is refused while `mark_ok` is false;
        /// `None`, no such stream.
        refusal: Option<DeadlineMarkRefusal>,
        marks: Vec<u16>,
        /// FR-148 P4b-4: a session's gate the lane's frames reach.
        gate: Option<(Arc<KeyframeGate>, ObjectId)>,
        /// FR-148 P4b-5a: what the association's gauges read, as a look
        /// gives them; `None`, no association or its slot held.
        gauges: Option<Gauges>,
        /// FR-148 P4b-5a: the lane's looks at them.
        gauge_reads: u32,
        /// FR-148 P4b-6: whether the viewer declared it can order frames,
        /// unless `report` is set, whose newest declaration it then reads.
        declared: bool,
        /// FR-148 P4b-6: the session's slot for the viewer's reports, as
        /// `SessionWire` reads the declaration there.
        report: Option<Arc<ViewerRelayReport>>,
    }

    /// A session's wire, scripted: its channels are their stream ids.
    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<State>>);

    impl Fake {
        fn new() -> Self {
            let fake = Fake::default();
            {
                let mut s = fake.st();
                s.bytes = Some(BYTES);
                s.deadline = Some(DL);
                s.mark_ok = true;
            }
            fake
        }

        fn st(&self) -> std::sync::MutexGuard<'_, State> {
            self.0.lock().unwrap()
        }
    }

    impl Wire for Fake {
        type Dc = u16;
        type Held = ();

        async fn bytes(&self) -> ((), Option<u16>) {
            ((), self.st().bytes)
        }

        async fn deadline(&self) -> Option<u16> {
            self.st().deadline
        }

        fn declared(&self) -> bool {
            let s = self.st();
            match &s.report {
                Some(report) => report.declared(),
                None => s.declared,
            }
        }

        fn stream(dc: &u16) -> u16 {
            *dc
        }

        async fn mark(&self, dc: &u16) -> Result<(), DeadlineMarkRefusal> {
            let mut s = self.st();
            s.marks.push(*dc);
            match s.mark_ok {
                true => Ok(()),
                false => Err(s.refusal.unwrap_or(DeadlineMarkRefusal::NoStream)),
            }
        }

        fn frame_done(&self, now: Instant, scope: Scope, key_written: Option<u64>) {
            let gate = self.st().gate.clone();
            if let Some((gate, id)) = gate {
                gate.on_frame(id, now, scope, key_written);
            }
        }

        fn gauges(&mut self) -> Option<Gauges> {
            let mut s = self.st();
            s.gauge_reads += 1;
            s.gauges
        }
    }

    fn sid() -> ObjectId {
        ObjectId::parse_str("65a1b2c3d4e5f60718293a4c").unwrap()
    }

    /// FR-148 P4b-4 — a gate over a fresh flag, for a session of its own,
    /// its rate `rate_bps`.
    fn gate_at(rate_bps: Option<u64>) -> (KeyframeGate, Arc<AtomicBool>, ObjectId) {
        let flag = Arc::new(AtomicBool::new(false));
        let gate = KeyframeGate::new(Arc::clone(&flag));
        gate.set_rate(rate_bps);
        (gate, flag, ObjectId::new())
    }

    /// The rule's scope: `on`, the lane's discardable frames on
    /// `video-deadline`.
    const RULE: Scope = Scope {
        mode: Mode::On,
        deadline: true,
    };

    /// N12's split of a session's key frame asks.
    fn split(id: ObjectId) -> KeyframeSplit {
        crate::session_telemetry::counters(id).keyframe_split()
    }

    /// The cells' draws (xorshift64), from `seed`.
    fn draws(seed: u64) -> impl FnMut() -> u64 {
        let mut state = seed;
        move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        }
    }

    /// A lane on a scripted wire, its counts and its class, and a clock that
    /// moves 10 ms a frame. FR-148 P4b-6 step 6e — and the pump's switch,
    /// which no encoder holds until a cell says one does, its follower flag,
    /// and the loss events the scripted gauges have counted.
    struct Rig {
        fake: Fake,
        lane: Lane<Fake>,
        counters: Arc<Counters>,
        class: Arc<AtomicU8>,
        t: Instant,
        switch: Layering,
        followed: Arc<AtomicBool>,
        lost: u64,
    }

    impl Rig {
        fn new(mode: Mode) -> Self {
            Self::with(mode, true)
        }

        fn with(mode: Mode, framed: bool) -> Self {
            let fake = Fake::new();
            let counters = Arc::new(Counters::new(mode));
            let class = Arc::new(AtomicU8::new(C::Unknown.code()));
            let (switch, followed) = (Layering::new(), Arc::new(AtomicBool::new(false)));
            let lane = Lane::new(
                fake.clone(),
                sid(),
                Arc::clone(&counters),
                Arc::clone(&class),
                framed,
            )
            .layered(switch.clone(), Arc::clone(&followed));
            Self {
                fake,
                lane,
                counters,
                class,
                t: Instant::now() + Duration::from_secs(60),
                switch,
                followed,
                lost: 0,
            }
        }

        /// The class a pump's read stored.
        fn class(&self, class: CarrierClass) {
            self.class.store(class.code(), Relaxed);
        }

        /// One frame, `age_ms` old at its turn: its channel and number when
        /// written. A `bool` is a key frame or a referenced delta.
        fn frame(&mut self, kind: impl Into<FrameKind>, age_ms: u64) -> Option<(u16, u32)> {
            self.sized(kind, age_ms, 1_000)
        }

        /// [`Self::frame`], `len` bytes long.
        fn sized(
            &mut self,
            kind: impl Into<FrameKind>,
            age_ms: u64,
            len: usize,
        ) -> Option<(u16, u32)> {
            self.t += Duration::from_millis(10);
            let enqueued = self.t - Duration::from_millis(age_ms);
            futures::executor::block_on(self.lane.route_at(kind, len, enqueued, self.t))
                .map(|r| (r.dc, r.frame_seq))
        }

        /// FR-148 P4b-6 — a discardable frame, `age_ms` old at its turn.
        fn disc(&mut self, age_ms: u64) -> Option<(u16, u32)> {
            self.frame(FrameKind::Discardable, age_ms)
        }

        /// FR-148 P4b-6 — the viewer's newest declaration, as the scripted
        /// wire gives it.
        fn declare(&self, lanes: bool) {
            self.fake.st().declared = lanes;
        }

        /// FR-148 P4b-4 — the lane's frames go through a session's gate,
        /// whose rate is `rate_bps`: the gate, its flag and the session.
        fn gated(
            &mut self,
            rate_bps: Option<u64>,
        ) -> (Arc<KeyframeGate>, Arc<AtomicBool>, ObjectId) {
            let (gate, flag, id) = gate_at(rate_bps);
            let gate = Arc::new(gate);
            self.fake.st().gate = Some((Arc::clone(&gate), id));
            (gate, flag, id)
        }

        /// Frames on time, until the next one is due at `at`.
        fn deltas_until(&mut self, at: Instant) {
            while self.t + Duration::from_millis(10) < at {
                self.delta();
            }
        }

        fn key(&mut self) -> Option<(u16, u32)> {
            self.frame(true, 0)
        }

        fn delta(&mut self) -> Option<(u16, u32)> {
            self.frame(false, 0)
        }

        /// FR-148 P4b-5a — [`Self::frame`] as the send task takes it: routed,
        /// then its chunks sent, every one without error (`ok`) or not, and
        /// the lane told in the arm's condition.
        fn sent(
            &mut self,
            kind: impl Into<FrameKind>,
            age_ms: u64,
            ok: bool,
        ) -> Option<(u16, u32)> {
            self.t += Duration::from_millis(10);
            let enqueued = self.t - Duration::from_millis(age_ms);
            let out =
                futures::executor::block_on(self.lane.route_at(kind, 1_000, enqueued, self.t))?;
            assert_eq!(
                self.lane.written_at(&out, ok, self.t),
                ok,
                "the arm's condition"
            );
            Some((out.dc, out.frame_seq))
        }

        /// FR-148 P4b-5a — a frame `len` bytes long, on time, its turn at
        /// `at`.
        fn wrote_at(
            &mut self,
            at: Instant,
            kind: impl Into<FrameKind>,
            len: usize,
        ) -> Option<(u16, u32)> {
            self.t = at;
            futures::executor::block_on(self.lane.route_at(kind, len, at, at))
                .map(|r| (r.dc, r.frame_seq))
        }

        /// FR-148 P4b-6 step 6e — one of the verdict's windows: `frames`
        /// referenced deltas of one chunk each (1,200 bytes, the scripted
        /// association's `max_payload`), one `LAYER_WINDOW / frames` after the
        /// other, each `age_ms` old at its road and sent whole; and `lost` loss
        /// events on the gauges after its first frame, which closes the window
        /// before it.
        fn window(&mut self, frames: u32, age_ms: u64, lost: u64) {
            self.window_sent(frames, age_ms, lost, true);
        }

        /// [`Self::window`], each frame's send `ok` or failed.
        fn window_sent(&mut self, frames: u32, age_ms: u64, lost: u64, ok: bool) {
            let step = LAYER_WINDOW / frames;
            for i in 0..frames {
                self.t += step;
                self.fake.st().gauges = Some(Gauges {
                    max_payload: 1_200,
                    fast_retransmits: self.lost,
                    ..Gauges::default()
                });
                let enqueued = self.t - Duration::from_millis(age_ms);
                let routed =
                    futures::executor::block_on(self.lane.route_at(false, 1_200, enqueued, self.t));
                if let Some(out) = routed {
                    assert_eq!(self.lane.written_at(&out, ok, self.t), ok);
                }
                if i == 0 {
                    self.lost += lost;
                }
            }
        }

        /// FR-148 P4b-6 step 6e — [`Self::window`], frame `i` of kind
        /// `kind(i)` and `len` bytes long, each `age_ms` old at its road and
        /// sent whole; its first frame closes the open window, so the window
        /// it opens holds its frames alone: the stream each frame rode.
        fn window_kinds(
            &mut self,
            frames: u32,
            len: usize,
            age_ms: u64,
            lost: u64,
            kind: impl Fn(u32) -> FrameKind,
        ) -> Vec<u16> {
            let step = LAYER_WINDOW / frames;
            if let Some(layers) = self.lane.layers.as_deref() {
                self.t = self.t.max(layers.window.start + LAYER_WINDOW - step);
            }
            let mut rode = Vec::new();
            for i in 0..frames {
                self.t += step;
                self.fake.st().gauges = Some(Gauges {
                    max_payload: 1_200,
                    fast_retransmits: self.lost,
                    ..Gauges::default()
                });
                let enqueued = self.t - Duration::from_millis(age_ms);
                let routed =
                    futures::executor::block_on(self.lane.route_at(kind(i), len, enqueued, self.t));
                if let Some(out) = routed {
                    rode.push(out.dc);
                    assert!(self.lane.written_at(&out, true, self.t));
                }
                if i == 0 {
                    self.lost += lost;
                }
            }
            rode
        }

        /// FR-148 P4b-6 step 6e — the open window's loss, as its close reads
        /// it with the gauges as they stand.
        fn loss_now(&self) -> Option<f64> {
            let layers = self.lane.layers.as_deref().expect("a verdict runs");
            let gauges = self.fake.st().gauges;
            let made = self.switch.made_so_far();
            layers.window.close(gauges, made, self.lane.carrier()).loss
        }

        /// FR-148 P4b-6 step 6e — the lane takes `pump`'s switch and follower
        /// flag, as [`Pump::lane`] gives them.
        fn share(&mut self, pump: &Pump) {
            self.switch = pump.layering();
            self.followed = Arc::clone(&pump.followed);
            self.lane.switch = pump.layering();
            self.lane.followed = Arc::clone(&pump.followed);
        }
    }

    /// What `f` logged, beside what it returned.
    #[expect(
        clippy::disallowed_methods,
        reason = "a test's own log capture, never a console (root clippy.toml, #3938)"
    )]
    fn logged<T>(f: impl FnOnce() -> T) -> (T, String) {
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        // Two dispatchers, never one: with one, a callsite's interest is taken
        // once for every thread.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = tracing_subscriber::fmt()
            .with_target(false)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let out = tracing::subscriber::with_default(subscriber, f);
        let text = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
        (out, text)
    }

    /// FR-148 P4b-3 — the class, from a selected pair: the agent's own relay
    /// by what carries it (the carrier line's `relay_transport`); a mesh pair
    /// by the overlay's tier, any tier but `Direct` a relay (as
    /// `overlay_remote_is_relay_tier` reads it); `unknown` for the far end's
    /// relay, a relay with no stamp, an unspecified candidate, and a mesh pair
    /// the overlay said nothing about, never `direct` by default.
    #[test]
    fn the_class_is_read_from_the_selected_pair() {
        use CandidateKind::{Host, Prflx, Relay, Srflx, Unspecified};
        let pair = |local, remote, addr: &str| PairView {
            local_kind: local,
            remote_kind: remote,
            local_addr: "192.0.2.10".into(),
            remote_addr: addr.into(),
            remote_relay: RemoteRelay::NotShown,
        };
        let (far, mesh) = ("198.51.100.7", "100.64.0.9");
        let tier = |kind: &str| Some(OverlayPath::Relay(Some(kind.into())));
        use RelayTransport as T;
        for (p, relay, rides, overlay, want) in [
            (pair(Host, Host, far), T::NoRelay, false, None, C::Direct),
            (pair(Srflx, Prflx, far), T::NoRelay, false, None, C::Direct),
            (pair(Relay, Host, far), T::Udp, false, None, C::TurnUdp),
            (pair(Relay, Srflx, far), T::Tcp, false, None, C::TurnTcp),
            (pair(Relay, Relay, far), T::Tls, false, None, C::TurnTls),
            (pair(Relay, Host, far), T::Unknown, false, None, C::Unknown),
            (pair(Host, Relay, far), T::NoRelay, false, None, C::Unknown),
            (
                pair(Unspecified, Host, far),
                T::Unknown,
                false,
                None,
                C::Unknown,
            ),
            (
                pair(Host, Host, mesh),
                T::NoRelay,
                true,
                Some(OverlayPath::Direct),
                C::MeshDirect,
            ),
            (
                pair(Host, Host, mesh),
                T::NoRelay,
                true,
                tier("derp"),
                C::MeshRelay,
            ),
            (
                pair(Host, Host, mesh),
                T::NoRelay,
                true,
                tier("turn"),
                C::MeshRelay,
            ),
            (
                pair(Host, Host, mesh),
                T::NoRelay,
                true,
                tier("org"),
                C::MeshRelay,
            ),
            (
                pair(Host, Host, mesh),
                T::NoRelay,
                true,
                Some(OverlayPath::Relay(None)),
                C::MeshRelay,
            ),
            (
                pair(Host, Host, mesh),
                T::NoRelay,
                true,
                Some(OverlayPath::Other("blocked".into())),
                C::MeshRelay,
            ),
            (pair(Host, Host, mesh), T::NoRelay, true, None, C::Unknown),
        ] {
            assert_eq!(
                class_of(&p, relay, rides, overlay.as_ref()),
                want,
                "{p:?} {relay:?} {rides} {overlay:?}"
            );
        }
    }

    /// #3259 — a (host, prflx) pair whose prflx is the far end's relay
    /// follows the carrier label: `turn` with no relay of the agent's under
    /// it, so `unknown`, as a signalled relay remote gives. The same pair
    /// with nothing to show a relay stays `direct`, and so does one whose
    /// read could not say (`remote_relay` `unknown`). Either class gives the
    /// video channel the same end: `TcpEnd::of` is unchanged.
    #[test]
    fn a_prflx_at_the_far_ends_relay_is_classed_as_its_relay() {
        use CandidateKind::{Host, Prflx, Relay};
        let pair = |remote, remote_relay| PairView {
            local_kind: Host,
            remote_kind: remote,
            local_addr: "192.0.2.10".into(),
            remote_addr: "198.51.100.7".into(),
            remote_relay,
        };
        let at_the_relay = pair(Prflx, RemoteRelay::Signalled);
        let not_shown = pair(Prflx, RemoteRelay::NotShown);
        let unread = pair(Prflx, RemoteRelay::Unknown);
        let signalled = pair(Relay, RemoteRelay::Signalled);
        let none = RelayTransport::NoRelay;
        assert_eq!(class_of(&at_the_relay, none, false, None), C::Unknown);
        assert_eq!(class_of(&signalled, none, false, None), C::Unknown);
        assert_eq!(class_of(&not_shown, none, false, None), C::Direct);
        assert_eq!(class_of(&unread, none, false, None), C::Direct);
        for off_mesh in [false, true] {
            for viewer in [
                None,
                Some(ViewerRelay::Udp),
                Some(ViewerRelay::Tcp),
                Some(ViewerRelay::Tls),
            ] {
                assert_eq!(
                    TcpEnd::of(C::Unknown, off_mesh, viewer),
                    TcpEnd::of(C::Direct, off_mesh, viewer),
                    "{off_mesh} {viewer:?}"
                );
            }
        }
    }

    /// FR-148 P4b-3 — never `detect_constrained_transport`'s 3 s default:
    /// with no pair selected the class read at a pump's start, and at each
    /// re-check, is `unknown`.
    #[tokio::test]
    async fn with_no_pair_selected_the_class_is_unknown() {
        // #4500 — a peer on loopback only.
        let pc = crate::test_net::api()
            .new_peer_connection(Default::default())
            .await
            .expect("a peer connection");
        for mode in [Mode::Shadow, Mode::On] {
            let counters = Arc::new(Counters::new(mode));
            let pump = Pump::start(sid(), &pc, &counters).await;
            assert_eq!(C::of_code(pump.class.load(Relaxed)), C::Unknown);
            pump.class.store(C::TurnTcp.code(), Relaxed);
            pump.read(&pc).await;
            assert_eq!(C::of_code(pump.class.load(Relaxed)), C::Unknown, "re-read");
        }
        pc.close().await.expect("closed");
    }

    /// FR-148 P4b-3b — a session whose viewer reports its relay, under
    /// `mode`: its `Session`, registered as `AgentPeer::new` registers it, a
    /// pump that serves it, and a lane on a scripted wire that names the
    /// pump's reads in its lines and reads the viewer's declaration from the
    /// session's slot (FR-148 P4b-6). Each has a fresh id, since sessions are
    /// found by id. FR-148 P4b-6 step 6e — the lane holds the pump's switch and
    /// follower flag, as `Pump::lane` gives them.
    fn ends(mode: Mode) -> (Arc<Session>, Pump, Rig) {
        let id = ObjectId::new();
        let session = Session::register(id, Arc::new(AtomicBool::new(false)));
        let mut rig = Rig::new(mode);
        let mut pump = Pump::new(id, &rig.counters);
        pump.class = Arc::clone(&rig.class);
        rig.fake.st().report = Some(session.viewer_relay());
        rig.share(&pump);
        (session, pump, rig)
    }

    /// One `rc:decodestat` as the viewer sends it, with `relay` as given or
    /// without the key.
    fn decodestat(relay: Option<serde_json::Value>) -> serde_json::Value {
        let mut val =
            serde_json::json!({ "t": "rc:decodestat", "fps": 30, "struggling": false, "de": 1 });
        if let Some(relay) = relay {
            val["relay"] = relay;
        }
        val
    }

    /// FR-148 P4b-6 — one `rc:decodestat` with `lanes` as given, or without
    /// the key.
    fn lanes(value: Option<serde_json::Value>) -> serde_json::Value {
        let mut val = decodestat(None);
        if let Some(value) = value {
            val["lanes"] = value;
        }
        val
    }

    /// The viewer reports `relay` (`None`: an `rc:decodestat` without it) and
    /// the pump then reads the pair: its class, and whether it is off the mesh.
    fn report_and_read(
        session: &Session,
        pump: &Pump,
        relay: Option<&str>,
        class: CarrierClass,
        off_mesh: bool,
    ) {
        session
            .viewer_relay()
            .note(&decodestat(relay.map(Into::into)));
        pump.note(class, off_mesh);
    }

    /// FR-148 P4b-3b cell 3 — `relay` is read by exact equality: `udp`, `tcp`
    /// and `tls` are kept, and anything else, a non-string or an absent key
    /// included, is no report. Each `rc:decodestat` overwrites the session's
    /// report with its arrival time, so one without the key clears it, and so
    /// does one whose value cannot be read.
    #[test]
    fn the_viewer_s_relay_is_read_by_equality_and_the_newest_overwrites() {
        use ViewerRelay::{Tcp, Tls, Udp};
        use serde_json::json;
        for (relay, want) in [
            (Some(json!("udp")), Some(Udp)),
            (Some(json!("tcp")), Some(Tcp)),
            (Some(json!("tls")), Some(Tls)),
            (Some(json!("TLS")), None),
            (Some(json!("tcp ")), None),
            (Some(json!("quic")), None),
            (Some(json!("")), None),
            (Some(json!(1)), None),
            (Some(json!(true)), None),
            (Some(json!(null)), None),
            (Some(json!(["tls"])), None),
            (None, None),
        ] {
            let val = decodestat(relay.clone());
            assert_eq!(ViewerRelay::of_decodestat(&val), want, "{relay:?}");
        }
        assert_eq!(
            ViewerRelay::of_decodestat(&json!({ "t": "rc:decodestat", "relay": { "p": "tls" } })),
            None
        );

        let slot = ViewerRelayReport::default();
        slot.keep();
        let t0 = Instant::now();
        slot.note_at(Some(Tls), t0);
        assert_eq!(slot.newest(), Some((Tls, t0)));
        let t1 = t0 + Duration::from_secs(3_600);
        slot.note_at(Some(Tcp), t1);
        assert_eq!(slot.newest(), Some((Tcp, t1)), "the newest, with its time");
        slot.note(&decodestat(None));
        assert_eq!(slot.newest(), None, "an absent key clears it");
        slot.note(&decodestat(Some(json!("udp"))));
        assert_eq!(slot.newest().map(|(r, _)| r), Some(Udp));
        slot.note(&decodestat(Some(json!("TLS"))));
        assert_eq!(slot.newest(), None, "so does a value it cannot read");
    }

    /// FR-148 P4b-3b — TCP somewhere, read at both ends (D58): the agent's own
    /// class is TCP (TURN over TCP or TLS, a relayed mesh path), or the pair
    /// is selected off the mesh and the viewer's newest report is `tcp` or
    /// `tls`. On the mesh, or with no pair selected, the report is ignored;
    /// with no report the end is the agent's alone. One byte carries a pump's
    /// read to its lane, and a class's code reads back as the class. FR-148
    /// P4b-6 — the end is a fact on the lines: no pick reads it.
    #[test]
    fn tcp_somewhere_reads_both_ends_off_the_mesh() {
        use TcpEnd::{Agent, Both, None as Neither, Viewer};
        use ViewerRelay::{Tcp, Tls, Udp};
        let tcp = [C::TurnTcp, C::TurnTls, C::MeshRelay];
        for class in C::ALL {
            assert_eq!(C::of_code(class.code()), class);
            assert_eq!(class.is_tcp(), tcp.contains(&class), "{class:?}");
        }
        assert_eq!(C::of_code(200), C::Unknown);
        for (class, off_mesh, report, want) in [
            (C::Unknown, true, Some(Tls), Viewer),
            (C::Unknown, true, Some(Tcp), Viewer),
            (C::Unknown, true, Some(Udp), Neither),
            (C::Unknown, true, None, Neither),
            (C::Unknown, false, Some(Tls), Neither),
            (C::Direct, true, Some(Tls), Viewer),
            (C::TurnUdp, true, Some(Tls), Viewer),
            (C::TurnUdp, true, Some(Udp), Neither),
            (C::TurnTls, true, Some(Tcp), Both),
            (C::TurnTcp, true, Some(Tls), Both),
            (C::TurnTcp, true, Some(Udp), Agent),
            (C::TurnTls, true, None, Agent),
            (C::MeshDirect, false, Some(Tcp), Neither),
            (C::MeshDirect, false, Some(Tls), Neither),
            (C::MeshRelay, false, Some(Udp), Agent),
            (C::MeshRelay, false, Some(Tls), Agent),
            (C::MeshRelay, false, None, Agent),
        ] {
            let end = TcpEnd::of(class, off_mesh, report);
            assert_eq!(end, want, "{class:?} off_mesh={off_mesh} {report:?}");
        }
        for class in C::ALL {
            let alone = TcpEnd::of_legs(class.is_tcp(), false);
            assert_eq!(alone, TcpEnd::of(class, true, None), "{class:?}");
            for end in [Neither, Agent, Viewer, Both] {
                let code = read_code(class, end);
                let want = match end {
                    Viewer | Both => TcpEnd::of_legs(class.is_tcp(), true),
                    Neither | Agent => alone,
                };
                assert_eq!(read_of(code), (class, want), "{class:?} {end:?}");
            }
        }
        assert_eq!(
            read_of(C::TurnTcp.code()),
            (C::TurnTcp, Agent),
            "P4b-3's byte"
        );
    }

    /// FR-148 P4b-3b cell 6 — with no pair selected the agent cannot say the
    /// pair is off the mesh, so a report waits for the re-check that reads
    /// one: the class is `unknown` and the end `none`, whatever the report.
    #[tokio::test]
    async fn with_no_pair_selected_the_report_waits_for_one() {
        // #4500 — a peer on loopback only.
        let pc = crate::test_net::api()
            .new_peer_connection(Default::default())
            .await
            .expect("a peer connection");
        for mode in [Mode::Shadow, Mode::On] {
            let id = ObjectId::new();
            let session = Session::register(id, Arc::new(AtomicBool::new(false)));
            let counters = Arc::new(Counters::new(mode));
            let pump = Pump::start(id, &pc, &counters).await;
            session
                .viewer_relay()
                .note(&decodestat(Some(serde_json::json!("tls"))));
            assert!(session.viewer_relay().newest().is_some(), "{mode:?}: kept");
            pump.read(&pc).await;
            let read = read_of(pump.class.load(Relaxed));
            assert_eq!(read, (C::Unknown, TcpEnd::None), "{mode:?}");
        }
        pc.close().await.expect("closed");
    }

    /// FR-148 P4b-3b cell 8 — under `off` the pump finds no session, so the
    /// session keeps nothing, the pump reads nothing and writes no line, and
    /// every frame goes as P4b-3's `off` sends it. Under `shadow` the session
    /// keeps the report, and the shadow lane's line says the road `on` would
    /// give a discardable frame once the viewer declared (FR-148 P4b-6),
    /// while every write goes as under `off`: no mark, no drop, no ask.
    #[tokio::test]
    async fn off_keeps_nothing_and_shadow_shows_the_road_the_report_gives() {
        // #4500 — a peer on loopback only.
        let pc = crate::test_net::api()
            .new_peer_connection(Default::default())
            .await
            .expect("a peer connection");
        let (session, pump, mut rig) = ends(Mode::Off);
        assert!(pump.session.is_none(), "off finds no session");
        let ((), out) = logged(|| {
            session
                .viewer_relay()
                .note(&decodestat(Some(serde_json::json!("tls"))));
            futures::executor::block_on(pump.read(&pc));
        });
        assert_eq!(session.viewer_relay().newest(), None, "nothing kept");
        assert_eq!(pump.class.load(Relaxed), C::Unknown.code(), "nothing read");
        rig.class(C::TurnTcp);
        let (wrote, more) = logged(|| {
            (0..40_u64)
                .map(|i| rig.frame(i % 10 == 0, i * 40))
                .collect::<Vec<_>>()
        });
        let today: Vec<_> = (1..=40).map(|n| Some((BYTES, n))).collect();
        assert_eq!(wrote, today);
        assert_eq!(format!("{out}{more}"), "", "no line under off");
        assert_eq!(rig.counters.take(None), None);
        pc.close().await.expect("closed");

        let (session, pump, mut rig) = ends(Mode::Shadow);
        pump.note(C::Unknown, true);
        assert_eq!(
            (rig.key(), rig.delta()),
            (Some((BYTES, 1)), Some((BYTES, 2)))
        );
        let (_gate, flag, id) = rig.gated(None);
        let (wrote, out) = logged(|| {
            let mut val = decodestat(Some(serde_json::json!("tls")));
            val["lanes"] = serde_json::json!(2);
            session.viewer_relay().note(&val);
            pump.note(C::Unknown, true);
            vec![rig.delta(), rig.disc(0), rig.disc(400), rig.key()]
        });
        assert_eq!(
            wrote,
            [
                Some((BYTES, 3)),
                Some((BYTES, 4)),
                Some((BYTES, 5)),
                Some((BYTES, 6))
            ],
            "off's writes"
        );
        assert!(
            session.viewer_relay().newest().is_some(),
            "kept under shadow"
        );
        let line = "video channel (shadow): discardable frames none -> video-deadline \
                    (carrier=unknown, frame_seq=4, tcp_end=viewer)";
        assert_eq!(out.matches(line).count(), 1, "{out}");
        assert!(rig.fake.st().marks.is_empty(), "no mark");
        assert!(!flag.load(Relaxed), "no ask");
        assert_eq!(
            split(id),
            KeyframeSplit::default(),
            "no ask reached the gate"
        );
        let line = rig.counters.take(None).unwrap();
        assert_eq!((line.late, line.disc_stale), (1, 0), "on's drop, none made");
    }

    /// FR-148 P4b-3b cell 9 — the lines. The class line keeps `from` and
    /// `to`, the agent's own class, and carries `viewer_relay` and `tcp_end`;
    /// it is written when the class, the report or the end changes, and a
    /// report repeated unchanged writes nothing. FR-148 P4b-6 — the line of
    /// the discardable frames' road carries `tcp_end` as a fact, beside
    /// `open`: with no `video-deadline` open, a declared viewer's discardable
    /// frame rides `video-bytes`, whatever the end.
    #[test]
    fn the_lines_name_the_end_that_holds_the_tcp_leg() {
        let (session, pump, _rig) = ends(Mode::On);
        let class_line = |from: &str, to: &str, relay: &str, end: &str| {
            format!(
                "video channel: carrier class (FR-148 P4b-3) session={} from=\"{from}\" \
                 to=\"{to}\" viewer_relay=\"{relay}\" tcp_end=\"{end}\"",
                pump.session_id
            )
        };
        let ((), out) = logged(|| pump.note(C::Unknown, true));
        assert_eq!(out, "", "nothing changed");
        for (relay, class, off_mesh, want) in [
            (
                Some("tls"),
                C::Unknown,
                true,
                Some(("unknown", "unknown", "tls", "viewer")),
            ),
            (Some("tls"), C::Unknown, true, None),
            (
                Some("tls"),
                C::TurnTls,
                true,
                Some(("unknown", "turn_tls", "tls", "both")),
            ),
            (
                Some("udp"),
                C::TurnTls,
                true,
                Some(("turn_tls", "turn_tls", "udp", "agent")),
            ),
            (Some("udp"), C::TurnTls, true, None),
            (
                Some("tls"),
                C::Unknown,
                true,
                Some(("turn_tls", "unknown", "tls", "viewer")),
            ),
            // The pair moved onto the mesh, its class still `unknown`.
            (
                Some("tls"),
                C::Unknown,
                false,
                Some(("unknown", "unknown", "tls", "none")),
            ),
            (
                None,
                C::Unknown,
                false,
                Some(("unknown", "unknown", "none", "none")),
            ),
        ] {
            let ((), out) = logged(|| {
                for _ in 0..5 {
                    report_and_read(&session, &pump, relay, class, off_mesh);
                }
            });
            match want {
                Some((from, to, relay, end)) => {
                    let line = class_line(from, to, relay, end);
                    assert_eq!(out.matches(&line).count(), 1, "{line}\n{out}");
                    assert_eq!(out.matches("carrier class").count(), 1, "{out}");
                }
                None => assert_eq!(out, "", "an unchanged report"),
            }
        }

        let (session, pump, mut rig) = ends(Mode::On);
        rig.fake.st().deadline = None;
        let (wrote, out) = logged(|| {
            let mut val = decodestat(Some(serde_json::json!("tls")));
            val["lanes"] = serde_json::json!(2);
            session.viewer_relay().note(&val);
            pump.note(C::Unknown, true);
            (0..20_u64)
                .map(|i| match i % 10 {
                    0 => rig.key(),
                    5 => rig.disc(0),
                    _ => rig.delta(),
                })
                .collect::<Vec<_>>()
        });
        let today: Vec<_> = (1..=20).map(|n| Some((BYTES, n))).collect();
        assert_eq!(wrote, today, "none open: video-bytes");
        let road = format!(
            "video channel: discardable frames none -> video-bytes (carrier=unknown, \
             frame_seq=6, tcp_end=viewer) session={} declared=true open=false",
            sid()
        );
        assert_eq!(out.matches(&road).count(), 1, "{out}");
        assert_eq!(out.matches("discardable frames").count(), 1, "{out}");
    }

    /// FR-148 P4b-3b — the control channel hands every `rc:decodestat` to the
    /// slot its pumps read: the session's, which `AgentPeer::new` registered,
    /// given to the handler beside the session's gate. The arm notes the
    /// message after everything it did before, with no way out before it, so
    /// one without `relay` clears the report.
    #[test]
    fn the_control_channel_notes_each_decodestat_in_the_session_s_slot() {
        let src = peer_rs();
        let handler = body_of(&src, "fn attach_control_handler(");
        let params = &handler[..handler.find(") {\n").unwrap()];
        let gate = params.find("keyframe_gate: Arc<crate::media_deadline::KeyframeGate>,");
        let slot = params.find("viewer_relay: Arc<crate::media_deadline::ViewerRelayReport>,");
        assert!(gate.unwrap() < slot.unwrap(), "{params}");
        let arm = &handler[handler.find("\"rc:decodestat\" => {").unwrap()..];
        let arm = &arm[..arm.find("\"rc:display-match\" => {").unwrap()];
        assert_eq!(arm.matches("viewer_relay.note(&val);").count(), 1, "{arm}");
        let note = arm.find("viewer_relay.note(&val);").unwrap();
        assert!(arm.find("note_viewer_decodestat(").unwrap() < note, "{arm}");
        assert!(!arm.contains("return"), "{arm}");
        for (wiring, n) in [
            ("let deadline_stash = deadline_for_callback.clone();", 1),
            (
                "keyframe_for_dc,\n                            deadline_stash.viewer_relay(),\n",
                1,
            ),
            ("viewer_relay()", 1),
        ] {
            assert_eq!(src.matches(wiring).count(), n, "{wiring}");
        }
    }

    /// FR-148 P4b-3 — the mark: under `on` only, once per stream, before the
    /// first write on `video-deadline`. FR-148 P4b-6 — tried only for a
    /// declared viewer's discardable frame, the one frame that would ride the
    /// channel: never at a referenced frame, and never while the viewer has
    /// not declared, whatever the carrier. Refused, the frame rides
    /// `video-bytes`, one line says so, and the mark is tried again at the
    /// next such frame (P4b-3 tried it again only at the next key frame);
    /// accepted, that frame rides `video-deadline`, with no key frame asked
    /// or waited for, and the stream is never marked again.
    #[test]
    fn the_mark_comes_once_under_on_before_the_first_write_on_video_deadline() {
        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        let fake = rig.fake.clone();
        assert_eq!(rig.key(), Some((BYTES, 1)));
        assert_eq!(rig.disc(0), Some((BYTES, 2)));
        assert!(fake.st().marks.is_empty(), "undeclared: never marked");
        rig.declare(true);
        for n in 3..=22 {
            assert_eq!(rig.delta(), Some((BYTES, n)));
        }
        assert!(
            fake.st().marks.is_empty(),
            "a referenced frame: never marked"
        );
        let mut lane_marks = Vec::new();
        // The fake answers `mark` before the lane hands the frame back.
        assert_eq!(rig.disc(0), Some((DL, 23)));
        lane_marks.append(&mut fake.st().marks);
        assert_eq!(lane_marks, [DL]);
        rig.class(C::Direct);
        assert_eq!(
            (rig.key(), rig.disc(0)),
            (Some((BYTES, 24)), Some((DL, 25)))
        );
        rig.declare(false);
        assert_eq!(rig.disc(0), Some((BYTES, 26)));
        rig.declare(true);
        assert_eq!(rig.disc(0), Some((DL, 27)));
        assert!(fake.st().marks.is_empty(), "never a second mark");

        for mode in [Mode::Off, Mode::Shadow] {
            let mut rig = Rig::new(mode);
            rig.class(C::TurnTcp);
            rig.declare(true);
            for i in 0..50 {
                let kind = match i % 10 {
                    0 => FrameKind::Key,
                    5 => FrameKind::Discardable,
                    _ => FrameKind::Delta,
                };
                rig.frame(kind, 0);
            }
            assert!(rig.fake.st().marks.is_empty(), "{mode:?}");
        }

        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        rig.declare(true);
        rig.fake.st().mark_ok = false;
        let (wrote, out) = logged(|| {
            let mut wrote = vec![rig.key()];
            for i in 0..5 {
                wrote.push(match i % 2 {
                    0 => rig.disc(0),
                    _ => rig.delta(),
                });
            }
            wrote.push(rig.key());
            wrote
        });
        let today: Vec<_> = (1..=7).map(|n| Some((BYTES, n))).collect();
        assert_eq!(wrote, today, "refused: video-bytes");
        assert_eq!(rig.fake.st().marks, [DL; 3], "each discardable frame");
        assert_eq!(out.matches("was not marked").count(), 1, "{out}");
        rig.fake.st().mark_ok = true;
        assert_eq!(
            rig.delta(),
            Some((BYTES, 8)),
            "a referenced frame tries none"
        );
        assert_eq!(rig.disc(0), Some((DL, 9)), "the next discardable frame");
        assert_eq!(rig.fake.st().marks, [DL; 4]);
        let line = rig.counters.take(None).unwrap();
        assert_eq!((line.late, line.disc_stale), (0, 0), "nothing dropped");
    }

    /// FR-148 P4b — a refused mark is tried again at the lane's next frame
    /// that wants `video-deadline`, and at each one after until one is
    /// accepted, so a session whose encoder sends no key frame unasked (P4b-5's
    /// first `on` runs: none came in 240 s) still reaches `video-deadline`.
    /// FR-148 P4b-6 — it needs no key frame at all: the first discardable
    /// frame after the cause cleared rides `video-deadline`, nothing is
    /// dropped and nothing is asked, and the session's key frame stays on
    /// `video-bytes`, in P4b-5a's ledger too. Until P4b-6 a mark accepted on a
    /// delta started a switch, which dropped that delta and asked its own key
    /// frame. The key frame written restarts the rule's clock (D61): the
    /// viewer's ask 490 ms after it is refused by the gap, and its ask 500 ms
    /// after it passes.
    #[test]
    fn a_refused_mark_reaches_video_deadline_with_no_key_frame_unasked() {
        let ms = Duration::from_millis;
        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        rig.declare(true);
        let (gate, flag, id) = rig.gated(Some(2_000_000));
        rig.fake.st().mark_ok = false;
        // The pump: a key frame at the session's first frame and at the frame
        // after each grant; else a discardable frame and a referenced delta in
        // turn, each sent whole as the send task sends it.
        let frame = |rig: &mut Rig, n: u32| {
            let kind = match (flag.swap(false, Relaxed) || n == 1, n % 2) {
                (true, _) => FrameKind::Key,
                (false, 0) => FrameKind::Discardable,
                (false, _) => FrameKind::Delta,
            };
            (kind, rig.sent(kind, 0, true))
        };
        let mut wrote = vec![frame(&mut rig, 1)];
        let keyed = rig.t;
        wrote.extend((2..=10).map(|n| frame(&mut rig, n)));
        let kind = |n: u32| match (n, n % 2) {
            (1, _) => FrameKind::Key,
            (_, 0) => FrameKind::Discardable,
            _ => FrameKind::Delta,
        };
        let refused: Vec<_> = (1..=10).map(|n| (kind(n), Some((BYTES, n)))).collect();
        assert_eq!(wrote, refused, "refused: video-bytes");
        // The cause clears.
        rig.fake.st().mark_ok = true;
        let wrote: Vec<_> = (11..=14).map(|n| frame(&mut rig, n)).collect();
        assert_eq!(
            wrote,
            [
                (FrameKind::Delta, Some((BYTES, 11))),
                (FrameKind::Discardable, Some((DL, 12))),
                (FrameKind::Delta, Some((BYTES, 13))),
                (FrameKind::Discardable, Some((DL, 14)))
            ],
            "marked at the next discardable frame, which rides video-deadline"
        );
        assert_eq!(
            rig.fake.st().marks,
            [DL; 6],
            "each discardable frame until one was accepted, then none"
        );
        assert!(!flag.load(Relaxed), "nothing asked");
        assert_eq!(split(id), KeyframeSplit::default());
        let line = rig.counters.take(None).unwrap();
        assert_eq!((line.late, line.disc_stale), (0, 0), "nothing dropped");
        assert_eq!(
            line.kf_written,
            (1, 0),
            "the session's one key frame, on video-bytes"
        );
        assert_eq!(line.disc_written, (5, 2));
        assert!(
            !gate.ask_at(id, keyed + ms(490)),
            "the gap, from the key frame"
        );
        assert!(gate.ask_at(id, keyed + ms(500)));
    }

    /// FR-148 P4b — a refused mark's line names why it was refused and the
    /// stream, once: the lane's tries at the discardable frames after it say
    /// nothing more.
    #[test]
    fn a_refused_mark_says_why_and_on_which_stream() {
        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        rig.declare(true);
        rig.fake.st().mark_ok = false;
        let (_, out) = logged(|| {
            rig.key();
            for _ in 0..5 {
                rig.disc(0);
            }
        });
        let said: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("was not marked"))
            .collect();
        assert_eq!(said.len(), 1, "{out}");
        assert!(said[0].contains("reason=no_stream"), "{out}");
        assert!(said[0].contains("stream=3"), "{out}");
    }

    /// FR-148 P4b — each reason a mark is refused for is said once, with the
    /// stream, until a mark is accepted; one accepted after refusals says how
    /// many there were; and after it, a refusal on another stream is said
    /// again. FR-148 P4b-6 — the tries are the declared viewer's discardable
    /// frames, and a frame the mark refused rides `video-bytes`, never
    /// dropped.
    #[test]
    fn each_reason_is_said_once_until_a_mark_is_accepted() {
        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        rig.declare(true);
        let set = |rig: &Rig, why: DeadlineMarkRefusal| {
            let mut s = rig.fake.st();
            s.mark_ok = false;
            s.refusal = Some(why);
        };
        let (wrote, out) = logged(|| {
            set(&rig, DeadlineMarkRefusal::NoAssociation);
            let mut wrote = vec![rig.key(), rig.disc(0), rig.disc(0)];
            set(&rig, DeadlineMarkRefusal::SlotHeld);
            wrote.extend([rig.disc(0), rig.disc(0)]);
            set(&rig, DeadlineMarkRefusal::NoAssociation);
            wrote.push(rig.disc(0));
            rig.fake.st().mark_ok = true;
            wrote.extend([rig.disc(0), rig.key()]);
            // Off it, and back to another stream, refused.
            rig.declare(false);
            wrote.push(rig.disc(0));
            rig.fake.st().deadline = Some(DL + 2);
            set(&rig, DeadlineMarkRefusal::NoAssociation);
            rig.class(C::Direct);
            rig.declare(true);
            wrote.push(rig.disc(0));
            wrote
        });
        let mut today: Vec<_> = (1..=6).map(|n| Some((BYTES, n))).collect();
        today.extend([
            Some((DL, 7)),
            Some((BYTES, 8)),
            Some((BYTES, 9)),
            Some((BYTES, 10)),
        ]);
        assert_eq!(wrote, today);
        assert_eq!(rig.fake.st().marks, [DL, DL, DL, DL, DL, DL, DL + 2]);
        let said: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("was not marked"))
            .collect();
        assert_eq!(said.len(), 3, "{out}");
        for (line, (why, stream)) in said.iter().zip([
            ("no_association", DL),
            ("slot_held", DL),
            ("no_association", DL + 2),
        ]) {
            assert!(line.contains(&format!("reason={why}")), "{line}");
            assert!(line.contains(&format!("stream={stream}")), "{line}");
        }
        let late: Vec<&str> = out
            .lines()
            .filter(|l| l.contains("was marked after it was refused"))
            .collect();
        assert_eq!(late.len(), 1, "{out}");
        assert!(late[0].contains("stream=3"), "{out}");
        assert!(late[0].contains("refused=5"), "{out}");
    }

    /// [`logged`], for a future: what it logged while it was polled, beside
    /// its output. The tasks it spawned log to nobody.
    #[expect(
        clippy::disallowed_methods,
        reason = "a test's own log capture, never a console (root clippy.toml, #3938)"
    )]
    async fn logged_async<T>(f: impl Future<Output = T>) -> (T, String) {
        use tracing::instrument::WithSubscriber;
        #[derive(Clone, Default)]
        struct Buf(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Buf {
            fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(b);
                Ok(b.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let buf = Buf::default();
        let writer = buf.clone();
        // Two dispatchers, as `logged` keeps them.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        let subscriber = tracing_subscriber::fmt()
            .with_target(false)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let out = f.with_subscriber(subscriber).await;
        let text = String::from_utf8_lossy(&buf.0.lock().unwrap()).into_owned();
        (out, text)
    }

    /// FR-148 P4b — a session's two ends, both webrtc-rs peers in this
    /// process, every candidate in the SDP, as `peer.rs`'s `Pair` joins a
    /// `files` channel. The viewer opens its channels in the browser's order
    /// and shapes (`useRemoteControl.ts`): `input`, unordered with no
    /// retransmits, then `control`, `video-bytes`, and `video-deadline`
    /// beside it, unordered with no retransmits. The daemon's end takes them
    /// through the vendored webrtc's accept path, into the stashes
    /// `AgentPeer`'s `on_data_channel` arms fill (`video-bytes` into the stash
    /// its pump reads, `video-deadline` into the session's,
    /// [`Session::stash`]). The mark's own cell in `media_delivery` joins two
    /// SCTP associations, and never reaches that accept path, where the id
    /// was lost.
    ///
    /// The daemon answers as the DTLS client, as today, or as the server
    /// (`daemon_server`), the viewer then the client, whose streams are even.
    /// A browser that is the DTLS client opens `input`, its first channel, on
    /// stream 0. A webrtc-rs client never opens a channel in band on stream 0
    /// (the channel's own placeholder id, 0, counts as taken in
    /// `generate_and_set_data_channel_id`), so there both ends open `input`
    /// negotiated on stream 0.
    struct Ends {
        viewer_pc: Arc<RTCPeerConnection>,
        daemon_pc: Arc<RTCPeerConnection>,
        session_id: ObjectId,
        _session: Arc<Session>,
        bytes: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>>,
        /// The viewer's channels, label and id, in the order it opened them.
        viewer: Vec<(String, u16)>,
        /// The channels the daemon's handler saw, label and id there.
        accepted: Arc<Mutex<Vec<(String, u16)>>>,
    }

    impl Ends {
        async fn open(daemon_server: bool) -> Self {
            use webrtc::api::APIBuilder;
            use webrtc::data_channel::data_channel_init::RTCDataChannelInit;
            use webrtc::dtls_transport::dtls_role::DTLSRole;

            let session_id = ObjectId::new();
            let session = Session::register(session_id, Arc::new(AtomicBool::new(false)));
            // Both ends gather on loopback, with no mDNS socket (#4500).
            let mut daemon_setting = crate::test_net::setting_engine();
            if daemon_server {
                daemon_setting
                    .set_answering_dtls_role(DTLSRole::Server)
                    .expect("a DTLS role");
            }
            let viewer_pc = Arc::new(
                crate::test_net::api()
                    .new_peer_connection(Default::default())
                    .await
                    .expect("the viewer's peer"),
            );
            let daemon_pc = Arc::new(
                APIBuilder::new()
                    .with_setting_engine(daemon_setting)
                    .build()
                    .new_peer_connection(Default::default())
                    .await
                    .expect("the daemon's peer"),
            );
            let unordered = |negotiated: Option<u16>| {
                Some(RTCDataChannelInit {
                    ordered: Some(false),
                    max_retransmits: Some(0),
                    negotiated,
                    ..Default::default()
                })
            };
            let stream_0 = daemon_server.then_some(0);
            if daemon_server {
                daemon_pc
                    .create_data_channel("input", unordered(stream_0))
                    .await
                    .expect("input");
            }
            let mut opened = vec![];
            for (label, init) in [
                ("input", unordered(stream_0)),
                ("control", None),
                (BYTES_LABEL, None),
                (DEADLINE_LABEL, unordered(None)),
            ] {
                let dc = viewer_pc
                    .create_data_channel(label, init)
                    .await
                    .expect("a channel");
                opened.push(dc);
            }

            let accepted: Arc<Mutex<Vec<(String, u16)>>> = Arc::default();
            let bytes: Arc<tokio::sync::Mutex<Option<Arc<RTCDataChannel>>>> = Arc::default();
            {
                let accepted = Arc::clone(&accepted);
                let bytes = Arc::clone(&bytes);
                let session = Arc::clone(&session);
                daemon_pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
                    accepted
                        .lock()
                        .unwrap()
                        .push((dc.label().to_owned(), dc.id()));
                    let bytes = Arc::clone(&bytes);
                    let session = Arc::clone(&session);
                    Box::pin(async move {
                        match dc.label() {
                            BYTES_LABEL => *bytes.lock().await = Some(dc.clone()),
                            DEADLINE_LABEL => session.stash(dc.clone()).await,
                            _ => {}
                        }
                    })
                }));
            }

            let offer = viewer_pc.create_offer(None).await.expect("an offer");
            let mut gathered = viewer_pc.gathering_complete_promise().await;
            viewer_pc
                .set_local_description(offer)
                .await
                .expect("the offer");
            let _ = gathered.recv().await;
            let offer = viewer_pc.local_description().await.expect("a local offer");
            daemon_pc
                .set_remote_description(offer)
                .await
                .expect("the offer");
            let answer = daemon_pc.create_answer(None).await.expect("an answer");
            let mut gathered = daemon_pc.gathering_complete_promise().await;
            daemon_pc
                .set_local_description(answer)
                .await
                .expect("the answer");
            let _ = gathered.recv().await;
            let answer = daemon_pc.local_description().await.expect("a local answer");
            viewer_pc
                .set_remote_description(answer)
                .await
                .expect("the answer");

            let open = |dc: Option<&Arc<RTCDataChannel>>| {
                dc.is_some_and(|dc| dc.ready_state() == RTCDataChannelState::Open)
            };
            let until = tokio::time::Instant::now() + Duration::from_secs(30);
            loop {
                let both = open(bytes.lock().await.as_ref())
                    && open(session.deadline.lock().await.as_ref())
                    && opened.iter().all(|dc| open(Some(dc)));
                if both {
                    break;
                }
                assert!(
                    tokio::time::Instant::now() < until,
                    "the session's channels never opened"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let viewer = opened
                .iter()
                .map(|dc| (dc.label().to_owned(), dc.id()))
                .collect();
            Self {
                viewer_pc,
                daemon_pc,
                session_id,
                _session: session,
                bytes,
                viewer,
                accepted,
            }
        }

        /// The viewer's channels, label and id, in the order it opened them.
        fn viewer_ids(&self) -> Vec<(String, u16)> {
            self.viewer.clone()
        }

        /// The viewer's id of its channel `label`, and the id the daemon's
        /// handler saw for it.
        fn ids_of(&self, label: &str) -> (u16, Option<u16>) {
            let viewer = self.viewer.iter().find(|(l, _)| l == label).expect(label);
            let accepted = self.accepted.lock().unwrap();
            let seen = accepted.iter().find(|(l, _)| l == label).map(|(_, id)| *id);
            (viewer.1, seen)
        }

        /// The session's first two frames under `on`, TCP at the daemon's
        /// end, the viewer declared, as a send task takes them: a key frame,
        /// then a discardable frame (FR-148 P4b-6). For each, the channel its
        /// lane put it on and the streams the association has marked then;
        /// the discardable frame's channel label; and what the lane said.
        async fn first_frames(&self) -> ([Channel; 2], String, [Option<Vec<u16>>; 2], String) {
            let counters = Arc::new(Counters::new(Mode::On));
            let pump = Pump::start(self.session_id, &self.daemon_pc, &counters).await;
            pump.note(C::TurnTcp, false);
            Session::of(self.session_id)
                .expect("the session")
                .viewer_relay()
                .note(&lanes(Some(serde_json::json!(2))));
            let mut lane = pump.lane(&self.bytes, &self.daemon_pc, true);
            let key = crate::peer::frame_video_bytes(b"key", true, 1);
            let mut disc = crate::peer::frame_video_bytes(b"disc", false, 2);
            disc[4] |= 0x02;
            // A frame's send holds `video-bytes`' stash while it lives, so each
            // is let go before the next is routed.
            let ((key, key_marked, disc, label), said) = logged_async(async {
                let out = lane.route(&key, Instant::now()).await.expect("written");
                let key = out.channel;
                drop(out);
                let key_marked = self.daemon_pc.sctp().deadline_streams().await;
                let out = lane.route(&disc, Instant::now()).await.expect("written");
                let (disc, label) = (out.channel, out.dc.label().to_owned());
                drop(out);
                (key, key_marked, disc, label)
            })
            .await;
            let marked = self.daemon_pc.sctp().deadline_streams().await;
            ([key, disc], label, [key_marked, marked], said)
        }

        /// Both ends closed. A close runs every step whatever it returns, and
        /// the second end's channels may find the association already gone
        /// (`sending reset packet in non-Established state`), so its answer is
        /// not read, as `peer_close_tests`' pairs do not read theirs.
        async fn close(self) {
            let _ = self.viewer_pc.close().await;
            let _ = self.daemon_pc.close().await;
        }
    }

    /// `(label, id)` pairs, owned, as [`Ends::viewer_ids`] gives them.
    fn named(ids: &[(&str, u16)]) -> Vec<(String, u16)> {
        ids.iter()
            .map(|&(label, id)| (label.to_owned(), id))
            .collect()
    }

    /// FR-148 P4b — the daemon the DTLS client, as it answers today: the
    /// viewer's channels are on odd streams, none of them 0. Its
    /// `video-deadline` comes through the accept path with its stream's id,
    /// the lane marks that stream and no other, and the session's first
    /// discardable frame goes on `video-deadline` (FR-148 P4b-6: its key frame
    /// on `video-bytes`, which marks nothing). P4b-5's first `on` runs: the
    /// mark asked for stream 0, which did not exist, and the session stayed
    /// on `video-bytes`.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_mark_finds_the_viewer_s_video_deadline_when_the_daemon_is_the_dtls_client() {
        let ends = Ends::open(false).await;
        let viewer = ends.viewer_ids();
        let (deadline, accepted) = ends.ids_of(DEADLINE_LABEL);
        let (channels, label, marked, said) = ends.first_frames().await;
        let refused = said.matches("was not marked").count();
        ends.close().await;
        assert_eq!(
            viewer,
            named(&[
                ("input", 1),
                ("control", 3),
                (BYTES_LABEL, 5),
                (DEADLINE_LABEL, 7)
            ])
        );
        assert_eq!(
            (accepted, channels, label.as_str(), marked, refused),
            (
                Some(deadline),
                [Channel::Bytes, Channel::Deadline],
                DEADLINE_LABEL,
                [Some(vec![]), Some(vec![deadline])],
                0
            ),
            "{said}"
        );
    }

    /// FR-148 P4b — the daemon the DTLS server, the viewer the client: the
    /// viewer's channels are on even streams, and stream 0 is `input`'s, its
    /// first. The lane marks `video-deadline`'s stream and leaves stream 0
    /// alone. Before, the mark asked for stream 0 and found `input`'s, so the
    /// session went on `video-deadline` with its stream unmarked (its chunks
    /// abandoned at their first send, FR-17's rule), and `input`'s stream was
    /// marked instead.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_mark_leaves_stream_0_alone_when_the_viewer_is_the_dtls_client() {
        let ends = Ends::open(true).await;
        let viewer = ends.viewer_ids();
        let (deadline, accepted) = ends.ids_of(DEADLINE_LABEL);
        let (channels, label, marked, said) = ends.first_frames().await;
        let refused = said.matches("was not marked").count();
        ends.close().await;
        assert_eq!(
            viewer,
            named(&[
                ("input", 0),
                ("control", 2),
                (BYTES_LABEL, 4),
                (DEADLINE_LABEL, 6)
            ])
        );
        assert_eq!(
            (accepted, channels, label.as_str(), marked, refused),
            (
                Some(deadline),
                [Channel::Bytes, Channel::Deadline],
                DEADLINE_LABEL,
                [Some(vec![]), Some(vec![deadline])],
                0
            ),
            "{said}"
        );
    }

    /// FR-148 P4b-3 — `shadow` writes exactly `off`'s bytes, and `off` today's:
    /// over five seeds of random frames, key frames, discardable frames
    /// (FR-148 P4b-6, bit 1 on a key frame too), ages, carrier changes, a
    /// `video-deadline` that comes and goes, a viewer that declares and
    /// undeclares, and a `video-bytes` that is sometimes not there, each
    /// lane's messages, as the send task frames them, equal today's send
    /// task's (`video-bytes`, the next number, while a channel is stashed), in
    /// channel, bytes and order. Neither marks or drops; `shadow`'s roads and
    /// counts say it ran.
    #[test]
    fn shadow_writes_exactly_off_s_bytes() {
        const CHUNK: usize = 16 * 1024;
        fn messages(routed: Option<(u16, u32)>, wire: &[u8]) -> Option<(u16, Vec<Vec<u8>>)> {
            let (dc, seq) = routed?;
            let count = wire.len().div_ceil(CHUNK).max(1) as u16;
            let framed = wire.chunks(CHUNK).enumerate();
            let framed = framed.map(|(i, c)| crate::peer::chunk_framed(seq, i as u16, count, c));
            Some((dc, framed.collect()))
        }
        let (mut roads, mut late) = ([0_u32; 2], 0);
        for seed in [1_u64, 2, 3, 0x0d55, 0x5eed_f00d] {
            let mut state = seed;
            let mut next = move || {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state
            };
            let fake = Fake::new();
            let class = Arc::new(AtomicU8::new(C::Unknown.code()));
            let lane = |mode| {
                let counters = Arc::new(Counters::new(mode));
                let lane = Lane::new(
                    fake.clone(),
                    sid(),
                    Arc::clone(&counters),
                    class.clone(),
                    true,
                );
                (lane, counters)
            };
            let ((mut off, _), (mut shadow, counts)) = (lane(Mode::Off), lane(Mode::Shadow));
            let mut today = 0_u32;
            let t0 = Instant::now() + Duration::from_secs(60);
            for i in 0..3_000_u64 {
                let r = next();
                if r % 97 == 0 {
                    class.store(C::ALL[(r >> 8) as usize % C::ALL.len()].code(), Relaxed);
                }
                let stashed = {
                    let mut s = fake.st();
                    if (r >> 12) % 300 == 0 {
                        s.deadline = s.deadline.xor(Some(DL));
                    }
                    if (r >> 28) % 200 == 0 {
                        s.declared = !s.declared;
                    }
                    s.bytes = ((r >> 20) % 150 != 0).then_some(BYTES);
                    s.bytes.is_some()
                };
                let keyframe = (r >> 44) % 30 == 0;
                let size = match (r >> 50) % 10 {
                    0 => (r >> 16) as usize % 40_000,
                    _ => (r >> 16) as usize % 2_000,
                };
                let payload: Vec<u8> = (0..size).map(|b| (b as u64 ^ i) as u8).collect();
                let mut wire = crate::peer::frame_video_bytes(&payload, keyframe, i);
                if (r >> 36) % 3 == 0 {
                    wire[4] |= 0x02;
                }
                let now = t0 + Duration::from_millis(i * 10);
                let enqueued = now - Duration::from_millis((r >> 54) % 1_500);
                let kind = FrameKind::of(&wire);
                let todays = stashed.then(|| {
                    today += 1;
                    (BYTES, today)
                });
                let run = |lane: &mut Lane<Fake>| {
                    futures::executor::block_on(lane.route_at(kind, wire.len(), enqueued, now))
                        .map(|r| (r.dc, r.frame_seq))
                };
                let want = messages(todays, &wire);
                assert_eq!(
                    messages(run(&mut off), &wire),
                    want,
                    "seed {seed} frame {i}: off"
                );
                assert_eq!(
                    messages(run(&mut shadow), &wire),
                    want,
                    "seed {seed} frame {i}"
                );
                match shadow.road {
                    Some(Channel::Bytes) => roads[0] += 1,
                    Some(Channel::Deadline) => roads[1] += 1,
                    None => {}
                }
            }
            assert!(fake.st().marks.is_empty(), "seed {seed}: no mark");
            let line = counts.take(None).unwrap();
            assert_eq!(line.disc_stale, 0, "seed {seed}: no drop");
            late += line.late;
        }
        assert!(
            roads[0] > 0 && roads[1] > 0 && late > 0,
            "{roads:?} {late}: shadow ran"
        );
    }

    /// FR-148 P4b-3 — mixed versions (§3.7): an older viewer opens no
    /// `video-deadline`, and an unframed session never uses one; under `on`
    /// on a TCP carrier the session gets today's writes, `video-bytes` and
    /// the next number every frame, a referenced one late or not, with one
    /// line that says so. FR-148 P4b-6 — its discardable frames on time ride
    /// `video-bytes` too, the unframed session's though its viewer declared,
    /// and one line says that road.
    #[test]
    fn an_older_viewer_gets_today_s_writes_under_on() {
        for (what, framed, deadline) in [
            ("no video-deadline", true, None),
            ("an unframed session", false, Some(DL)),
        ] {
            let mut rig = Rig::with(Mode::On, framed);
            rig.fake.st().deadline = deadline;
            rig.declare(!framed);
            rig.class(C::TurnTcp);
            let (wrote, out) = logged(|| {
                (0..200_u64)
                    .map(|i| match (i % 30, i % 5) {
                        (0, _) => rig.frame(true, (i % 7) * 100),
                        (_, 2) => rig.disc(0),
                        _ => rig.frame(false, (i % 7) * 100),
                    })
                    .collect::<Vec<_>>()
            });
            let today: Vec<_> = (1..=200).map(|n| Some((BYTES, n))).collect();
            assert_eq!(wrote, today, "{what}");
            assert_eq!(
                out.matches("video channel: none -> video-bytes").count(),
                1,
                "{what}: {out}"
            );
            assert_eq!(
                out.matches("discardable frames none -> video-bytes")
                    .count(),
                1,
                "{what}: {out}"
            );
            assert_eq!(out.matches("video channel").count(), 2, "{what}: {out}");
            assert!(rig.fake.st().marks.is_empty(), "{what}");
        }
    }

    /// FR-148 P4b-3 — the session's gate, which the viewer's `rc:keyframe`
    /// asks through (the send tasks too, until P4b-6): one ask passes per
    /// [`MIN_KF_GAP`], it sets the flag the pumps poll, and every ask is
    /// counted, with those the gap dropped (FR-135 R0, N12).
    #[test]
    fn the_gate_passes_one_ask_per_gap() {
        let flag = Arc::new(AtomicBool::new(false));
        let gate = KeyframeGate::new(Arc::clone(&flag));
        let (id, t0) = (ObjectId::new(), Instant::now());
        assert!(gate.ask_at(id, t0));
        assert!(flag.swap(false, Relaxed));
        assert!(!gate.ask_at(id, t0 + Duration::from_millis(499)));
        assert!(!flag.load(Relaxed));
        assert!(gate.ask_at(id, t0 + MIN_KF_GAP));
        assert!(flag.load(Relaxed));
        assert_eq!(
            crate::session_telemetry::counters(id).keyframe_asks(),
            (3, 1)
        );
        let session = Session::register(id, Arc::clone(&flag));
        assert!(Arc::ptr_eq(
            &Session::of(id).unwrap().gate(),
            &session.gate()
        ));
        drop(session);
        assert!(Session::of(id).is_none(), "found while its peer holds it");
    }

    /// FR-148 P4b-4 (D55) — the rule's gap is `max(MIN_KF_GAP, 8 × kf_bytes /
    /// (KF_SHARE × rate))`, bytes and bit/s: 80 KB at 2 Mbit/s, 1.28 s; 20 KB
    /// at 16 Mbit/s, 40 ms, so the 500 ms floor; no rate, or no key frame yet,
    /// 500 ms. At the gate, under `on` with the lane's discardable frames on
    /// `video-deadline`, it runs from the last key frame written: an ask a
    /// millisecond before it opens is refused, one as it opens passes.
    #[test]
    fn the_rule_s_gap_is_the_last_key_frame_at_a_quarter_of_the_rate() {
        assert_eq!(KF_SHARE, 0.25);
        let table = [
            (Some(80_000), Some(2_000_000), 1_280),
            (Some(20_000), Some(16_000_000), 500),
            (Some(250_000), Some(1_000_000), 8_000),
            (Some(80_000), None, 500),
            (Some(80_000), Some(0), 500),
            (None, Some(2_000_000), 500),
            (None, None, 500),
        ];
        for (bytes, rate, gap_ms) in table {
            let gap = Duration::from_millis(gap_ms);
            assert_eq!(kf_gap(bytes, rate), gap, "{bytes:?} {rate:?}");
            let (gate, flag, id) = gate_at(rate);
            let t0 = Instant::now();
            gate.on_frame(id, t0, RULE, None);
            assert!(gate.ask_at(id, t0), "the session's first ask");
            assert!(flag.swap(false, Relaxed));
            if let Some(bytes) = bytes {
                gate.on_frame(id, t0, RULE, Some(bytes));
            }
            let early = t0 + gap - Duration::from_millis(1);
            assert!(!gate.ask_at(id, early), "{bytes:?} {rate:?}");
            assert!(!flag.load(Relaxed), "{bytes:?} {rate:?}");
            assert!(gate.ask_at(id, t0 + gap), "{bytes:?} {rate:?}");
            assert!(flag.load(Relaxed), "{bytes:?} {rate:?}");
        }
        assert_eq!(
            kf_gap(Some(u64::MAX), Some(1)),
            Duration::MAX,
            "no overflow"
        );
    }

    /// FR-148 P4b-4 (D59) — the rule's rate: the in-flight budget's, when
    /// this association's figures gave it, wins; the encoder's target stands
    /// in when the budget has none; with neither, the 500 ms floor. The
    /// pump's read reaches its session's gate from the pump's start under
    /// `shadow` and `on`, and never under `off`; the line's `kf_gap_ms` is the
    /// gap at that rate.
    #[tokio::test]
    async fn the_rule_s_rate_is_the_measured_budget_s_else_the_encoder_s_target() {
        assert_eq!(kf_rate(Some(3_200_000), Some(1_600_000)), Some(3_200_000));
        assert_eq!(kf_rate(None, Some(1_600_000)), Some(1_600_000));
        assert_eq!(kf_rate(Some(0), Some(1_600_000)), Some(1_600_000));
        assert_eq!(kf_rate(None, Some(0)), None);
        assert_eq!(kf_rate(None, None), None);
        // #4500 — a peer on loopback only.
        let pc = crate::test_net::api()
            .new_peer_connection(Default::default())
            .await
            .expect("a peer connection");
        // 80 KB: 0.8 s at a measured 3.2 Mbit/s, 1.6 s at a 1.6 Mbit/s
        // target, the floor with neither.
        for (measured, target, gap_ms) in [
            (Some(3_200_000), Some(1_600_000), 800),
            (None, Some(1_600_000), 1_600),
            (None, None, 500),
        ] {
            for mode in [Mode::Off, Mode::Shadow, Mode::On] {
                let id = ObjectId::new();
                let session = Session::register(id, Arc::new(AtomicBool::new(false)));
                let counters = Arc::new(Counters::new(mode));
                let _pump = Pump::start(id, &pc, &counters).await;
                counters.note_rate(measured, target);
                let gate = session.gate();
                let want = match mode {
                    Mode::Off => None,
                    Mode::Shadow | Mode::On => kf_rate(measured, target),
                };
                assert_eq!(gate.rate(), want, "{mode:?} {measured:?} {target:?}");
                let t0 = Instant::now();
                let scope = Scope {
                    mode,
                    deadline: true,
                };
                gate.on_frame(id, t0, scope, Some(80_000));
                // The line's gap is the rule's at that rate; `off` has no line.
                let line = counters.take(None).map(|l| l.kf_gap_ms);
                let want_line = (mode != Mode::Off).then_some(Some(gap_ms));
                assert_eq!(line, want_line, "{mode:?} {measured:?} {target:?}");
                if mode == Mode::On {
                    let gap = Duration::from_millis(gap_ms);
                    assert!(!gate.ask_at(id, t0 + gap - Duration::from_millis(1)));
                    assert!(gate.ask_at(id, t0 + gap), "{measured:?} {target:?}");
                }
            }
        }
        pc.close().await.expect("closed");
    }

    /// FR-148 P4b-4 (D55, R5) — under `on`, the lane's discardable frames on
    /// `video-deadline`: an ask the rule refuses is owed, never forgotten,
    /// and the lane's first frame after the gap opens grants it, with no
    /// further ask; another refused ask meanwhile coalesces into it. P4b-3
    /// forgot it. FR-148 P4b-6 — both asks are the viewer's: the key frame
    /// rides `video-bytes`, and the lane asks for nothing.
    #[test]
    fn a_refused_ask_is_granted_at_the_first_frame_after_the_gap_opens() {
        let ms = Duration::from_millis;
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        let (gate, flag, id) = rig.gated(Some(2_000_000));
        // 80 KB at 2 Mbit/s: 1.28 s.
        assert_eq!(rig.sized(true, 0, 80_000), Some((BYTES, 1)));
        let t0 = rig.t;
        assert_eq!(rig.disc(0), Some((DL, 2)), "the rule's scope");
        assert!(
            !gate.ask_at(id, rig.t),
            "the viewer's, 10 ms after the key frame: the gap's"
        );
        rig.deltas_until(t0 + ms(600));
        assert!(
            !gate.ask_at(id, rig.t),
            "the viewer's, past 500 ms: the rule's"
        );
        let mut frames = 0;
        while !flag.load(Relaxed) {
            assert!(rig.delta().is_some());
            frames += 1;
            assert!(frames < 1_000, "never granted");
        }
        assert_eq!(rig.t - t0, ms(1_280), "the first frame after the gap opens");
        let s = split(id);
        assert_eq!(s.viewer, 2);
        assert_eq!((s.refused_gap, s.refused_rule, s.owed_granted), (1, 1, 1));
        flag.store(false, Relaxed);
        for _ in 0..200 {
            assert!(rig.delta().is_some());
        }
        assert!(!flag.load(Relaxed), "one grant for the two asks");
    }

    /// FR-148 P4b-4 (D59, R4) — a key frame written restarts the rule's clock
    /// and answers the owed ask, whatever asked for it: the encoder's own,
    /// unasked; one a grant forced. The gap is the last key frame's own size
    /// at the rate. FR-148 P4b-6 — each is written on `video-bytes`, as every
    /// key frame is, while the lane's discardable frames ride
    /// `video-deadline`.
    #[test]
    fn a_key_frame_written_restarts_the_clock_and_clears_an_owed_ask() {
        let ms = Duration::from_millis;
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        let (gate, flag, id) = rig.gated(Some(2_000_000));
        assert_eq!(rig.sized(true, 0, 80_000), Some((BYTES, 1)));
        let t0 = rig.t;
        assert_eq!(rig.disc(0), Some((DL, 2)), "the rule's scope");
        assert!(!gate.ask_at(id, rig.t), "the gap: owed");
        // The encoder's own key frame, 1 s on, before the gap opens: written,
        // it answers the owed ask, and the gap runs from it.
        rig.deltas_until(t0 + ms(1_000));
        assert!(rig.sized(true, 0, 80_000).is_some());
        assert_eq!(rig.t, t0 + ms(1_000));
        rig.deltas_until(t0 + ms(1_600));
        assert!(
            !flag.load(Relaxed),
            "nothing owed once the first gap opened"
        );
        // 1.59 s after the first key frame, 590 ms after the second: refused.
        assert!(!gate.ask_at(id, rig.t), "the rule's, from the second");
        while !flag.load(Relaxed) {
            assert!(rig.delta().is_some());
        }
        assert_eq!(rig.t, t0 + ms(2_280), "1.28 s after the second");
        // The key frame the grant forced, 20 KB: the floor, from it.
        flag.store(false, Relaxed);
        assert_eq!(rig.sized(true, 0, 20_000).map(|(dc, _)| dc), Some(BYTES));
        let t2 = rig.t;
        rig.deltas_until(t2 + ms(500));
        assert_eq!(rig.t, t2 + ms(490));
        assert!(!gate.ask_at(id, rig.t), "490 ms on: the gap's");
        assert!(!flag.load(Relaxed));
        assert!(rig.delta().is_some());
        assert!(flag.load(Relaxed), "500 ms on: 20 KB at 2 Mbit/s is 320 ms");
        assert_eq!(rig.t, t2 + ms(500));
        let s = split(id);
        assert_eq!(s.viewer, 3);
        assert_eq!((s.refused_gap, s.refused_rule, s.owed_granted), (2, 1, 2));
        assert_eq!(rig.lane.scope(), RULE, "the discardable frames' road");
    }

    /// FR-148 P4b-4 (D55, AC24) — a viewer that asks at every frame while D
    /// drops: 60 s at 30 frames a second, each framed as the send task frames
    /// it (`frame_video_bytes`), a key frame whenever the gate set the flag
    /// and a discardable frame otherwise (FR-148 P4b-6: bit 1), every one
    /// late after the session's first key frame. The key frames are written,
    /// late as they are, since a referenced frame is never dropped for its
    /// age; D drops every discardable frame, and asks for nothing. The grants
    /// never come closer than the rule's gap from the last key frame written,
    /// and each comes within one frame interval after the gap opens,
    /// answering an owed ask. P4b-3 granted one every 500 ms.
    #[test]
    fn under_steady_d_drops_the_grants_keep_the_rule_s_gap() {
        let interval = Duration::from_nanos(1_000_000_000 / 30);
        for (rate, first) in [
            (2_000_000_u64, 80_000_usize),
            (600_000, 40_000),
            (16_000_000, 20_000),
        ] {
            let mut rig = Rig::new(Mode::On);
            rig.class(C::TurnTcp);
            rig.declare(true);
            let (gate, flag, id) = rig.gated(Some(rate));
            let t0 = rig.t;
            let mut gap = Duration::ZERO;
            let mut since = t0;
            let (mut grants, mut keys) = (0_u32, 0_u32);
            for i in 0..=1_800_u32 {
                let now = t0 + interval * i;
                let key = i == 0 || flag.swap(false, Relaxed);
                let size = if key { first } else { 2_000 };
                let payload: Vec<u8> = (0..size).map(|b| (b ^ i as usize) as u8).collect();
                let mut wire = crate::peer::frame_video_bytes(&payload, key, u64::from(i));
                if !key {
                    wire[4] |= 0x02;
                }
                let age = Duration::from_millis(if i == 0 { 0 } else { 400 });
                let kind = FrameKind::of(&wire);
                let routed = rig.lane.route_at(kind, wire.len(), now - age, now);
                let out = futures::executor::block_on(routed).map(|r| r.dc);
                if key {
                    assert_eq!(out, Some(BYTES), "frame {i}: a key frame, late or not");
                    gap = kf_gap(Some(wire.len() as u64), Some(rate));
                    since = now;
                    keys += 1;
                    continue;
                }
                assert_eq!(out, None, "frame {i}: late");
                if flag.load(Relaxed) {
                    let waited = now - since;
                    assert!(waited >= gap, "{rate}: frame {i}, {waited:?} < {gap:?}");
                    assert!(waited < gap + interval, "{rate}: frame {i}, {waited:?}");
                    grants += 1;
                }
                // The viewer's ask, at every frame D dropped.
                assert!(!gate.ask_at(id, now), "{rate}: frame {i}, owed");
            }
            assert!(grants >= 20, "{rate}: {grants} grants");
            let dropped = 1_801 - keys;
            let s = split(id);
            assert_eq!(s.viewer, dropped, "{rate}");
            assert_eq!(s.owed_granted, grants, "{rate}: each answered an owed ask");
            assert_eq!(s.refused_gap + s.refused_rule, dropped, "{rate}");
            let line = rig.counters.take(None).unwrap();
            let dropped = u64::from(dropped);
            assert_eq!((line.late, line.disc_stale), (dropped, dropped), "{rate}");
        }
    }

    /// FR-148 P4b-4 (R1) — outside the rule's scope the gate is P4b-3's,
    /// grant for grant: under `off`, under `shadow` (its lane's discardable
    /// frames on `video-deadline` or not), and under `on` with them on
    /// `video-bytes`. Over five seeds of random asks, some right after a
    /// frame, with frames and key frames between them on a thin path, every
    /// answer, every flag and N12's counts equal P4b-3's gate's.
    #[test]
    fn outside_the_rule_s_scope_the_gate_grants_what_p4b_3_granted() {
        /// P4b-3's gate: one ask passes per 500 ms, and every other is
        /// forgotten.
        #[derive(Default)]
        struct Today(Option<Instant>);
        impl Today {
            fn ask(&mut self, now: Instant) -> bool {
                let allow = self.0.is_none_or(|t| now.duration_since(t) >= MIN_KF_GAP);
                if allow {
                    self.0 = Some(now);
                }
                allow
            }
        }
        let t0 = Instant::now();
        for seed in [1_u64, 2, 3, 0x0d55, 0x5eed_f00d] {
            for mode in [Mode::Off, Mode::Shadow, Mode::On] {
                let mut next = draws(seed);
                let (gate, flag, id) = gate_at(Some(300_000));
                let mut today = Today::default();
                let (mut t, mut asks, mut gapped) = (t0, 0_u32, 0_u32);
                for i in 0..3_000 {
                    let r = next();
                    t += Duration::from_millis(r % 300);
                    let scope = Scope {
                        mode,
                        deadline: mode == Mode::Shadow && (r >> 40).is_multiple_of(2),
                    };
                    let asked = match (r >> 16) % 5 {
                        0 => Some(gate.ask_at(id, t)),
                        1 | 2 => {
                            gate.on_frame(id, t, scope, None);
                            Some(gate.ask_at(id, t))
                        }
                        3 => {
                            gate.on_frame(id, t, scope, Some(20_000 + (r >> 24) % 200_000));
                            None
                        }
                        _ => {
                            gate.on_frame(id, t, scope, None);
                            None
                        }
                    };
                    let want = asked.map(|_| today.ask(t));
                    assert_eq!(asked, want, "seed {seed} {mode:?} event {i}");
                    let granted = want == Some(true);
                    assert_eq!(
                        flag.swap(false, Relaxed),
                        granted,
                        "seed {seed} {mode:?} {i}"
                    );
                    asks += u32::from(want.is_some());
                    gapped += u32::from(want == Some(false));
                }
                let n12 = crate::session_telemetry::counters(id);
                assert_eq!(n12.keyframe_asks(), (asks, gapped), "seed {seed} {mode:?}");
                assert!(gapped > 0 && asks > gapped, "seed {seed}: {asks} {gapped}");
            }
        }
    }

    /// FR-148 P4b-4 (R1) — `shadow` counts without acting: on one sequence of
    /// asks, some right after a frame, and frames, the lane's discardable
    /// frames on `video-deadline`, its counts of asks refused, by the gap and
    /// by the rule, and of owed asks granted equal what `on` does, and its
    /// grants equal `off`'s.
    #[test]
    fn shadow_counts_what_on_would_refuse_and_grants_what_off_grants() {
        let t0 = Instant::now();
        for seed in [7_u64, 11, 0xd59, 0xfeed, 0x5eed_f00d] {
            let run = |mode| {
                let mut next = draws(seed);
                let (gate, flag, id) = gate_at(Some(1_000_000));
                let scope = Scope {
                    mode,
                    deadline: true,
                };
                let mut t = t0;
                let mut grants = Vec::new();
                for _ in 0..3_000 {
                    let r = next();
                    t += Duration::from_millis(r % 100 + 1);
                    match (r >> 16) % 8 {
                        0 => {
                            gate.ask_at(id, t);
                        }
                        1 | 2 => {
                            gate.on_frame(id, t, scope, None);
                            gate.ask_at(id, t);
                        }
                        3 => gate.on_frame(id, t, scope, Some(20_000 + (r >> 24) % 150_000)),
                        _ => gate.on_frame(id, t, scope, None),
                    }
                    grants.push(flag.swap(false, Relaxed));
                }
                (grants, split(id))
            };
            let (off, _) = run(Mode::Off);
            let (shadow, counted) = run(Mode::Shadow);
            let (on, done) = run(Mode::On);
            assert_eq!(shadow, off, "seed {seed}: shadow grants what off grants");
            assert_eq!(counted, done, "seed {seed}: and counts what on does");
            assert_ne!(on, off, "seed {seed}: the rule acted under on");
            assert!(done.refused_rule > 0 && done.owed_granted > 0, "{done:?}");
        }
    }

    /// FR-148 P4b-4 (R6) — N12's split: the viewer's asks are counted, every
    /// ask is still counted as before, and refusals by the 500 ms gap and by
    /// the rule apart; an owed ask granted is counted once, at the frame that
    /// grants it or at the ask that passes. An ask owed while the lane's
    /// discardable frames ride `video-deadline` stays owed after they have
    /// left it, and rc.130's gap then grants it. FR-148 P4b-6 — the lane asks
    /// for nothing, so the split counts no asker but the viewer.
    #[test]
    fn n12_counts_the_viewer_s_asks_and_refusals_by_gap_and_by_rule() {
        let (gate, flag, id) = gate_at(Some(2_000_000));
        let t0 = Instant::now();
        let at = |ms| t0 + Duration::from_millis(ms);
        // The clock: 80 KB at 2 Mbit/s, 1.28 s.
        gate.on_frame(id, t0, RULE, Some(80_000));
        assert!(!gate.ask_at(id, at(100)), "the gap, owed");
        assert!(!gate.ask_at(id, at(200)), "the gap, coalesced");
        assert!(!gate.ask_at(id, at(700)), "the rule");
        assert!(!gate.ask_at(id, at(900)), "the rule");
        gate.on_frame(id, at(1_279), RULE, None);
        assert!(!flag.load(Relaxed));
        gate.on_frame(id, at(1_280), RULE, None);
        assert!(flag.swap(false, Relaxed), "the owed ask, granted");
        assert!(!gate.ask_at(id, at(1_300)), "the gap, owed");
        let bytes = Scope {
            mode: Mode::On,
            deadline: false,
        };
        gate.on_frame(id, at(1_500), bytes, None);
        assert!(
            !gate.ask_at(id, at(1_500)),
            "off video-deadline: rc.130's gap"
        );
        assert!(!flag.load(Relaxed));
        assert!(gate.ask_at(id, at(1_780)), "500 ms after the grant");
        assert!(flag.swap(false, Relaxed));
        assert_eq!(
            split(id),
            KeyframeSplit {
                viewer: 7,
                refused_gap: 4,
                refused_rule: 2,
                owed_granted: 2,
            }
        );
        let n12 = crate::session_telemetry::counters(id);
        assert_eq!(n12.keyframe_asks(), (7, 6), "every ask, as before");
        // The line takes the split over its span, and the rule's gap at it:
        // 80 KB at 2 Mbit/s.
        let counters = Counters::new(Mode::On);
        counters.follow(Arc::new(gate), Arc::clone(&n12), Arc::default());
        let line = counters.take(None).unwrap();
        assert_eq!(line.asks, KeyframeSplit::default());
        assert_eq!(line.kf_gap_ms, Some(1_280));
        n12.note_keyframe_split(Some(KeyframeRefusal::Rule));
        let line = counters.take(None).unwrap();
        assert_eq!((line.asks.viewer, line.asks.refused_rule), (1, 1));
        assert_eq!(counters.take(None).unwrap().asks, KeyframeSplit::default());
    }

    /// FR-148 P4b-4 (D59) — both pumps hand their encoder to the budget's
    /// step, which reads the rule's rate from it at every frame past the
    /// gate: the one call each pump had, edited in place.
    #[test]
    fn both_pumps_feed_the_rule_s_rate_at_each_frame() {
        let src = peer_rs();
        let call = "delivery.on_frame(&pc, &mut governor, encoder.as_ref()); // FR-148 D46, P4b-4";
        for name in [
            "async fn media_pump_vp9_444_dc(",
            "async fn media_pump_ffmpeg_dc(",
        ] {
            let body = body_of(&src, name);
            assert_eq!(body.matches(call).count(), 1, "{name}");
            assert_eq!(body.matches("delivery.on_frame(").count(), 1, "{name}");
        }
    }

    /// FR-148 P4b-3 — in a live session the lane holds `video-bytes`' stash
    /// through the frame's send, as the send task's `if let` did (FR-65's
    /// `dc_lock`: the pump's own take of the stash waits out a frame's send),
    /// under every value; and a send task can own it.
    #[tokio::test]
    async fn the_lane_holds_video_bytes_stash_through_the_send() {
        // #4500 — a peer on loopback only.
        let pc = Arc::new(
            crate::test_net::api()
                .new_peer_connection(Default::default())
                .await
                .expect("a peer connection"),
        );
        let dc = pc
            .create_data_channel(BYTES_LABEL, None)
            .await
            .expect("a data channel");
        let video_bytes_dc = Arc::new(tokio::sync::Mutex::new(Some(dc)));
        let wire = bytes::Bytes::from(crate::peer::frame_video_bytes(b"frame", true, 1));
        for mode in [Mode::Off, Mode::Shadow, Mode::On] {
            let lanes = Pump::start(sid(), &pc, &Arc::new(Counters::new(mode))).await;
            let mut lane = lanes.lane(&video_bytes_dc, &pc, true);
            let out = lane.route(&wire, Instant::now()).await.expect("written");
            assert_eq!(out.frame_seq, 1, "{mode:?}");
            assert_eq!(out.dc.label(), BYTES_LABEL);
            assert!(video_bytes_dc.try_lock().is_err(), "{mode:?}: held");
            drop(out);
            assert!(video_bytes_dc.try_lock().is_ok(), "{mode:?}: let go");
            let wire = wire.clone();
            let task = tokio::spawn(async move {
                lane.route(&wire, Instant::now()).await.map(|o| o.frame_seq)
            });
            assert_eq!(task.await.unwrap(), Some(2), "{mode:?}");
        }
        pc.close().await.expect("closed");
    }

    /// FR-148 P4b-5a — under `on`, a key frame whose every chunk went counts
    /// on the channel it went on: `kf_written.0` on `video-bytes`, `.1` on
    /// `video-deadline`. A delta counts on neither. The counts run from the
    /// pump's start: a line's take leaves them, unlike the per-line counts
    /// beside them. FR-148 P4b-6 — every key frame rides `video-bytes`, so
    /// `.1` stays 0 by construction while the session's discardable frames
    /// ride `video-deadline`; a discardable frame written whole counts in
    /// `disc_written` the same way, and one D dropped counts in `disc_stale`
    /// and never as written.
    #[test]
    fn a_key_frame_written_whole_counts_on_the_channel_it_went_on() {
        let disc = FrameKind::Discardable;
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        assert_eq!(rig.sent(true, 0, true), Some((BYTES, 1)));
        assert_eq!(rig.sent(false, 0, true), Some((BYTES, 2)));
        assert_eq!(rig.sent(disc, 0, true), Some((DL, 3)));
        assert_eq!(rig.sent(true, 0, true), Some((BYTES, 4)), "a key frame");
        assert_eq!(rig.sent(false, 0, true), Some((BYTES, 5)));
        assert_eq!(rig.sent(disc, 0, true), Some((DL, 6)));
        assert_eq!(rig.sent(true, 0, true), Some((BYTES, 7)));
        rig.fake.st().deadline = None;
        assert_eq!(rig.sent(disc, 0, true), Some((BYTES, 8)));
        assert_eq!(rig.sent(disc, 301, true), None, "D's");
        let line = rig.counters.take(None).unwrap();
        assert_eq!(line.kf_written, (3, 0));
        assert_eq!(line.disc_written, (1, 2));
        assert_eq!((line.late, line.disc_stale), (1, 1));
        let again = rig.counters.take(None).unwrap();
        let ledger = (again.kf_written, again.disc_written, again.disc_stale);
        assert_eq!((ledger, again.late), (((3, 0), (1, 2), 1), 0), "not taken");
        assert_eq!(rig.sent(true, 0, true), Some((BYTES, 10)));
        assert_eq!(rig.counters.take(None).unwrap().kf_written, (4, 0));
    }

    /// FR-148 P4b-5a — under `shadow` every frame goes on `video-bytes`, so
    /// its key frames count on `kf_written.0` alone; the lane drops nothing,
    /// while `late` counts what D would drop. FR-148 P4b-6 — its discardable
    /// frames count on `disc_written.0` alone, a late one too, and
    /// `disc_stale` stays 0, though `on` would put them on `video-deadline`;
    /// and D would drop only the late discardable frame.
    #[test]
    fn shadow_counts_key_frames_on_video_bytes_and_drops_none() {
        let disc = FrameKind::Discardable;
        let mut rig = Rig::new(Mode::Shadow);
        rig.class(C::TurnTcp);
        rig.declare(true);
        assert_eq!(rig.sent(true, 0, true), Some((BYTES, 1)));
        assert_eq!(rig.sent(true, 400, true), Some((BYTES, 2)));
        assert_eq!(rig.sent(false, 400, true), Some((BYTES, 3)));
        assert_eq!(rig.sent(disc, 400, true), Some((BYTES, 4)));
        assert_eq!(rig.sent(disc, 0, true), Some((BYTES, 5)));
        rig.class(C::Direct);
        assert_eq!(rig.sent(true, 0, true), Some((BYTES, 6)));
        let line = rig.counters.take(None).unwrap();
        assert_eq!(line.late, 1, "what on would drop");
        assert_eq!(line.kf_written, (3, 0));
        assert_eq!((line.disc_written, line.disc_stale), ((2, 0), 0));
        assert_eq!(rig.lane.road, Some(Channel::Deadline), "on's road");
    }

    /// FR-148 P4b-5a — a send that failed counts on neither side, and is no
    /// drop: the lane routed it. The lane's stand-in cannot fail a send (the
    /// sends are the send task's, on `out.dc`), so the send task's count is
    /// held here through `written`'s `ok`, and in `peer.rs` by
    /// [`both_send_tasks_take_every_frame_s_road_from_their_lane`]: the one
    /// call is the condition of the arm after the chunk loop. FR-148 P4b-6 —
    /// a key frame's on `video-bytes` under both values, a discardable
    /// frame's on the channel it went on.
    #[test]
    fn a_failed_send_counts_on_neither_side() {
        let disc = FrameKind::Discardable;
        for (mode, want) in [(Mode::Shadow, (1, 0)), (Mode::On, (0, 1))] {
            let mut rig = Rig::new(mode);
            rig.class(C::TurnTcp);
            rig.declare(true);
            assert!(rig.sent(true, 0, false).is_some(), "{mode:?}: routed");
            assert!(rig.sent(true, 0, true).is_some(), "{mode:?}");
            assert!(rig.sent(disc, 0, false).is_some(), "{mode:?}: routed");
            assert!(rig.sent(disc, 0, true).is_some(), "{mode:?}");
            let line = rig.counters.take(None).unwrap();
            assert_eq!(line.kf_written, (1, 0), "{mode:?}");
            assert_eq!(line.disc_written, want, "{mode:?}");
            assert_eq!(line.disc_stale, 0, "{mode:?}");
        }
    }

    /// FR-148 P4b-5a — under `off` nothing is counted, the gauges are never
    /// read, no wake line is written, and every frame goes as before.
    #[test]
    fn off_counts_nothing_and_writes_no_wake_line() {
        let mut rig = Rig::new(Mode::Off);
        rig.class(C::TurnTcp);
        rig.fake.st().gauges = Some(gauges(1, 1));
        let t0 = rig.t;
        let (wrote, out) = logged(|| {
            vec![
                rig.sent(true, 0, true),
                rig.sent(true, 400, false),
                rig.wrote_at(t0 + Duration::from_secs(5), false, 900),
                rig.wrote_at(t0 + Duration::from_millis(5_300), true, 40_000),
                rig.sent(true, 0, true),
            ]
        });
        let today: Vec<_> = (1..=5).map(|n| Some((BYTES, n))).collect();
        assert_eq!(wrote, today);
        assert_eq!(out, "", "no line under off");
        assert_eq!(rig.counters.take(None), None);
        assert_eq!(rig.counters.kf_written.read(), (0, 0));
        assert_eq!(rig.counters.disc_written.read(), (0, 0));
        assert_eq!(rig.fake.st().gauge_reads, 0, "no gauges read");
    }

    /// FR-148 P4b-5a — `rc:decodestat`'s `kf`, the viewer's key frames
    /// completed whole on `video-bytes` and on `video-deadline`: under
    /// `shadow` and `on` the session keeps the newest, the line carries it,
    /// and a report without the key, or with one that is not two counts,
    /// leaves the last. Under `off` nothing is kept.
    #[test]
    fn the_viewer_s_key_frame_counts_ride_the_line_under_shadow_and_on() {
        use serde_json::json;
        let kf = |v: serde_json::Value| {
            let mut val = decodestat(None);
            val["kf"] = v;
            val
        };
        for mode in [Mode::Shadow, Mode::On] {
            let (session, _pump, rig) = ends(mode);
            let viewer = || rig.counters.take(None).unwrap().viewer_kf;
            assert_eq!(viewer(), None, "{mode:?}: before a report");
            session.viewer_relay().note(&decodestat(None));
            assert_eq!(viewer(), None, "{mode:?}: a report without the key");
            session.viewer_relay().note(&kf(json!([3, 5])));
            assert_eq!(viewer(), Some((3, 5)), "{mode:?}");
            session.viewer_relay().note(&decodestat(Some(json!("tls"))));
            assert_eq!(viewer(), Some((3, 5)), "{mode:?}: no key, the last");
            assert!(session.viewer_relay().newest().is_some(), "the relay's");
            for bad in [
                json!([3]),
                json!([3, 5, 7]),
                json!([-1, 5]),
                json!([3.5, 5]),
                json!([3, null]),
                json!(["3", "5"]),
                json!("3,5"),
                json!({ "bytes": 3, "deadline": 5 }),
                json!(null),
            ] {
                session.viewer_relay().note(&kf(bad.clone()));
                assert_eq!(viewer(), Some((3, 5)), "{mode:?}: {bad}");
            }
            session.viewer_relay().note(&kf(json!([4, 9])));
            assert_eq!(viewer(), Some((4, 9)), "{mode:?}");
            assert_eq!(session.viewer_relay().kf(), Some((4, 9)));
        }
        let (session, pump, rig) = ends(Mode::Off);
        assert!(pump.session.is_none());
        session.viewer_relay().note(&kf(json!([3, 5])));
        assert_eq!(session.viewer_relay().kf(), None, "nothing kept under off");
        assert_eq!(rig.counters.take(None), None);
    }

    /// FR-148 P4b-5a (D60) — a gauge reading, made up: the window one MTU, as
    /// a T3 leaves it, after `t3` T3-rtx expiries and `fast` fast
    /// retransmissions since the association began.
    fn gauges(t3: u64, fast: u64) -> Gauges {
        Gauges {
            max_payload: 1_200,
            cwnd: 1_228,
            ssthresh: 4_912,
            rwnd: 1_048_576,
            inflight_bytes: 2_400,
            pending_bytes: 0,
            fast_retransmits: fast,
            t3_expiries: t3,
            forward_tsns: 0,
            ack_delay: Some(Duration::from_millis(37)),
            ack_delay_min: None,
        }
    }

    /// The wake line, as a field read greps for it, with gauges.
    fn wake_line(
        still: u64,
        in_stretch: (&str, &str),
        frame: (&str, u64, &str),
        skipped: u64,
    ) -> String {
        format!(
            "path wake (FR-148 P4b-5a, D60) session={} still_ms={still} cwnd=1228 ssthresh=4912 \
             inflight_bytes=2400 pending_bytes=0 ack_delay_ms=37 max_payload=1200 \
             t3_in_stretch={} fast_in_stretch={} frame={} bytes={} channel={} skipped={skipped}\n",
            sid(),
            in_stretch.0,
            in_stretch.1,
            frame.0,
            frame.1,
            frame.2,
        )
    }

    /// FR-148 P4b-5a (D60) — a second or more with no write is a still
    /// stretch, and its first write says so in one `path wake` line: how
    /// long, the gauges as a look reads them then, the T3-rtx expiries and
    /// fast retransmissions from the last write before it to this one, and
    /// the frame. When that frame is a delta, the first key frame written
    /// within 10 s says so in a second line: its delay from the wake, its
    /// size and channel, the gauges at its write, and the T3s since the wake.
    /// A stretch under a second writes nothing. FR-148 P4b-6 — here the
    /// deltas are discardable, on `video-deadline` under `on`, and the key
    /// frames ride `video-bytes` under both values.
    #[test]
    fn a_still_stretch_says_so_at_its_first_write_and_at_its_key_frame() {
        let disc = FrameKind::Discardable;
        for (mode, channel) in [(Mode::Shadow, "video-bytes"), (Mode::On, "video-deadline")] {
            let mut rig = Rig::new(mode);
            rig.class(C::TurnTcp);
            rig.declare(true);
            let t0 = rig.t;
            let at = |ms: u64| t0 + Duration::from_millis(ms);
            let (wrote, out) = logged(|| {
                rig.fake.st().gauges = Some(gauges(2, 5));
                let mut wrote = vec![rig.wrote_at(at(0), true, 40_000)];
                // A T3 before the stretch: not its.
                rig.fake.st().gauges = Some(gauges(3, 5));
                wrote.push(rig.wrote_at(at(10), disc, 800));
                rig.fake.st().gauges = Some(gauges(4, 7));
                wrote.push(rig.wrote_at(at(1_210), disc, 900));
                rig.fake.st().gauges = Some(Gauges {
                    cwnd: 2_456,
                    ..gauges(5, 7)
                });
                wrote.push(rig.wrote_at(at(1_510), true, 40_000));
                wrote.push(rig.wrote_at(at(1_520), true, 40_000));
                wrote
            });
            let stream = if mode == Mode::On { DL } else { BYTES };
            let channels = [BYTES, stream, stream, BYTES, BYTES];
            let today: Vec<_> = channels.into_iter().zip(1..).map(Some).collect();
            assert_eq!(wrote, today, "{mode:?}: the writes as before");
            assert_eq!(out.matches("path wake").count(), 2, "{mode:?}: {out}");
            let wake = wake_line(1_200, ("1", "2"), ("delta", 900, channel), 0);
            assert_eq!(out.matches(&wake).count(), 1, "{wake}{out}");
            let key = format!(
                "path wake key (FR-148 P4b-5a, D60) session={} delay_ms=300 bytes=40000 \
                 channel=video-bytes cwnd=2456 ssthresh=4912 inflight_bytes=2400 pending_bytes=0 \
                 ack_delay_ms=37 max_payload=1200 t3_since_wake=1\n",
                sid()
            );
            assert_eq!(out.matches(&key).count(), 1, "{key}{out}");
        }

        // 900 ms, and 999 ms: no stretch; 1,000 ms is one.
        let mut rig = Rig::new(Mode::On);
        let t0 = rig.t;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ((), out) = logged(|| {
            rig.wrote_at(at(0), true, 1_000);
            rig.wrote_at(at(900), false, 1_000);
            rig.wrote_at(at(1_899), false, 1_000);
        });
        assert!(!out.contains("path wake"), "{out}");
        let ((), out) = logged(|| {
            rig.wrote_at(at(2_899), true, 1_000);
        });
        assert_eq!(out.matches("path wake").count(), 1, "{out}");
        assert!(
            out.contains("still_ms=1000 frame=key bytes=1000 channel=video-bytes skipped=0"),
            "{out}"
        );
    }

    /// FR-148 P4b-5a (D60) — at most one wake line a pump in any 10 s: a
    /// stretch inside 10 s of the last line writes nothing, and the next line
    /// counts it. A wake on a key frame writes one line, and a wake on a delta
    /// whose key frame comes 10 s or more later writes no second line.
    #[test]
    fn a_stretch_inside_ten_seconds_of_a_wake_is_counted_at_the_next() {
        let mut rig = Rig::new(Mode::On);
        rig.fake.st().gauges = Some(gauges(0, 0));
        let t0 = rig.t;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ((), out) = logged(|| {
            rig.wrote_at(at(0), true, 40_000);
            rig.wrote_at(at(1_200), false, 900);
            rig.wrote_at(at(1_210), false, 900);
            rig.wrote_at(at(2_500), false, 900);
            rig.wrote_at(at(2_510), false, 900);
            rig.wrote_at(at(4_000), false, 900);
            rig.wrote_at(at(12_000), true, 40_000);
            rig.wrote_at(at(12_010), true, 40_000);
        });
        assert_eq!(out.matches("path wake").count(), 2, "{out}");
        assert_eq!(out.matches("path wake key").count(), 0, "{out}");
        let first = wake_line(1_200, ("0", "0"), ("delta", 900, "video-bytes"), 0);
        let second = wake_line(8_000, ("0", "0"), ("key", 40_000, "video-bytes"), 2);
        assert_eq!(out.matches(&first).count(), 1, "{first}{out}");
        assert_eq!(out.matches(&second).count(), 1, "{second}{out}");
        assert!(out.find(&first) < out.find(&second));
    }

    /// FR-148 P4b-5a (D60) — without gauges (no association yet, or its
    /// slot held) the lines carry the rest; with no gauges at the stretch's
    /// last write, its counts over the stretch read `None`.
    #[test]
    fn a_wake_without_gauges_carries_the_rest() {
        let mut rig = Rig::new(Mode::Shadow);
        let t0 = rig.t;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ((), out) = logged(|| {
            rig.wrote_at(at(0), true, 40_000);
            rig.wrote_at(at(1_200), false, 900);
            rig.wrote_at(at(1_500), true, 40_000);
        });
        let wake = format!(
            "path wake (FR-148 P4b-5a, D60) session={} still_ms=1200 frame=delta bytes=900 \
             channel=video-bytes skipped=0\n",
            sid()
        );
        let key = format!(
            "path wake key (FR-148 P4b-5a, D60) session={} delay_ms=300 bytes=40000 \
             channel=video-bytes\n",
            sid()
        );
        assert_eq!(out.matches(&wake).count(), 1, "{wake}{out}");
        assert_eq!(out.matches(&key).count(), 1, "{key}{out}");

        let mut rig = Rig::new(Mode::Shadow);
        let t0 = rig.t;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let ((), out) = logged(|| {
            rig.wrote_at(at(0), true, 40_000);
            rig.fake.st().gauges = Some(gauges(1, 1));
            rig.wrote_at(at(1_200), false, 900);
        });
        let wake = wake_line(1_200, ("None", "None"), ("delta", 900, "video-bytes"), 0);
        assert_eq!(out.matches(&wake).count(), 1, "{wake}{out}");
    }

    /// FR-148 P4b-5a (D60) — a still stretch runs from the end of the last
    /// frame's sends, the send task's word on it (`written`), not from its
    /// road: a frame whose chunks take a second or more to hand over (the
    /// stack's queue full on a slow path) leaves no stretch behind it, and the
    /// T3-rtx expiries and fast retransmissions over a stretch are counted
    /// from that end, not from the road. FR-148 P4b-6 — the key frame on
    /// `video-bytes`, the discardable deltas after it on `video-deadline`.
    #[test]
    fn a_frame_s_own_sends_are_no_still_stretch() {
        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        rig.declare(true);
        let t0 = rig.t;
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let route = |rig: &mut Rig, ms: u64, kind: FrameKind, len: usize| {
            futures::executor::block_on(rig.lane.route_at(kind, len, at(ms), at(ms)))
                .expect("written")
        };
        let ((), out) = logged(|| {
            rig.fake.st().gauges = Some(gauges(1, 1));
            // A key frame of 300 KB whose sends take 1.5 s, a T3 and two
            // fast retransmissions among them; the next frame at once.
            let key = route(&mut rig, 0, FrameKind::Key, 300_000);
            rig.fake.st().gauges = Some(gauges(2, 3));
            assert!(rig.lane.written_at(&key, true, at(1_500)));
            let delta = route(&mut rig, 1_510, FrameKind::Discardable, 900);
            // A T3 among the delta's own sends: before the stretch.
            rig.fake.st().gauges = Some(gauges(3, 3));
            assert!(rig.lane.written_at(&delta, true, at(1_520)));
            // Then 1.2 s with nothing, and a T3 in it.
            rig.fake.st().gauges = Some(gauges(4, 3));
            let next = route(&mut rig, 2_720, FrameKind::Discardable, 900);
            assert!(rig.lane.written_at(&next, true, at(2_730)));
        });
        assert_eq!(out.matches("path wake").count(), 1, "{out}");
        let wake = wake_line(1_200, ("1", "0"), ("delta", 900, "video-deadline"), 0);
        assert_eq!(out.matches(&wake).count(), 1, "{wake}{out}");
    }

    /// `peer.rs` as compiled, with `\n` line ends.
    fn peer_rs() -> String {
        include_str!("peer.rs").replace("\r\n", "\n")
    }

    /// The fn that starts with `head` in `src`, to its closing brace at
    /// column 0.
    fn body_of(src: &str, head: &str) -> String {
        assert_eq!(src.matches(head).count(), 1, "one {head:?} in peer.rs");
        let rest = &src[src.find(head).unwrap()..];
        rest[..rest.find("\n}\n").expect("the fn's end")].to_owned()
    }

    /// FR-148 P4b-3 — `video-deadline` has an arm of its own in the data
    /// channel match, by equality, after `video-bytes`' and before the
    /// catch-all, which stashes it for the send tasks and logs its negotiated
    /// shape and its stream.
    #[test]
    fn the_video_deadline_channel_has_an_arm_of_its_own() {
        let src = peer_rs();
        assert_eq!(
            (BYTES_LABEL, DEADLINE_LABEL),
            ("video-bytes", "video-deadline")
        );
        let arm = "\"video-deadline\" => {";
        assert_eq!(src.matches(arm).count(), 1);
        let at = src.find(arm).unwrap();
        assert!(src.find("\"video-bytes\" => {").unwrap() < at);
        let rest = &src[at..];
        let body = &rest[..rest
            .find("_ => attach_log_only(dc, session_id),")
            .expect("the catch-all after it")];
        for want in [
            "ordered = dc.ordered(),",
            "max_retransmits = ?dc.max_retransmits(),",
            "stream_id = dc.id(),",
            "deadline_stash.stash(dc.clone()).await;",
            "attach_log_only(dc, session_id);",
        ] {
            assert!(body.contains(want), "{want}");
        }
        assert!(!src.contains("starts_with(\"video-"), "never by prefix");
    }

    /// FR-148 P4b-3 — both send tasks take every frame's road from their lane,
    /// once, before its first write: the chunk loop writes on the lane's
    /// channel under the lane's number, and no send task keeps a number of its
    /// own. Each pump starts the lane's class after
    /// `detect_constrained_transport` and reads it again at each re-check,
    /// ahead of the env override's arm, so it is read under every override.
    /// FR-148 P4b-5a — and tells the lane how the frame's send went, once,
    /// as the condition of the arm of a frame whose every chunk went: after
    /// the chunk loop, whose failed send set `ok` false and left it.
    #[test]
    fn both_send_tasks_take_every_frame_s_road_from_their_lane() {
        let src = peer_rs();
        for (name, frame) in [
            (
                "async fn media_pump_vp9_444_dc(",
                "while let Some((enqueued_at, wire)) = next.take() {",
            ),
            (
                "async fn media_pump_ffmpeg_dc(",
                "while let Some((epoch, enqueued_at, wire)) = next.take() {",
            ),
        ] {
            let body = body_of(&src, name);
            for (call, n) in [
                (
                    "crate::media_deadline::Pump::start(session_id, &pc, delivery.deadline()).await",
                    1,
                ),
                ("lanes.lane(&video_bytes_dc, &pc, chunk_framing)", 1),
                ("lane.route(&wire, enqueued_at).await", 1),
                ("lanes.read(&pc).await", 1),
                ("frame_seq.wrapping_add(", 0),
                ("let mut frame_seq", 0),
            ] {
                assert_eq!(body.matches(call).count(), n, "{name} {call}");
            }
            let detect = body.find("detect_constrained_transport(&pc, session_id).await");
            let start = body.find("Pump::start(").unwrap();
            assert!(detect.unwrap() < start && start < body.find("lanes.lane(").unwrap());
            let task = &body[body.find(frame).unwrap()..];
            let chunks = task.find("while off < total {").unwrap();
            assert!(task.find("lane.route(").unwrap() < chunks, "{name}");
            let arm = task.find("if lane.written(&out, ok) {").expect(name);
            let sends = &task[chunks..arm];
            assert_eq!(sends.matches("out.dc.send(").count(), 2, "{name}");
            assert_eq!(sends.matches("out.frame_seq,").count(), 1, "{name}");
            assert!(!sends.contains("video_bytes_dc"), "{name}");
            assert_eq!(sends.matches("ok = false;\n").count(), 1, "{name}");
            assert_eq!(body.matches("lane.written(").count(), 1, "{name}");
            assert_eq!(body.matches("if ok {").count(), 0, "{name}");
            let recheck = "if last_transport_check.elapsed() >= TRANSPORT_RECHECK_INTERVAL {";
            let recheck = &body[body.find(recheck).unwrap()..];
            let read = recheck.find("lanes.read(&pc).await").unwrap();
            let arm = recheck.find("if !crate::encode::transport_is_constrained() {");
            assert!(read < arm.unwrap(), "{name}: read under every override");
        }
    }

    /// FR-148 P4b-3 — the viewer's `rc:keyframe` asks through the session's
    /// gate, which `AgentPeer::new` registers over the flag the pumps poll and
    /// hands the control channel's handler (FR-148 P4b-6: its only asker).
    #[test]
    fn the_control_channel_asks_through_the_session_s_gate() {
        let src = peer_rs();
        let handler = body_of(&src, "fn attach_control_handler(");
        let arm = &handler[handler.find("\"rc:keyframe\" => {").unwrap()..];
        let arm = &arm[..arm.find("\"rc:decode-error\" => {").unwrap()];
        assert!(arm.contains("if keyframe_gate.ask(session_id) {"), "{arm}");
        for gone in [
            "MIN_KF_GAP: Duration",
            "last_kf_request",
            "keyframe_requested",
        ] {
            assert!(!handler.contains(gone), "{gone}");
        }
        for (wiring, n) in [
            (
                "crate::media_deadline::Session::register(session_id, keyframe_requested.clone())",
                1,
            ),
            ("let keyframe_for_dc = deadline_session.gate();", 1),
            ("_deadline_session: deadline_session,", 1),
        ] {
            assert_eq!(src.matches(wiring).count(), n, "{wiring}");
        }
    }

    // FR-148 P4b-6 step 6c (D76) — the lane rule: a frame rides
    // `video-deadline` only if no frame predicts from it.

    /// FR-148 P4b-6 (R-2, R-4) — every referenced frame rides `video-bytes`,
    /// whatever carries either end. Under `on`, with the viewer's relay over
    /// TLS or TCP (`tcp_end=viewer`), the agent's own over TCP, both, or a
    /// relayed mesh path, and `video-deadline` open, a key frame and the
    /// deltas after it go on `video-bytes` under the next numbers, nothing is
    /// marked, and the key frames count on `video-bytes`. `carrier` and
    /// `tcp_end` stay on the first line as facts, and no line names another
    /// road. On P4b-3 the session's first frame went on `video-deadline`
    /// wherever a TCP leg was, and a report mid-session switched it there at a
    /// key frame.
    #[test]
    fn under_on_with_tcp_end_viewer_and_video_deadline_open_a_key_frame_and_the_deltas_after_it_ride_video_bytes()
     {
        for (class, relay, off_mesh, end) in [
            (C::Unknown, Some("tls"), true, "viewer"),
            (C::Unknown, Some("tcp"), true, "viewer"),
            (C::TurnUdp, Some("tls"), true, "viewer"),
            (C::TurnTls, Some("tcp"), true, "both"),
            (C::TurnTcp, None, true, "agent"),
            (C::MeshRelay, Some("tls"), false, "agent"),
            (C::Direct, Some("udp"), true, "none"),
        ] {
            let (session, pump, mut rig) = ends(Mode::On);
            let (wrote, out) = logged(|| {
                report_and_read(&session, &pump, relay, class, off_mesh);
                let mut wrote = vec![rig.sent(true, 0, true)];
                wrote.extend((0..5).map(|_| rig.sent(false, 0, true)));
                wrote.push(rig.sent(true, 0, true));
                wrote
            });
            let today: Vec<_> = (1..=7).map(|n| Some((BYTES, n))).collect();
            assert_eq!(wrote, today, "{class:?} {relay:?}: {out}");
            let first = format!(
                "video channel: none -> video-bytes (carrier={}, frame_seq=1, held_ms=0, \
                 dropped=0, tcp_end={end})",
                class.word()
            );
            assert_eq!(out.matches(&first).count(), 1, "{class:?} {relay:?}: {out}");
            assert_eq!(out.matches(" -> ").count(), 1, "no other road: {out}");
            assert!(rig.fake.st().marks.is_empty(), "{class:?} {relay:?}");
            let line = rig.counters.take(None).unwrap();
            assert_eq!(line.kf_written, (2, 0), "{class:?} {relay:?}");
        }
    }

    /// FR-148 P4b-6 — a referenced frame is never dropped for its age, and
    /// asks for nothing. Under `on`, the carrier TCP and the viewer declared,
    /// deltas 301 ms, 400 ms and 30 s old and a key frame 5 s old each go on
    /// `video-bytes` under the next number; no ask reaches the session's
    /// gate, and the line counts no drop. On P4b-3 a frame on
    /// `video-deadline` older than D was dropped, and a key frame asked.
    #[test]
    fn a_referenced_frame_older_than_d_is_written_and_asks_nothing() {
        let mut rig = Rig::new(Mode::On);
        rig.class(C::TurnTcp);
        rig.declare(true);
        let (_gate, flag, id) = rig.gated(Some(2_000_000));
        assert_eq!(rig.key(), Some((BYTES, 1)));
        for (n, age) in [(2, 301), (3, 400), (4, 30_000)] {
            assert_eq!(
                rig.frame(false, age),
                Some((BYTES, n)),
                "a delta {age} ms old"
            );
        }
        assert_eq!(
            rig.frame(true, 5_000),
            Some((BYTES, 5)),
            "a key frame 5 s old"
        );
        assert_eq!(rig.lane.frame_seq, 5);
        assert!(!flag.load(Relaxed), "no key frame asked");
        let n12 = crate::session_telemetry::counters(id);
        assert_eq!(n12.keyframe_asks(), (0, 0), "no ask reached the gate");
        assert_eq!(split(id), KeyframeSplit::default());
        let line = rig.counters.take(None).unwrap();
        assert_eq!((line.late, line.disc_stale), (0, 0), "nothing dropped");
    }

    /// FR-148 P4b-6 (R-9) — the declaration. `lanes` is read from every
    /// `rc:decodestat`, and the newest wins: a number of 2 or more declares,
    /// and a smaller one, a value that is not a number, or no key at all does
    /// not. Nothing is kept until a pump under `shadow` or `on` serves the
    /// session. Through the session's slot, under `on`: a discardable frame
    /// rides `video-bytes` before any decodestat and after `lanes: 1`,
    /// `video-deadline` after `lanes: 2`, while the referenced deltas beside
    /// it stay on `video-bytes`, and `video-bytes` again after a later
    /// decodestat with no `lanes`. A line says each road the discardable
    /// frames take, and the line counts each one written whole by its
    /// channel, from the pump's start.
    #[test]
    fn a_discardable_frame_rides_video_deadline_only_after_a_decodestat_with_lanes_2() {
        use serde_json::json;
        let slot = ViewerRelayReport::default();
        slot.note(&lanes(Some(json!(2))));
        assert!(!slot.declared(), "nothing kept before a pump serves it");
        slot.keep();
        assert!(!slot.declared(), "before the first report kept");
        for (value, want) in [
            (Some(json!(2)), true),
            (Some(json!(3)), true),
            (Some(json!(2.0)), true),
            (Some(json!(1)), false),
            (Some(json!(1.5)), false),
            (Some(json!(0)), false),
            (Some(json!(-2)), false),
            (Some(json!("2")), false),
            (Some(json!(true)), false),
            (Some(json!(null)), false),
            (Some(json!([2])), false),
            (Some(json!({ "lanes": 2 })), false),
            (None, false),
        ] {
            slot.note(&lanes(Some(json!(2))));
            slot.note(&lanes(value.clone()));
            assert_eq!(slot.declared(), want, "{value:?}: the newest wins");
        }

        let (session, pump, mut rig) = ends(Mode::On);
        pump.note(C::Unknown, true);
        let report = |value| session.viewer_relay().note(&lanes(value));
        let disc = FrameKind::Discardable;
        let (wrote, out) = logged(|| {
            let mut wrote = vec![rig.sent(true, 0, true), rig.sent(disc, 0, true)];
            report(Some(json!(1)));
            wrote.extend([rig.sent(disc, 0, true), rig.sent(false, 0, true)]);
            report(Some(json!(2)));
            wrote.extend([
                rig.sent(disc, 0, true),
                rig.sent(false, 0, true),
                rig.sent(disc, 0, true),
            ]);
            report(None);
            wrote.push(rig.sent(disc, 0, true));
            wrote
        });
        assert_eq!(
            wrote,
            [
                Some((BYTES, 1)),
                Some((BYTES, 2)),
                Some((BYTES, 3)),
                Some((BYTES, 4)),
                Some((DL, 5)),
                Some((BYTES, 6)),
                Some((DL, 7)),
                Some((BYTES, 8)),
            ],
            "{out}"
        );
        for (from, to, seq, declared) in [
            ("none", "video-bytes", 2, false),
            ("video-bytes", "video-deadline", 5, true),
            ("video-deadline", "video-bytes", 8, false),
        ] {
            let road = format!(
                "video channel: discardable frames {from} -> {to} (carrier=unknown, \
                 frame_seq={seq}, tcp_end=none) session={} declared={declared} open=true",
                sid()
            );
            assert_eq!(out.matches(&road).count(), 1, "{road}\n{out}");
        }
        assert_eq!(out.matches("discardable frames").count(), 3, "{out}");
        let line = rig.counters.take(None).unwrap();
        assert_eq!(line.disc_written, (3, 2), "by channel");
        assert_eq!(line.kf_written, (1, 0));
    }

    /// FR-148 P4b-6 with D69 — a declared viewer's discardable frame rides
    /// `video-bytes` while `video-deadline`'s stream is unmarked. The mark is
    /// tried at each discardable frame that wants the channel, and never at a
    /// referenced one; its refusal is said once. Once a mark is accepted, the
    /// next discardable frame rides `video-deadline`, with no key frame asked
    /// or waited for, and the stream is never marked again.
    #[test]
    fn a_discardable_frame_rides_video_bytes_while_video_deadline_is_unmarked() {
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        rig.fake.st().mark_ok = false;
        let (wrote, out) = logged(|| {
            let mut wrote = vec![rig.key()];
            wrote.extend((0..4).map(|_| rig.disc(0)));
            wrote.push(rig.delta());
            wrote
        });
        let refused: Vec<_> = (1..=6).map(|n| Some((BYTES, n))).collect();
        assert_eq!(wrote, refused, "{out}");
        assert_eq!(rig.fake.st().marks, [DL; 4], "each discardable frame");
        assert_eq!(out.matches("was not marked").count(), 1, "{out}");
        rig.fake.st().mark_ok = true;
        let (wrote, out) = logged(|| vec![rig.disc(0), rig.delta(), rig.disc(0)]);
        assert_eq!(wrote, [Some((DL, 7)), Some((BYTES, 8)), Some((DL, 9))]);
        assert_eq!(rig.fake.st().marks, [DL; 5], "accepted once, then never");
        let late = out.matches("was marked after it was refused").count();
        assert_eq!(late, 1, "{out}");
        let road = "discardable frames video-bytes -> video-deadline (carrier=unknown, \
                    frame_seq=7, tcp_end=none)";
        assert_eq!(out.matches(road).count(), 1, "{out}");
    }

    /// FR-148 P4b-6 — D, on a discardable frame alone, on either road: older
    /// than 300 ms at its road, from its hand-off, it is dropped whole and its
    /// number consumed. Nothing is asked, because no frame predicts from it,
    /// and the line counts it in `late_dropped` and, from the pump's start, in
    /// `disc_stale`. One `frame_seq` space holds across both roads and every
    /// drop: over seeds of random frames and ages, a declaration, a
    /// `video-deadline` and a mark that come and go, every frame takes one
    /// number, the numbers written rise, every gap is a discardable frame
    /// older than D, and a referenced frame rides `video-bytes` alone.
    #[test]
    fn a_stale_discardable_frame_is_dropped_with_no_ask_its_number_consumed() {
        for (road, declared) in [(BYTES, false), (DL, true)] {
            let mut rig = Rig::new(Mode::On);
            rig.declare(declared);
            let (_gate, flag, id) = rig.gated(Some(2_000_000));
            assert_eq!(rig.key(), Some((BYTES, 1)));
            assert_eq!(rig.disc(300), Some((road, 2)), "{road}: D old is not older");
            assert_eq!(rig.disc(301), None, "{road}: older than D");
            assert_eq!(rig.lane.frame_seq, 3, "{road}: its number consumed");
            assert_eq!(rig.disc(5_000), None, "{road}");
            assert_eq!(rig.frame(false, 5_000), Some((BYTES, 5)), "{road}");
            assert_eq!(rig.disc(0), Some((road, 6)), "{road}");
            assert!(!flag.load(Relaxed), "{road}: nothing asked");
            let n12 = crate::session_telemetry::counters(id);
            assert_eq!(
                n12.keyframe_asks(),
                (0, 0),
                "{road}: no ask reached the gate"
            );
            let line = rig.counters.take(None).unwrap();
            assert_eq!((line.late, line.disc_stale), (2, 2), "{road}");
            let next = rig.counters.take(None).unwrap();
            assert_eq!(
                (next.late, next.disc_stale),
                (0, 2),
                "{road}: disc_stale runs on"
            );
        }

        for seed in [1_u64, 2, 3, 0x0d76, 0x5eed_f00d] {
            let mut next = draws(seed);
            let mut rig = Rig::new(Mode::On);
            let (mut frames, mut written, mut dropped) = (0_u32, Vec::new(), Vec::new());
            for _ in 0..2_000 {
                let r = next();
                {
                    let mut s = rig.fake.st();
                    if r.is_multiple_of(50) {
                        s.declared = !s.declared;
                    }
                    if (r >> 8).is_multiple_of(70) {
                        s.deadline = s.deadline.xor(Some(DL));
                    }
                    if (r >> 16).is_multiple_of(90) {
                        s.mark_ok = !s.mark_ok;
                    }
                }
                let kind = match (r >> 24) % 10 {
                    0 => FrameKind::Key,
                    1..=4 => FrameKind::Delta,
                    _ => FrameKind::Discardable,
                };
                let age = (r >> 32) % 600;
                frames += 1;
                match rig.frame(kind, age) {
                    Some(w) => {
                        let stale = kind == FrameKind::Discardable && age > 300;
                        assert!(!stale, "seed {seed} frame {frames}: written stale");
                        assert!(w.0 == BYTES || kind == FrameKind::Discardable, "{seed}");
                        written.push(w);
                    }
                    None => {
                        assert_eq!(kind, FrameKind::Discardable, "seed {seed} frame {frames}");
                        assert!(age > 300, "seed {seed} frame {frames}: {age} ms");
                        dropped.push(frames);
                    }
                }
                assert_eq!(
                    rig.lane.frame_seq, frames,
                    "seed {seed}: one number a frame"
                );
            }
            let numbers: Vec<u32> = written.iter().map(|w| w.1).collect();
            let mut all: Vec<u32> = numbers.iter().chain(&dropped).copied().collect();
            all.sort_unstable();
            assert_eq!(all, (1..=frames).collect::<Vec<_>>(), "seed {seed}");
            assert!(numbers.windows(2).all(|w| w[0] < w[1]), "seed {seed}");
            assert!(written.iter().any(|w| w.0 == DL), "seed {seed}: both roads");
            let line = rig.counters.take(None).unwrap();
            assert_eq!(
                line.late,
                dropped.len() as u64,
                "seed {seed}: each drop counted"
            );
            assert_eq!(line.disc_stale, dropped.len() as u64, "seed {seed}");
        }
    }

    /// FR-148 P4b-6 (R-4) — the whole-stream switch is retired, so no frame
    /// is dropped as switching. Under `on`, while the viewer's report and the
    /// agent's own class move the TCP leg from neither end to the viewer's,
    /// to both and back, and while the declaration comes and goes and moves
    /// the discardable frames between the channels, every frame is written
    /// under the next number, the referenced ones on `video-bytes`; no key
    /// frame is waited for, the stream is marked once, and no line names a
    /// switch. On P4b-3 the first frame after the report was dropped while
    /// the session switched, and every frame after it until a key frame.
    #[test]
    fn no_frame_is_dropped_as_switching() {
        use serde_json::json;
        let (session, pump, mut rig) = ends(Mode::On);
        let (wrote, out) = logged(|| {
            pump.note(C::Direct, true);
            let mut wrote = vec![rig.key(), rig.delta(), rig.delta()];
            report_and_read(&session, &pump, Some("tls"), C::Direct, true);
            wrote.extend([rig.delta(), rig.delta(), rig.disc(0)]);
            pump.note(C::TurnTcp, true);
            wrote.extend([rig.delta(), rig.key(), rig.delta()]);
            session.viewer_relay().note(&lanes(Some(json!(2))));
            wrote.extend([rig.delta(), rig.disc(0), rig.delta(), rig.disc(0)]);
            report_and_read(&session, &pump, None, C::Direct, true);
            wrote.extend([rig.disc(0), rig.delta(), rig.key()]);
            wrote
        });
        let on_deadline = [11, 13];
        let want: Vec<_> = (1..=16)
            .map(|n| match on_deadline.contains(&n) {
                true => Some((DL, n)),
                false => Some((BYTES, n)),
            })
            .collect();
        assert_eq!(wrote, want, "{out}");
        assert_eq!(rig.lane.frame_seq, 16);
        let line = rig.counters.take(None).unwrap();
        assert_eq!((line.late, line.disc_stale), (0, 0), "nothing dropped");
        assert_eq!(rig.fake.st().marks, [DL], "marked once");
        assert!(!out.contains("drained_ms"), "{out}");
        for gone in [
            "video channel: video-bytes -> video-deadline",
            "video channel: video-deadline -> video-bytes",
        ] {
            assert!(!out.contains(gone), "{gone}: {out}");
        }
    }

    /// FR-148 P4b-6 — a key frame is never discardable, and never rides
    /// `video-deadline`, under any value of the switch. A record whose flags
    /// byte has bit 0 is a key frame to the lane, bit 1 or not; bit 1 alone is
    /// a discardable frame, and neither bit a referenced delta. With the
    /// carrier TCP at both ends, `video-deadline` open and markable and the
    /// viewer declared, where a discardable frame rides `video-deadline`
    /// under `on`, every key frame, older than D or not, goes on
    /// `video-bytes`, and the ledger's key frames on `video-deadline` stay 0
    /// (D67's `kf_written.1`, O20's count): 0 by construction.
    #[test]
    fn a_key_frame_never_rides_video_deadline_in_any_mode_bit_1_or_not() {
        use serde_json::json;
        let kind = |flags: u8| {
            let mut wire = crate::peer::frame_video_bytes(b"frame", false, 1);
            wire[4] = flags;
            FrameKind::of(&wire)
        };
        assert_eq!(
            [0x00, 0x01, 0x02, 0x03].map(kind),
            [
                FrameKind::Delta,
                FrameKind::Key,
                FrameKind::Discardable,
                FrameKind::Key
            ]
        );
        for mode in [Mode::Off, Mode::Shadow, Mode::On] {
            let (session, pump, mut rig) = ends(mode);
            report_and_read(&session, &pump, Some("tls"), C::TurnTls, true);
            session.viewer_relay().note(&lanes(Some(json!(2))));
            let mut wrote = Vec::new();
            for _ in 0..10 {
                wrote.push(rig.sent(kind(0x01), 0, true));
                wrote.push(rig.sent(kind(0x03), 0, true));
                wrote.push(rig.sent(kind(0x03), 400, true));
            }
            let today: Vec<_> = (1..=30).map(|n| Some((BYTES, n))).collect();
            assert_eq!(wrote, today, "{mode:?}");
            let disc = match mode {
                Mode::On => DL,
                Mode::Off | Mode::Shadow => BYTES,
            };
            assert_eq!(rig.sent(kind(0x02), 0, true), Some((disc, 31)), "{mode:?}");
            match rig.counters.take(None) {
                None => assert_eq!(mode, Mode::Off),
                Some(line) => {
                    assert_eq!(line.kf_written, (30, 0), "{mode:?}");
                    let one = match mode {
                        Mode::On => (0, 1),
                        Mode::Off | Mode::Shadow => (1, 0),
                    };
                    assert_eq!(line.disc_written, one, "{mode:?}");
                    assert_eq!((line.late, line.disc_stale), (0, 0), "{mode:?}");
                }
            }
        }
    }

    /// FR-148 P4b-6 — `shadow` writes what `off` writes, and logs the roads
    /// `on` would take. Over one script of key frames, referenced deltas and
    /// discardable frames, some older than D, a declaration that comes and a
    /// `video-deadline` that closes, `shadow` and `off` write every frame on
    /// `video-bytes` under the next number, and neither marks. `shadow`'s
    /// lines say each road its discardable frames would take under `on`, at
    /// the first and at each change, as `on`'s own lines say them at the same
    /// numbers; its `late_dropped` counts the stale drops `on` would make,
    /// and makes, and its `disc_stale` stays 0: it drops nothing.
    #[test]
    fn shadow_writes_what_off_writes_and_logs_the_roads_on_would_take() {
        use serde_json::json;
        let run = |mode: Mode| {
            let (session, pump, mut rig) = ends(mode);
            pump.note(C::TurnUdp, true);
            let ((wrote, line), out) = logged(|| {
                let mut wrote = vec![rig.key(), rig.disc(0), rig.disc(400), rig.delta()];
                session.viewer_relay().note(&lanes(Some(json!(2))));
                wrote.extend([rig.disc(0), rig.disc(400), rig.delta(), rig.disc(0)]);
                rig.fake.st().deadline = None;
                wrote.extend([rig.disc(0), rig.key()]);
                (wrote, rig.counters.take(None))
            });
            let marks = rig.fake.st().marks.clone();
            (wrote, line, out, marks)
        };
        let today: Vec<_> = (1..=10).map(|n| Some((BYTES, n))).collect();
        let (off, off_line, off_out, off_marks) = run(Mode::Off);
        assert_eq!(off, today, "off");
        assert_eq!(off_line, None, "off: no line");
        assert_eq!(off_out, "", "off: nothing said");
        assert!(off_marks.is_empty(), "off: no mark");
        let (shadow, line, out, marks) = run(Mode::Shadow);
        assert_eq!(shadow, today, "shadow writes what off writes");
        assert!(marks.is_empty(), "shadow marks nothing");
        let roads = [
            ("none", "video-bytes", 2),
            ("video-bytes", "video-deadline", 5),
            ("video-deadline", "video-bytes", 9),
        ];
        let road = |tag: &str, (from, to, seq): (&str, &str, u32)| {
            format!(
                "video channel{tag}: discardable frames {from} -> {to} (carrier=turn_udp, \
                 frame_seq={seq}, tcp_end=none)"
            )
        };
        for each in roads {
            let said = road(" (shadow)", each);
            assert_eq!(out.matches(&said).count(), 1, "{said}\n{out}");
        }
        assert_eq!(out.matches("discardable frames").count(), 3, "{out}");
        let line = line.expect("a line under shadow");
        assert_eq!(line.late, 2, "the stale drops on would make");
        assert_eq!(line.disc_stale, 0, "and none made");
        assert_eq!(line.disc_written, (0, 0), "no send task told of a write");

        let (on, line, out, marks) = run(Mode::On);
        assert_eq!(
            on,
            [
                Some((BYTES, 1)),
                Some((BYTES, 2)),
                None,
                Some((BYTES, 4)),
                Some((DL, 5)),
                None,
                Some((BYTES, 7)),
                Some((DL, 8)),
                Some((BYTES, 9)),
                Some((BYTES, 10)),
            ],
            "{out}"
        );
        assert_eq!(marks, [DL]);
        for each in roads {
            let said = road("", each);
            assert_eq!(out.matches(&said).count(), 1, "{said}\n{out}");
        }
        let line = line.expect("a line under on");
        assert_eq!((line.late, line.disc_stale), (2, 2));
    }

    /// FR-148 P4b-6 with P4b-4 (D59) — the key frame rule acts only while
    /// the lane's discardable frames ride `video-deadline`. Under `on` at
    /// 2 Mbit/s, with the viewer's relay over TLS (`tcp_end=viewer`) and no
    /// discardable frame, the gate is rc.130's: the viewer's ask 590 ms after
    /// an 80 KB key frame passes the 500 ms gap, and the key frame it forces
    /// goes on `video-bytes`. Once a declared viewer's discardable frame rides
    /// `video-deadline`, the rule acts: the viewer's ask 590 ms after that key
    /// frame, inside the rule's 1.28 s, is owed, and the first frame after the
    /// rule's gap opens grants it. On P4b-3 the report alone moved the stream
    /// and put the gate in the rule's scope.
    #[test]
    fn the_key_frame_rule_acts_only_while_discardable_frames_ride_video_deadline() {
        use serde_json::json;
        let ms = Duration::from_millis;
        let (session, pump, mut rig) = ends(Mode::On);
        let (id, gate) = (pump.session_id, session.gate());
        rig.fake.st().gate = Some((Arc::clone(&gate), id));
        rig.counters.note_rate(Some(2_000_000), None);
        let flag = Arc::clone(&gate.requested);
        report_and_read(&session, &pump, Some("tls"), C::TurnUdp, true);
        assert_eq!(rig.sized(true, 0, 80_000), Some((BYTES, 1)));
        let t0 = rig.t;
        assert_eq!(gate.gap(), ms(1_280), "80 KB at 2 Mbit/s");
        rig.deltas_until(t0 + ms(600));
        assert!(gate.ask_at(id, rig.t), "nothing on video-deadline: 500 ms");
        assert!(flag.swap(false, Relaxed));
        assert_eq!(
            rig.sized(true, 0, 80_000),
            Some((BYTES, 61)),
            "the key frame"
        );
        let t1 = rig.t;
        session.viewer_relay().note(&lanes(Some(json!(2))));
        assert_eq!(rig.disc(0), Some((DL, 62)));
        rig.deltas_until(t1 + ms(600));
        assert!(!gate.ask_at(id, rig.t), "inside the rule's 1.28 s");
        assert!(gate.state.lock().unwrap().real.owed.is_some(), "owed");
        assert_eq!(split(id).refused_rule, 1);
        while !flag.load(Relaxed) {
            assert!(rig.delta().is_some());
            assert!(rig.t < t1 + ms(3_000), "never granted");
        }
        assert_eq!(rig.t - t1, ms(1_280), "granted once the rule's gap opens");
        assert_eq!(split(id).owed_granted, 1);
    }

    /// FR-148 P4b-6 step 6e — `can_layer` holding: `on`, a declared viewer, a
    /// libvpx encoder that took error resilience, no follower, CBR.
    fn can() -> LayerFacts {
        LayerFacts {
            mode: Mode::On,
            declared: true,
            cell: true,
            follower: false,
            cbr: true,
        }
    }

    /// A window that wrote 60 kB on `class` (its TCP leg, if any, at the
    /// agent's end), with `loss` and a 90th percentile age of `age_ms`.
    fn win(class: CarrierClass, loss: Option<f64>, age_ms: Option<u64>) -> LayerWindow {
        LayerWindow {
            written: 60_000,
            loss,
            age_p90: age_ms.map(Duration::from_millis),
            qp: Some(90),
            bpf: Some(1_200),
            carrier: class,
            tcp_end: match class.is_tcp() {
                true => TcpEnd::Agent,
                false => TcpEnd::None,
            },
        }
    }

    /// Whether the verdict is on after each of `windows`, read under `facts`.
    fn after(facts: LayerFacts, windows: &[LayerWindow]) -> Vec<bool> {
        let mut verdict = LayerVerdict::new();
        windows
            .iter()
            .map(|w| {
                verdict.read(facts, w);
                verdict.is_on()
            })
            .collect()
    }

    /// A verdict turned on by two windows of loss.
    fn turned_on() -> LayerVerdict {
        let lossy = win(C::Direct, Some(0.02), Some(10));
        let mut verdict = LayerVerdict::new();
        verdict.read(can(), &lossy);
        assert!(verdict.read(can(), &lossy) && verdict.is_on(), "on first");
        verdict
    }

    /// FR-148 P4b-6 step 6e, cell 1: two windows of loss at the bar turn
    /// layering on, the carrier all UDP (direct, the agent's TURN over UDP, or
    /// a direct mesh tier; no TCP leg at either end) and the age low; one does
    /// not. Its why is the loss. Under D55's pick the class decided, and UDP
    /// kept every frame on `video-bytes`.
    #[test]
    fn loss_on_an_all_udp_carrier_turns_layering_on() {
        for class in [C::Direct, C::TurnUdp, C::MeshDirect] {
            let lossy = win(class, Some(LAYER_ON_LOSS), Some(10));
            let mut verdict = LayerVerdict::new();
            assert!(!verdict.read(can(), &lossy), "{class:?}: one window");
            assert!(!verdict.is_on(), "{class:?}");
            assert!(verdict.read(can(), &lossy), "{class:?}: two in a row");
            assert!(verdict.is_on(), "{class:?}");
            assert_eq!(verdict.why(), LayerWhy::Loss, "{class:?}");
        }
    }

    /// Cell 2: a TCP leg, at the agent's end (its TURN over TCP or TLS, or a
    /// mesh tier that relays) or the viewer's, with no loss and low age, keeps
    /// layering off however long it runs. Under D55's pick a TCP leg put the
    /// chain on `video-deadline`.
    #[test]
    fn a_tcp_leg_with_no_loss_and_no_queueing_keeps_layering_off() {
        for (class, end) in [
            (C::TurnTcp, TcpEnd::Agent),
            (C::TurnTls, TcpEnd::Both),
            (C::MeshRelay, TcpEnd::Agent),
            (C::Direct, TcpEnd::Viewer),
        ] {
            let clean = LayerWindow {
                tcp_end: end,
                ..win(class, Some(0.0), Some(10))
            };
            let mut verdict = LayerVerdict::new();
            for k in 0..20 {
                assert!(!verdict.read(can(), &clean), "{class:?} {end:?} {k}");
                assert!(!verdict.is_on(), "{class:?} {end:?} {k}");
                assert_eq!(verdict.why(), LayerWhy::Quiet, "{class:?} {end:?}");
            }
        }
    }

    /// Cell 3: one window's burst turns nothing on. A window over a bar, then
    /// one between the bars (over the quiet bars, under the on bars) or a quiet
    /// one, starts the count again; two over a bar in a row turn layering on,
    /// the first by loss and the second by age as well.
    #[test]
    fn one_window_s_burst_turns_nothing_on_two_do() {
        let burst = win(C::Direct, Some(0.02), Some(10));
        let between = win(C::Direct, Some(0.003), Some(70));
        let quiet = win(C::Direct, Some(0.0), Some(10));
        let slow = win(C::Direct, Some(0.0), Some(150));
        let script = [burst, between, burst, quiet, burst, between];
        assert_eq!(after(can(), &script), [false; 6]);
        assert_eq!(
            after(can(), &[burst, quiet, burst, burst]),
            [false, false, false, true]
        );
        assert_eq!(after(can(), &[burst, slow]), [false, true]);
    }

    /// Cell 4: age alone over its bar turns layering on: no loss at all, the
    /// frames' 90th percentile at 100 ms twice, and its why is the age. Quiet
    /// windows turn it off after 30 s of them, not sooner: five keep it on and
    /// the sixth turns it off, why quiet. A window at 50 ms on the way is not
    /// quiet, and starts the 30 s again.
    #[test]
    fn age_alone_over_the_bar_turns_it_on_and_quiet_for_30_s_turns_it_off_not_sooner() {
        assert_eq!(LAYER_OFF_WINDOWS, 6, "30 s of 5 s windows");
        let slow = win(C::Direct, Some(0.0), Some(100));
        let quiet = win(C::Direct, Some(0.0), Some(49));
        let between = win(C::Direct, Some(0.0), Some(50));
        let mut verdict = LayerVerdict::new();
        assert!(!verdict.read(can(), &slow));
        assert!(verdict.read(can(), &slow) && verdict.is_on());
        assert_eq!(verdict.why(), LayerWhy::Age);
        for k in 1..LAYER_OFF_WINDOWS {
            assert!(!verdict.read(can(), &quiet), "quiet window {k}");
            assert!(verdict.is_on(), "on after {k} quiet windows");
            assert_eq!(verdict.read_out().toward_off, k);
        }
        assert!(!verdict.read(can(), &between) && verdict.is_on());
        assert_eq!(verdict.read_out().toward_off, 0, "50 ms starts it again");
        for k in 1..LAYER_OFF_WINDOWS {
            assert!(!verdict.read(can(), &quiet), "quiet window {k}, again");
        }
        assert!(verdict.is_on(), "five quiet windows: 25 s");
        assert!(verdict.read(can(), &quiet), "the sixth: 30 s");
        assert!(!verdict.is_on());
        assert_eq!(verdict.why(), LayerWhy::Quiet);
        assert_eq!(verdict.read_out().toward_off, 0);
    }

    /// Cell 5: an undeclared viewer, a follower, VBR, a cell that cannot layer,
    /// and `off`, each keep layering off however many windows are over both
    /// bars, and each turns it off at once, at the first window it fails, each
    /// naming its why. Both runs start again: with the fact holding again it
    /// takes two windows over a bar to turn it back on. `shadow` decides as
    /// `on` does.
    #[test]
    fn an_undeclared_viewer_a_follower_vbr_or_a_cell_that_cannot_layer_keeps_it_off_and_turns_it_off_at_once()
     {
        let lossy = win(C::TurnTcp, Some(0.02), Some(150));
        let unset = LayersRead {
            on: false,
            toward_on: 0,
            toward_off: 0,
        };
        for (facts, why) in [
            (
                LayerFacts {
                    declared: false,
                    ..can()
                },
                LayerWhy::Undeclared,
            ),
            (
                LayerFacts {
                    follower: true,
                    ..can()
                },
                LayerWhy::Follower,
            ),
            (
                LayerFacts {
                    cbr: false,
                    ..can()
                },
                LayerWhy::Vbr,
            ),
            (
                LayerFacts {
                    cell: false,
                    ..can()
                },
                LayerWhy::Cell,
            ),
            (
                LayerFacts {
                    mode: Mode::Off,
                    ..can()
                },
                LayerWhy::Mode,
            ),
        ] {
            let mut verdict = LayerVerdict::new();
            for k in 0..5 {
                assert!(!verdict.read(facts, &lossy), "{why:?}: window {k}");
                assert_eq!(verdict.read_out(), unset, "{why:?}: window {k}");
                assert_eq!(verdict.why(), why);
            }
            let mut verdict = turned_on();
            assert!(verdict.read(facts, &lossy), "{why:?}: off at once");
            assert_eq!(verdict.read_out(), unset, "{why:?}");
            assert_eq!(verdict.why(), why);
            assert!(!verdict.read(can(), &lossy) && !verdict.is_on(), "{why:?}");
            assert_eq!(
                verdict.why(),
                LayerWhy::Quiet,
                "{why:?}: nothing keeps it off"
            );
            assert!(verdict.read(can(), &lossy) && verdict.is_on(), "{why:?}");
        }
        let shadow = LayerFacts {
            mode: Mode::Shadow,
            ..can()
        };
        assert_eq!(after(shadow, &[lossy, lossy]), [false, true]);
    }

    /// Cell 6: a window with no frame written is no evidence either way,
    /// whatever its loss and age read: between two windows over a bar it does
    /// not break their run, and between quiet windows it neither counts toward
    /// the 30 s nor breaks it. A failing fact still turns layering off at it.
    /// A window with no gauges at one of its ends has its loss unread: its age
    /// alone counts when that decides (over the on bar while off, over the off
    /// bar while on), and otherwise it keeps the run where it was. At the
    /// lane, a frame whose send failed is not written, so a window of failed
    /// sends is no evidence either.
    #[test]
    fn a_window_with_no_frame_written_is_no_evidence() {
        let burst = win(C::Direct, Some(0.02), Some(150));
        let quiet = win(C::Direct, Some(0.0), Some(10));
        let blanks = [
            LayerWindow {
                written: 0,
                ..burst
            },
            LayerWindow {
                written: 0,
                ..quiet
            },
            LayerWindow {
                written: 0,
                loss: None,
                age_p90: None,
                ..quiet
            },
        ];
        for blank in blanks {
            let script = [burst, blank, blank, burst];
            assert_eq!(
                after(can(), &script),
                [false, false, false, true],
                "{blank:?}"
            );
            let mut verdict = turned_on();
            for _ in 1..LAYER_OFF_WINDOWS {
                assert!(!verdict.read(can(), &quiet) && !verdict.read(can(), &blank));
            }
            assert!(verdict.is_on(), "{blank:?}");
            assert_eq!(verdict.read_out().toward_off, LAYER_OFF_WINDOWS - 1);
            let follower = LayerFacts {
                follower: true,
                ..can()
            };
            let mut joined = verdict;
            assert!(
                joined.read(follower, &blank) && !joined.is_on(),
                "{blank:?}"
            );
            assert!(verdict.read(can(), &quiet) && !verdict.is_on(), "{blank:?}");
        }
        let unread = |age_ms| win(C::Direct, None, Some(age_ms));
        assert_eq!(after(can(), &[burst, unread(150)]), [false, true]);
        assert_eq!(
            after(can(), &[burst, unread(10), burst]),
            [false, false, true]
        );
        assert_eq!(
            after(can(), &[burst, unread(10), quiet, burst]),
            [false, false, false, false]
        );
        let mut verdict = turned_on();
        for _ in 1..LAYER_OFF_WINDOWS {
            assert!(!verdict.read(can(), &quiet) && !verdict.read(can(), &unread(10)));
        }
        assert_eq!(verdict.read_out().toward_off, LAYER_OFF_WINDOWS - 1);
        assert!(!verdict.read(can(), &unread(60)) && verdict.is_on());
        assert_eq!(
            verdict.read_out().toward_off,
            0,
            "its age alone breaks the run"
        );
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        rig.switch.held_by_libvpx(true);
        rig.window(50, 0, 1);
        rig.window_sent(50, 0, 1, false);
        rig.window(50, 0, 1);
        assert!(!rig.switch.is_on(), "failed sends are no evidence");
        rig.window(1, 0, 0);
        assert!(rig.switch.is_on(), "nor breaks the run");
    }

    /// FR-148 P4b-6 step 6e, cell 7: the lane runs the verdict over scripted
    /// gauges, with a libvpx stand-in holding the switch (CBR) and a declared
    /// viewer. Under `on`, two windows of loss turn the switch on at the frame
    /// that closes the second; the line says so, with the cost the encoder
    /// reported over that window; and the `path delivery` line reads the state.
    /// Under `shadow` the verdict turns on as `on`'s does, its line says so
    /// with `(shadow)`, and the switch stays off. Under `off` the lane runs no
    /// verdict: no look at the gauges, no line, no state. A lane whose switch
    /// no encoder holds runs none either, under `on` too.
    #[test]
    fn shadow_sets_nothing_on_sets_the_switch_off_never_runs_the_verdict() {
        for mode in [Mode::Off, Mode::Shadow, Mode::On] {
            let mut rig = Rig::new(mode);
            rig.declare(true);
            rig.switch.held_by_libvpx(true);
            let ((), out) = logged(|| {
                rig.window(50, 0, 1);
                rig.window(50, 0, 1);
                for _ in 0..4 {
                    rig.switch.made(4_100, Some(88));
                }
                rig.window(1, 0, 0);
            });
            let line = rig.counters.take(None);
            let on = Some(LayersRead {
                on: true,
                toward_on: 0,
                toward_off: 0,
            });
            let first = "off (why=quiet, loss=2.000 %, age_p90_ms=0, windows=1, qp=None, bpf=None, carrier=unknown, tcp_end=none)";
            let change = "on (why=loss, loss=2.000 %, age_p90_ms=0, windows=2, qp=88, bpf=4100, carrier=unknown, tcp_end=none)";
            match mode {
                Mode::Off => {
                    assert!(!rig.switch.is_on(), "off sets nothing");
                    assert_eq!(rig.fake.st().gauge_reads, 0, "off looks at nothing");
                    assert!(!out.contains("video layers"), "{out}");
                    assert_eq!(line, None);
                }
                Mode::Shadow => {
                    assert!(!rig.switch.is_on(), "shadow sets nothing");
                    assert!(
                        out.contains(&format!("video layers (shadow): {first}")),
                        "{out}"
                    );
                    assert!(
                        out.contains(&format!("video layers (shadow): {change}")),
                        "{out}"
                    );
                    assert_eq!(line.and_then(|l| l.layers), on);
                }
                Mode::On => {
                    assert!(rig.switch.is_on(), "on sets the switch");
                    assert!(out.contains(&format!("video layers: {first}")), "{out}");
                    assert!(out.contains(&format!("video layers: {change}")), "{out}");
                    assert_eq!(line.and_then(|l| l.layers), on);
                }
            }
            assert_eq!(
                out.matches("video layers").count(),
                (mode != Mode::Off) as usize * 2
            );
        }
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        let ((), out) = logged(|| {
            for _ in 0..4 {
                rig.window(50, 200, 5);
            }
        });
        assert!(!rig.switch.is_on(), "no encoder holds the switch");
        assert!(!out.contains("video layers"), "{out}");
        assert_eq!(rig.counters.take(None).and_then(|l| l.layers), None);
    }

    /// Cell 7's facts, from where the lane reads them: under `on`, with the
    /// switch on, the pump's word on a follower, the viewer's report, the
    /// encoder's rate control and a refusal each turn it off at the next
    /// window's close, the line naming the fact; and the `path delivery`
    /// line's windows toward on and off follow the windows.
    #[test]
    fn a_fact_turns_the_switch_off_at_the_next_window_s_close() {
        let state = |on, toward_on, toward_off| {
            Some(LayersRead {
                on,
                toward_on,
                toward_off,
            })
        };
        let read = |rig: &Rig| rig.counters.take(None).and_then(|l| l.layers);
        for why in [
            LayerWhy::Follower,
            LayerWhy::Undeclared,
            LayerWhy::Vbr,
            LayerWhy::Cell,
        ] {
            let mut rig = Rig::new(Mode::On);
            rig.declare(true);
            rig.switch.held_by_libvpx(true);
            rig.window(50, 0, 1);
            rig.window(50, 0, 0);
            assert_eq!(
                read(&rig),
                state(false, 1, 0),
                "{why:?}: one window of loss"
            );
            rig.window(50, 120, 0);
            assert_eq!(read(&rig), state(false, 0, 0), "{why:?}: a clean one");
            rig.window(50, 0, 1);
            assert_eq!(read(&rig), state(false, 1, 0), "{why:?}: one of age");
            rig.window(50, 0, 0);
            assert!(rig.switch.is_on(), "{why:?}: on, at the second over a bar");
            rig.window(1, 0, 0);
            assert_eq!(read(&rig), state(true, 0, 1), "{why:?}: one quiet");
            match why {
                LayerWhy::Follower => rig.followed.store(true, Relaxed),
                LayerWhy::Undeclared => rig.declare(false),
                LayerWhy::Vbr => rig.switch.held_by_libvpx(false),
                _ => rig.switch.refused(),
            }
            let ((), out) = logged(|| rig.window(1, 0, 0));
            assert!(!rig.switch.is_on(), "{why:?}");
            let said = format!("video layers: off (why={}, ", why.word());
            assert!(out.contains(&said), "{why:?}: {out}");
            assert_eq!(read(&rig), state(false, 0, 0), "{why:?}");
        }
    }

    /// FR-148 P4b-6 step 6e, cell 8, in the `vp9-444` build: the verdict's
    /// change reaches 6d's encoder through the switch, and the encoder's next
    /// packet is a key frame, with a discardable TL1 after it. The lane writes
    /// that key frame as any other: the key frame ledger counts it. The
    /// encoder said it holds the switch under CBR, and reported each packet it
    /// made.
    #[cfg(feature = "vp9-444")]
    #[test]
    fn the_change_lands_on_a_key_frame() {
        use crate::capture::{Damage, Frame, PixelFormat};
        use crate::encode::libvpx::{Vp9Chroma, Vp9Encoder};
        let frame = |k: u64| {
            let data: Vec<u8> = (0..64 * 64_u64)
                .flat_map(|i| {
                    let v = ((i % 64 + i / 64 + 2 * k) % 64 * 4) as u8;
                    [v, v / 2, 255 - v, 255]
                })
                .collect();
            Frame {
                width: 64,
                height: 64,
                stride: 64 * 4,
                pixel_format: PixelFormat::Bgra,
                data: data.into(),
                monotonic_us: 1_000 + k * 33_333,
                monitor: 0,
                damage: Damage::Unknown,
                source: None,
            }
        };
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        let mut enc = Vp9Encoder::new_with_fps_chroma(64, 64, 30, Vp9Chroma::Yuv444)
            .expect("init")
            .with_layering(rig.switch.clone());
        assert_eq!(rig.switch.holder(), Holder::Libvpx { cbr: true });
        let (mut k, mut bytes) = (0, 0);
        let mut next = |enc: &mut Vp9Encoder| {
            let mut out = enc.encode_sync(&frame(k)).expect("encode");
            k += 1;
            assert_eq!(out.len(), 1, "one packet a frame");
            let p = out.remove(0);
            bytes += p.data.len() as u64;
            p
        };
        assert!(next(&mut enc).is_keyframe, "the first frame");
        for _ in 0..3 {
            let p = next(&mut enc);
            assert!(!p.is_keyframe && !p.discardable, "unlayered while off");
        }
        rig.window(50, 0, 1);
        rig.window(50, 0, 1);
        assert!(!rig.switch.is_on(), "the second window is not closed yet");
        rig.window(1, 0, 0);
        assert!(rig.switch.is_on(), "the verdict's change");
        let key = next(&mut enc);
        assert!(key.is_keyframe, "the change lands on a key frame");
        let tl1 = next(&mut enc);
        assert!(tl1.discardable && !tl1.is_keyframe, "TL1 after it");
        let made = rig.switch.made_so_far();
        assert_eq!((made.frames, made.bytes), (6, bytes), "every packet made");
        let ledger = |rig: &Rig| rig.counters.take(None).unwrap().kf_written;
        let before = ledger(&rig);
        let wire = crate::encode::layering::record_bytes(&key, 0);
        rig.t += Duration::from_millis(10);
        let out = futures::executor::block_on(rig.lane.route_at(
            FrameKind::of(&wire),
            wire.len(),
            rig.t,
            rig.t,
        ))
        .expect("written");
        assert_eq!(out.dc, BYTES, "a key frame rides video-bytes");
        assert!(rig.lane.written_at(&out, true, rig.t));
        assert_eq!(
            ledger(&rig),
            (before.0 + 1, before.1),
            "the ledger counts it"
        );
    }

    /// FR-148 P4b-6 step 6e, cell 9: the `video layers` line, as a value
    /// (`LayersLine`), names its fields in their order and nothing after them,
    /// on one line at INFO, with `(shadow)` after `layers` under `shadow`.
    /// Every value is a number, `None`, a loss to three places, or a word of
    /// its field's closed set, over every why, class and end and the numbers'
    /// edges. And by type: the line's types name no `String` and no `str`, so
    /// a word can only be an enum's, and nor does the fn that writes it.
    #[test]
    fn the_line_names_its_fields_in_order_and_carries_no_string() {
        let full = LayersLine {
            session_id: sid(),
            mode: Mode::Shadow,
            on: true,
            why: LayerWhy::Loss,
            windows: 7,
            window: LayerWindow {
                written: 60_000,
                loss: Some(0.005_12),
                age_p90: Some(Duration::from_millis(120)),
                qp: Some(88),
                bpf: Some(4_100),
                carrier: C::TurnTcp,
                tcp_end: TcpEnd::Agent,
            },
        };
        let ((), out) = logged(|| emit_layers(&full));
        assert_eq!(out.lines().count(), 1, "one line: {out:?}");
        let session = ") session=65a1b2c3d4e5f60718293a4c";
        let mut rest = out.as_str();
        for want in [
            " INFO ",
            "video layers (shadow): on (",
            "why=loss",
            ", loss=0.512 %",
            ", age_p90_ms=120",
            ", windows=7",
            ", qp=88",
            ", bpf=4100",
            ", carrier=turn_tcp",
            ", tcp_end=agent",
        ] {
            let at = rest
                .find(want)
                .unwrap_or_else(|| panic!("{want:?} is not in order in {out:?}"));
            rest = &rest[at + want.len()..];
        }
        assert_eq!(
            rest.trim_end(),
            session,
            "nothing after the fields: {out:?}"
        );
        let mut lines = Vec::new();
        for why in [
            LayerWhy::Loss,
            LayerWhy::Age,
            LayerWhy::Quiet,
            LayerWhy::Undeclared,
            LayerWhy::Follower,
            LayerWhy::Vbr,
            LayerWhy::Cell,
            LayerWhy::Mode,
        ] {
            lines.push(LayersLine { why, ..full });
        }
        for carrier in C::ALL {
            lines.push(LayersLine {
                window: LayerWindow {
                    carrier,
                    ..full.window
                },
                ..full
            });
        }
        for tcp_end in [TcpEnd::None, TcpEnd::Agent, TcpEnd::Viewer, TcpEnd::Both] {
            lines.push(LayersLine {
                window: LayerWindow {
                    tcp_end,
                    ..full.window
                },
                ..full
            });
        }
        for (mode, on) in [(Mode::On, true), (Mode::On, false), (Mode::Shadow, false)] {
            lines.push(LayersLine { mode, on, ..full });
        }
        let edges = [
            (None, None, None, None, 0),
            (Some(0.0), Some(Duration::ZERO), Some(0), Some(0), 1),
            (
                Some(1.0e6),
                Some(Duration::MAX),
                Some(u64::MAX),
                Some(u64::MAX),
                u64::MAX,
            ),
        ];
        for (loss, age_p90, qp, bpf, windows) in edges {
            let window = LayerWindow {
                loss,
                age_p90,
                qp,
                bpf,
                ..full.window
            };
            lines.push(LayersLine {
                windows,
                window,
                ..full
            });
        }
        let ((), out) = logged(|| lines.iter().for_each(emit_layers));
        let printed: Vec<&str> = out.lines().collect();
        assert_eq!(printed.len(), lines.len(), "a line each");
        let words = |name: &str| -> Option<Vec<&'static str>> {
            match name {
                "why" => Some(vec![
                    "loss",
                    "age",
                    "quiet",
                    "undeclared",
                    "follower",
                    "vbr",
                    "cell",
                    "mode",
                ]),
                "carrier" => Some(C::ALL.iter().map(|c| c.word()).collect()),
                "tcp_end" => Some(vec!["none", "agent", "viewer", "both"]),
                _ => None,
            }
        };
        let digits = |v: &str| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit());
        let mut bad = Vec::new();
        for line in &printed {
            let head = [
                "video layers: on (",
                "video layers: off (",
                "video layers (shadow): on (",
                "video layers (shadow): off (",
            ];
            let Some((at, head)) = head.iter().find_map(|h| line.find(h).map(|at| (at, h))) else {
                bad.push(format!("no head: {line:?}"));
                continue;
            };
            let body = &line[at + head.len()..];
            let Some(body) = body.trim_end().strip_suffix(session) else {
                bad.push(format!("no close: {line:?}"));
                continue;
            };
            let mut names = Vec::new();
            for field in body.split(", ") {
                let Some((name, value)) = field.split_once('=') else {
                    bad.push(format!("{field:?} is no name=value in {line:?}"));
                    continue;
                };
                names.push(name);
                let known = match (words(name), name) {
                    (Some(words), _) => words.contains(&value),
                    (None, "loss") => {
                        value == "None"
                            || value.strip_suffix(" %").is_some_and(|v| {
                                v.split_once('.').is_some_and(|(int, frac)| {
                                    digits(int) && frac.len() == 3 && digits(frac)
                                })
                            })
                    }
                    (None, "windows") => digits(value),
                    (None, _) => value == "None" || digits(value),
                };
                if !known {
                    bad.push(format!("{name}={value}: not one of the field's values"));
                }
            }
            let order = [
                "why",
                "loss",
                "age_p90_ms",
                "windows",
                "qp",
                "bpf",
                "carrier",
                "tcp_end",
            ];
            if names != order {
                bad.push(format!("{names:?}: not the line's fields in order"));
            }
        }
        // The pin, on each type's body and the writer's, their comments left
        // out. (Each head is built from parts, so the search never finds this
        // cell.)
        let src = include_str!("media_deadline.rs").replace("\r\n", "\n");
        for (kind, name, open) in [
            ("struct", "LayersLine", " {"),
            ("struct", "LayerWindow", " {"),
            ("enum", "LayerWhy", " {"),
            ("fn", "emit_layers", "("),
        ] {
            let head = ["\npub ", kind, " ", name, open].concat();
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

    /// Every second frame discardable, from a referenced one.
    fn tl1(i: u32) -> FrameKind {
        match i % 2 {
            0 => FrameKind::Delta,
            _ => FrameKind::Discardable,
        }
    }

    /// The verdict's windows in a row toward off, as the `path delivery` line
    /// reads them.
    fn toward_off(rig: &Rig) -> Option<u32> {
        rig.counters
            .take(None)
            .and_then(|l| l.layers)
            .map(|read| read.toward_off)
    }

    /// FR-148 P4b-6 step 6e: the loss counts SCTP's loss events over the
    /// chunks of the frames written whole on `video-bytes` alone, the only
    /// channel whose chunks the events count: a `video-deadline` chunk that is
    /// reported missing is abandoned, never retransmitted. With layering on
    /// and every second frame on `video-deadline`, gauges that lose 1 % of
    /// `video-bytes`' chunks read 1 %, and not the half of it that a count over
    /// every frame written gives.
    #[test]
    fn the_loss_is_read_over_the_chunks_on_video_bytes_alone() {
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        rig.switch.held_by_libvpx(true);
        rig.window(50, 0, 1);
        rig.window(50, 0, 1);
        let rode = rig.window_kinds(200, 1_200, 0, 1, tl1);
        assert!(
            rig.switch.is_on(),
            "layering on, from the window's first frame"
        );
        assert_eq!(rode.iter().filter(|&&dc| dc == DL).count(), 100, "half");
        assert_eq!(rode.iter().filter(|&&dc| dc == BYTES).count(), 100);
        let loss = rig.loss_now().expect("read");
        assert!(
            (loss - 0.01).abs() < 1e-12,
            "the loss reads {:.3} %",
            loss * 100.0
        );
    }

    /// FR-148 P4b-6 step 6e: the same rule, as the verdict reads it. With
    /// layering on, a path that loses 0.15 % of the chunks on `video-bytes`
    /// keeps it on, each window over the quiet bar (0.1 %). Read over every
    /// frame written, half of them on `video-deadline`, it would read 0.075 %,
    /// under that bar, and 30 s of such windows would turn layering off while
    /// the path still loses.
    #[test]
    fn a_path_that_still_loses_keeps_layering_on() {
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        rig.switch.held_by_libvpx(true);
        rig.window(50, 0, 1);
        rig.window(50, 0, 1);
        for n in 0..LAYER_OFF_WINDOWS + 2 {
            // 100 frames of 8,000 bytes on `video-bytes`: 666.7 chunks, one lost.
            rig.window_kinds(200, 8_000, 0, 1, tl1);
            assert!(rig.switch.is_on(), "window {n}: on while the path loses");
        }
        let loss = rig.loss_now().expect("read");
        assert!((loss - 0.0015).abs() < 1e-12, "{loss}");
        assert_eq!(toward_off(&rig), Some(0), "no window was quiet");
    }

    /// FR-148 P4b-6 step 6e: with layering off every frame rides `video-bytes`,
    /// so the loss reads as it did over every frame written. Under `shadow`,
    /// and under `on` with the switch off, a key frame and its referenced
    /// deltas that lose one chunk in 100 read 1 %.
    #[test]
    fn with_layering_off_the_loss_reads_as_before() {
        for mode in [Mode::Shadow, Mode::On] {
            let mut rig = Rig::new(mode);
            rig.declare(true);
            rig.switch.held_by_libvpx(true);
            rig.window(50, 0, 0);
            let key_then_deltas = |i: u32| FrameKind::from(i == 0);
            let rode = rig.window_kinds(100, 1_200, 0, 1, key_then_deltas);
            assert!(!rig.switch.is_on(), "{mode:?}: layering off");
            assert!(rode.iter().all(|&dc| dc == BYTES), "{mode:?}: {rode:?}");
            assert_eq!(rode.len(), 100, "{mode:?}");
            let loss = rig.loss_now().expect("read");
            assert!((loss - 0.01).abs() < 1e-12, "{mode:?}: {loss}");
        }
    }

    /// FR-148 P4b-6 step 6e: a window whose frames all rode `video-deadline`
    /// wrote no chunk the loss events can count, so its loss is unread, as the
    /// loss of a window with no gauges is. It then counts only where its age
    /// alone decides: never as quiet, so it neither ends nor breaks a run of
    /// quiet windows with its age under the quiet bar, and with its age over
    /// that bar it breaks the run. A window with no frame written on either
    /// channel stays no evidence at all (cell 6).
    #[test]
    fn a_window_on_video_deadline_alone_reads_no_loss_and_is_never_quiet() {
        let mut rig = Rig::new(Mode::On);
        rig.declare(true);
        rig.switch.held_by_libvpx(true);
        rig.window(50, 0, 1);
        rig.window(50, 0, 1);
        let delta = |_| FrameKind::Delta;
        let disc = |_| FrameKind::Discardable;
        rig.window_kinds(50, 1_200, 0, 0, delta);
        assert!(rig.switch.is_on(), "on");
        for _ in 0..LAYER_OFF_WINDOWS - 2 {
            rig.window_kinds(50, 1_200, 0, 0, delta);
        }
        let rode = rig.window_kinds(50, 1_200, 0, 0, disc);
        assert!(rode.iter().all(|&dc| dc == DL), "{rode:?}");
        assert_eq!(toward_off(&rig), Some(LAYER_OFF_WINDOWS - 1));
        assert_eq!(rig.loss_now(), None, "no chunk the events count");
        rig.window_kinds(50, 1_200, 60, 0, disc);
        assert!(
            rig.switch.is_on(),
            "a window on video-deadline alone is never quiet"
        );
        assert_eq!(
            toward_off(&rig),
            Some(LAYER_OFF_WINDOWS - 1),
            "nor breaks the run"
        );
        rig.window_kinds(50, 1_200, 0, 0, delta);
        assert!(rig.switch.is_on());
        assert_eq!(
            toward_off(&rig),
            Some(0),
            "its age over the quiet bar breaks it"
        );
    }

    /// A session under `mode` whose lane reads its pump's switch, with a
    /// declared viewer, a CBR libvpx stand-in holding the switch, and two
    /// windows of loss behind it: under `on` the switch is on.
    fn layered(mode: Mode) -> (Arc<Session>, Pump, Rig) {
        let (session, pump, mut rig) = ends(mode);
        session
            .viewer_relay()
            .note(&lanes(Some(serde_json::json!(2))));
        rig.switch.held_by_libvpx(true);
        rig.window(50, 0, 1);
        rig.window(50, 0, 1);
        rig.window(1, 0, 0);
        assert_eq!(rig.switch.is_on(), mode == Mode::On, "{mode:?}");
        (session, pump, rig)
    }

    /// FR-148 P4b-6 step 6e: a follower turns layering off at the pump's pass
    /// that stores it ([`Pump::followed`]), before that pass's encode, with no
    /// window: the switch is off at once, and the next window's close reads
    /// the fact and names it. A follower already there, or one leaving,
    /// changes nothing more. Under `shadow` the switch is never on, and the
    /// verdict reads the fact as `on`'s does.
    #[test]
    fn a_follower_turns_the_switch_off_at_the_pass_that_stores_it() {
        for mode in [Mode::Shadow, Mode::On] {
            let (_session, pump, mut rig) = layered(mode);
            pump.followed(false);
            assert_eq!(rig.switch.is_on(), mode == Mode::On, "{mode:?}: none yet");
            pump.followed(true);
            assert!(
                !rig.switch.is_on(),
                "{mode:?}: off at the store, before a frame"
            );
            pump.followed(true);
            let ((), out) = logged(|| rig.window(1, 0, 0));
            let tag = if mode == Mode::Shadow {
                " (shadow)"
            } else {
                ""
            };
            let said = format!("video layers{tag}: off (why=follower, ");
            assert!(out.contains(&said), "{mode:?}: {out}");
            pump.followed(false);
            rig.window(1, 0, 0);
            assert!(!rig.switch.is_on(), "{mode:?}: a leave turns nothing on");
        }
    }

    /// FR-148 P4b-6 step 6e: a viewer's report that stops declaring `lanes`
    /// turns layering off where the control channel stores it
    /// ([`ViewerRelayReport::note`]), before the pump's next encode, with no
    /// window; one that still declares changes nothing. The next window's
    /// close reads the fact and names it.
    #[test]
    fn a_report_that_stops_declaring_turns_the_switch_off_at_its_store() {
        let (session, _pump, mut rig) = layered(Mode::On);
        let report = session.viewer_relay();
        report.note(&lanes(Some(serde_json::json!(3))));
        assert!(rig.switch.is_on(), "still declared");
        report.note(&lanes(None));
        assert!(
            !rig.switch.is_on(),
            "off at the report's store, before a frame"
        );
        let ((), out) = logged(|| rig.window(1, 0, 0));
        assert!(out.contains("video layers: off (why=undeclared, "), "{out}");
    }

    /// FR-148 P4b-6 step 6e: the verdict reads, at its window's close, each
    /// blocking fact stored since the window opened, gone or not: a follower
    /// that came and went, a report that undeclared and declared again, a VBR
    /// build or a refusal that a CBR build followed, each inside one window,
    /// turns the verdict off at that close, its line naming the fact. So the
    /// verdict and the switch, which the store turned off, agree, and two
    /// windows over a bar turn layering on again.
    #[test]
    fn a_fact_gone_by_the_close_still_turns_the_verdict_off_and_names_it() {
        for why in [
            LayerWhy::Follower,
            LayerWhy::Undeclared,
            LayerWhy::Vbr,
            LayerWhy::Cell,
        ] {
            let (session, pump, mut rig) = layered(Mode::On);
            let report = session.viewer_relay();
            match why {
                LayerWhy::Follower => {
                    pump.followed(true);
                    pump.followed(false);
                }
                LayerWhy::Undeclared => {
                    report.note(&lanes(None));
                    report.note(&lanes(Some(serde_json::json!(2))));
                }
                LayerWhy::Vbr => {
                    rig.switch.held_by_libvpx(false);
                    rig.switch.held_by_libvpx(true);
                }
                _ => {
                    rig.switch.refused();
                    rig.switch.held_by_libvpx(true);
                }
            }
            let ((), out) = logged(|| rig.window(1, 0, 0));
            let said = format!("video layers: off (why={}, ", why.word());
            assert!(out.contains(&said), "{why:?}: {out}");
            assert!(
                !rig.switch.is_on(),
                "{why:?}: the switch and the verdict agree"
            );
            let read = rig.counters.take(None).and_then(|l| l.layers);
            assert_eq!(read.map(|read| read.on), Some(false), "{why:?}");
            rig.window(50, 0, 1);
            rig.window(50, 0, 1);
            assert!(
                rig.switch.is_on(),
                "{why:?}: on again, once the fact is read"
            );
        }
    }

    /// FR-148 P4b-6 step 6e, in the `vp9-444` build: a follower joins a layered
    /// pump. The pump's pass takes the pipeline's key frame requests with its
    /// followers counted under the same lock, and stores the follower fact
    /// before its encode (`peer.rs`'s pass, which `layering`'s wiring cell
    /// pins), so libvpx finds the switch off when it lands the joiner's key
    /// frame: the join brings one key frame, the joiner's own, and an
    /// unlayered stream from it, past the next window's close, which names
    /// the follower.
    #[cfg(feature = "vp9-444")]
    #[test]
    fn a_join_brings_one_key_frame_the_joiner_s_own_and_an_unlayered_stream() {
        use crate::capture::{Damage, Frame, PixelFormat};
        use crate::encode::VideoEncoder;
        use crate::encode::libvpx::{Vp9Chroma, Vp9Encoder};
        use crate::media_share::{FollowerSink, Pipeline, PipelineKey};
        let _serial = crate::media_share::test_serial();
        let frame = |k: u64| {
            let data: Vec<u8> = (0..64 * 64_u64)
                .flat_map(|i| {
                    let v = ((i % 64 + i / 64 + 2 * k) % 64 * 4) as u8;
                    [v, v / 2, 255 - v, 255]
                })
                .collect();
            Frame {
                width: 64,
                height: 64,
                stride: 64 * 4,
                pixel_format: PixelFormat::Bgra,
                data: data.into(),
                monotonic_us: 1_000 + k * 33_333,
                monitor: 0,
                damage: Damage::Unknown,
                source: None,
            }
        };
        let (_session, pump, mut rig) = layered(Mode::On);
        let key = PipelineKey::FfmpegDc("TEST-FR148-6E-JOIN");
        let pipeline = Pipeline::register(key, pump.session_id);
        let mut enc = Vp9Encoder::new_with_fps_chroma(64, 64, 30, Vp9Chroma::Yuv444)
            .expect("init")
            .with_layering(pump.layering());
        let mut k = 0;
        // One pass, from the pipeline's key frame requests to the encode, in
        // the pump's order; then its packet as the send task writes it, 33 ms
        // after the one before.
        let mut pass = |enc: &mut Vp9Encoder, rig: &mut Rig| -> char {
            let (shared_kf, followers) = pipeline.take_keyframe_requested_counted();
            pump.followed(followers > 0);
            if shared_kf {
                enc.request_keyframe();
            }
            let mut out = enc.encode_sync(&frame(k)).expect("encode");
            k += 1;
            assert_eq!(out.len(), 1, "one packet a frame");
            let p = out.remove(0);
            let wire = crate::encode::layering::record_bytes(&p, 0);
            rig.t += Duration::from_millis(33);
            let kind = FrameKind::of(&wire);
            let out =
                futures::executor::block_on(rig.lane.route_at(kind, wire.len(), rig.t, rig.t))
                    .expect("written");
            assert!(rig.lane.written_at(&out, true, rig.t));
            match (p.is_keyframe, p.discardable) {
                (true, _) => 'K',
                (false, true) => 'd',
                (false, false) => '.',
            }
        };
        let before: String = (0..6).map(|_| pass(&mut enc, &mut rig)).collect();
        assert_eq!(before, "Kd.d.d", "layered before the join");
        let sink = FollowerSink {
            session_id: ObjectId::new(),
            video_bytes_dc: Arc::new(tokio::sync::Mutex::new(None)),
            control_dc: Arc::new(tokio::sync::Mutex::new(None)),
            keyframe_requested: Arc::new(AtomicBool::new(false)),
            target_resolution: Arc::new(Mutex::new(crate::peer::TargetResolution::Native)),
            quality_state: Arc::new(AtomicU8::new(2)),
            viewer_report: Arc::new(crate::encode::viewer_rate::ViewerFeedback::new()),
            priority: Arc::new(AtomicU8::new(1)),
            capture_native_dims: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            encoded_dims: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            chunk_framing: false,
        };
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("a runtime for the join");
        let joined = runtime
            .block_on(async { crate::media_share::try_join(key, sink, 30) })
            .expect("joined");
        // Two windows' frames: the first window closes about 150 frames on.
        let frames = 2 * 152;
        let (after, out) = logged(|| {
            (0..frames)
                .map(|_| pass(&mut enc, &mut rig))
                .collect::<String>()
        });
        let want = format!("K{}", ".".repeat(frames - 1));
        assert_eq!(
            after, want,
            "one key frame, the joiner's own, and an unlayered stream from it"
        );
        assert!(!rig.switch.is_on());
        assert_eq!(
            out.matches("video layers: off (why=follower, ").count(),
            1,
            "{out}"
        );
        drop(joined);
    }
}
