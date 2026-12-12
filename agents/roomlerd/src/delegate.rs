// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-43 P2a — the daemon side of the GUI-worker delegation channel.
//!
//! macOS forces two processes (a root LaunchDaemon has no WindowServer; a
//! GUI-session process cannot create a `utun`) but not two enrollments. The
//! daemon holds the enrollment and the worker holds the screen, so an rc
//! session has to cross between them. This module owns the crossing.
//!
//! **P2a is the channel only.** It carries the handshake and liveness; the nine
//! rc-session payloads land in P2b. The channel ships on its own because it is
//! the invasive half — an exception to LocalAPI's request/response invariant
//! (`localapi::Request::RcAttach`) — and an exception deserves to be proven
//! before anything is built on top of it.
//!
//! ## Why a secret, when every other verb trusts the socket
//!
//! For every other LocalAPI verb the 0600 socket **is** the authorisation: a
//! caller that can open it is the owning user or root, and the verbs are things
//! that user is entitled to do. Attaching is not like that. The legitimate
//! worker is an ordinary process in the user's session — and so is an
//! attacker's. Without a secret, any process in that session could volunteer to
//! serve the device's remote-control sessions: to be the thing that sees the
//! screen and receives the keystrokes.
//!
//! So the daemon mints a fresh secret for each worker it spawns and hands it
//! over **on the worker's stdin**. It is never written to disk, never in argv,
//! and never leaves the host.
//!
//! ⚠️ Two obvious alternatives were measured on a real Mac and rejected, and
//! both failures are silent, which is why they were measured rather than
//! assumed:
//!
//! - **the environment** — `sudo` in the spawn chain runs under the stock
//!   `Defaults env_reset` and discards it. This is not hypothetical: P1's
//!   `ROOMLER_MACOS_SUPERVISED` marker went out this way and never reached a
//!   single worker, unnoticed because nothing read it yet.
//! - **an inherited socketpair**, where possession of the fd would BE the
//!   authorisation — strictly better, but `sudo` closes inherited descriptors
//!   too. Recorded under "Dead hypotheses" in the FR, including that
//!   `launchctl asuser` alone preserves them, so it returns if the chain ever
//!   drops `sudo`.
//!
//! ## Default-deny, three ways
//!
//! 1. No secret issued means refuse. That is the state whenever the supervisor
//!    is off or launchd owns the worker, so "the feature is disabled" is not a
//!    separate code path — it is the absence of a secret.
//! 2. One attached worker at a time. A second attach is refused rather than
//!    displacing the first, because displacement is a denial-of-service
//!    primitive for any local process that guesses right.
//! 3. The secret is revoked when the worker stops, so a worker the supervisor
//!    has already released cannot come back.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use roomler_ai_remote_control::models::{AgentCaps, GuiWorkerBrief, RecordCap, Unavailable};
use roomler_ai_remote_control::signaling::{ClientMsg, ServerMsg};
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
#[cfg(unix)]
use tokio::net::{UnixListener, UnixStream};

/// Bytes of entropy in a minted secret, hex-encoded on the wire. The channel is
/// local and the secret lives for one spawn, so this is far past what an
/// attacker could grind, and it costs nothing.
// Used by `mint`, which only the unix listener path calls in production; the
// tests exercise it on every platform.
#[cfg_attr(not(unix), allow(dead_code))]
const SECRET_BYTES: usize = 32;

/// Directory holding the delegation socket.
///
/// Deliberately NOT the LocalAPI directory. `/var/run/roomler` is `0700 root`
/// so that nothing unprivileged can even reach the control socket, and that is
/// worth keeping exactly as it is: the worker needs to traverse ITS directory,
/// and widening the control socket's would trade a real protection for an
/// unrelated feature.
#[cfg(unix)]
const DELEGATE_DIR: &str = "/var/run/roomler-delegate";

/// One frame on the delegation channel.
///
/// Newline-delimited JSON, matching the LocalAPI protocol's shape but not its
/// wire: this is a private protocol between two processes of one install, so it
/// lives here rather than in the shared protocol crate.
///
/// P2a carries the handshake and liveness. The rc-session payloads
/// (`SessionCreated` / `SdpOffer` / `SdpAnswer` / `Ice` / `Terminate` inbound,
/// `SdpAnswer` / `Ice` / `SessionStats` / `Terminate` outbound) land in P2b.
#[derive(Serialize, Deserialize, Debug, Clone)]
#[serde(tag = "t", content = "d", rename_all = "snake_case")]
pub enum DelegateFrame {
    /// Daemon → worker, first frame: the attach was accepted.
    Attached {
        /// The daemon's version, so a worker can refuse a mismatch loudly
        /// instead of failing obscurely on a payload it cannot parse. Both ends
        /// ship in one binary, but the update path replaces them independently.
        daemon_version: String,
    },
    /// Either direction — liveness. A channel with no traffic is
    /// indistinguishable from a wedged one, and the daemon must be able to tell
    /// "no sessions right now" from "the worker is gone" *before* a controller
    /// is waiting on it.
    Ping,
    /// Either direction — the answer to [`DelegateFrame::Ping`].
    Pong,
    /// Daemon → worker: an rc-session message the daemon received on its
    /// control WS and is not able to serve itself.
    ///
    /// Carries `ServerMsg` verbatim rather than a translated shape. The two
    /// ends are the same binary, so a parallel representation would be a
    /// second definition of a wire that already exists — and the one thing
    /// worse than a protocol is two of them drifting apart.
    ToWorker { msg: Box<ServerMsg> },
    /// Worker → daemon: an rc-session message to put on the control WS.
    FromWorker { msg: Box<ClientMsg> },
    /// Worker → daemon: the worker's own capabilities, sent at attach and
    /// again whenever its `record` caps change (FR-85 P1e-mac: the person's
    /// remote-recording gate is live).
    ///
    /// FR-43 P2c. The daemon runs in session 0 and honestly reports
    /// `no-gui-session`; the worker is in the GUI session and holds the real
    /// grants. While a worker is attached, the DEVICE is a capture target, and
    /// the row has to say so or the dashboard tells the operator it is not one.
    WorkerCaps {
        caps: Box<AgentCaps>,
        /// FR-138 P2b — what this worker does with a delegated session beyond
        /// serving it, as words matched by equality ([`KEEP_DELEGATED`]). An
        /// older worker sends none, and an older daemon ignores the field.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        features: Vec<String>,
    },
    /// Daemon → worker: everything the daemon resolved while answering
    /// `rc:session.request`, which the worker's `rc:sdp.offer` handler needs.
    SessionParams(Box<SessionParams>),
    /// #1882 — daemon → worker: the overlay's v4 blocks, as the daemon's
    /// `tunnel_core::overlay_footprint` has them.
    ///
    /// The worker runs no overlay (a GUI-session process cannot create a
    /// `utun`), yet it serves its OWN enrollment's remote-desktop sessions, and
    /// those resolve the device's `rc_overlay` against the worker's footprint.
    /// Empty, it read the `utunN` address as foreign, and a session meant to
    /// stay off the overlay offered it as a host candidate (field, 0.4.122:
    /// `overlay_blocks=0`). Sent after [`DelegateFrame::Attached`], the moment
    /// the set grows and ahead of any frame queued after it grew (#3359), and
    /// behind a [`DelegateFrame::Pong`]; the worker adds what it is told. An
    /// older worker skips the frame, as every reader here skips what it does not know.
    OverlayFootprint {
        v4_nets: Vec<(std::net::Ipv4Addr, u8)>,
    },
    /// FR-92 — daemon → worker: a `roomler keep-busy status|off` that reached
    /// the DAEMON's LocalAPI. A root caller — `roomler exec <mac> roomler
    /// keep-busy off` — never sees the worker's per-user socket, while on a
    /// supervised Mac it is the worker that runs keep busy. So the daemon
    /// asks; `off` stops it first. The answer is
    /// [`DelegateFrame::KeepBusyTold`] with the same `id`.
    ///
    /// ⚠️ Before this the daemon answered for its own engine, which never runs
    /// there: a root `off` said "off" while the worker kept moving the pointer
    /// (field, 0.4.126). An older worker skips the frame, and the daemon then
    /// answers for itself as before, after [`KEEP_BUSY_ASK_WAIT`].
    KeepBusyAsk { id: u64, off: bool },
    /// FR-92 — worker → daemon: the worker's keep-busy state, answering the
    /// [`DelegateFrame::KeepBusyAsk`] with this `id`.
    KeepBusyTold {
        id: u64,
        info: Box<tunnel_core::localapi::KeepBusyInfo>,
    },
    /// FR-43 P3a — worker → daemon: the worker's own log lines, as its upload
    /// layer captured them. A worker with no enrollment has no row to upload
    /// them on, so the daemon uploads them on its own, each marked as the
    /// worker's ([`mark_worker_line`]). At most [`WORKER_LOG_LINES_PER_FRAME`]
    /// a frame. An older daemon skips the frame, and the lines stay on the Mac.
    WorkerLogs {
        lines: Vec<crate::logs_upload::LogLine>,
    },
    /// FR-43 P3b — worker → daemon: the person's own consent floor, from the
    /// file their row used to run on. Sent at attach and again when it changes.
    /// A one-row Mac's daemon takes the stricter of it and its own for every
    /// org's session ([`DelegateHost::person_floor`]); any other daemon, and an
    /// older one, skips it.
    PersonFloor(PersonFloor),
    /// FR-138 P2b — daemon → worker: this loop's control socket was lost on a
    /// transient exit, and the daemon will claim these sessions on its next
    /// connection. The worker keeps their peers for `keep_ms` at most, from the
    /// frame's receipt. Sent only to a worker that said [`KEEP_DELEGATED`].
    Detached {
        /// Hex, like every other id this channel carries.
        sessions: Vec<String>,
        /// The exit's label ([`crate::session_table::ConnExit::label`]).
        exit: String,
        /// The host's addresses moved: a kept peer closes once it leaves
        /// `Connected`, since the remote-control path has no ICE restart.
        netchange: bool,
        keep_ms: u64,
    },
    /// FR-138 P2b — daemon → worker: the server accepted the claim, and the
    /// session goes on.
    Resumed { session_id: String },
    /// FR-138 P2b — daemon → worker: close this session (the daemon's deadline,
    /// a terminal exit, a claim it can no longer make). The worker's own
    /// deadline closes a kept session anyway, so a lost `Close` leaks nothing.
    Close { session_id: String, reason: String },
    /// FR-138 P2b — daemon → worker: the server ended a session the daemon
    /// keeps a record of (a kick, the maximum length, a refused claim, the
    /// viewer's hang-up), with the `reason` and `limit` of its `rc:terminate`.
    /// An order, so the worker serves it wherever it serves orders, its own
    /// connection down included; the `Terminate` that crosses beside it waits
    /// for that connection. Whichever of the two the worker reads first ends
    /// the session, and the other finds nothing. Sent only to the worker whose
    /// records these are, which said [`KEEP_DELEGATED`].
    Ended {
        session_id: String,
        reason: roomler_ai_remote_control::models::EndReason,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        limit: Option<String>,
    },
    /// FR-149 P1 — daemon → worker: show this consent question of the root
    /// daemon's on the person's panel. `id` is the question's 24-hex ObjectId;
    /// the question carries the panel's text and the time left in
    /// milliseconds. Sent only to a worker that said
    /// [`crate::indicator::session_panel::CONSENT_PANEL`]. The answer is
    /// [`DelegateFrame::PanelTold`] with the same `id`, from a show the worker
    /// runs off its frame loop (`session_panel::Desk`): a panel whose main
    /// thread stalls never stops the channel's other frames. Additive both ways: an
    /// older worker never says the word, so it is never asked, and an older
    /// daemon drops the word and never asks; a reader on either side skips a
    /// frame it does not know (a debug line), as it always has.
    PanelAsk {
        id: String,
        question: crate::indicator::session_panel::PanelQuestion,
    },
    /// FR-149 P1 — worker → daemon: what the panel did with question `id`:
    /// `shown`, `busy`, or `not_up` with its reason. Read only on this
    /// channel, whose attach proved the secret, and only while `id` is asked
    /// ([`DelegateHost::ask_panel`]); a late `shown` gets a
    /// [`DelegateFrame::PanelHide`]. Unasked, `not_up` says the panel no
    /// longer shows a question it showed (a click the root half refused):
    /// the daemon moves it to the person's app while its broker asks it and
    /// it is on the panel's books, and drops the word otherwise. It routes a
    /// question and never decides one: the panel's answer takes the app's
    /// road (`consent_relay`).
    PanelTold {
        id: String,
        state: crate::indicator::session_panel::PanelState,
    },
    /// FR-149 P1 — daemon → worker: take question `id` down (it was answered,
    /// it ended, or its `shown` came after the wait).
    PanelHide { id: String },
}

/// FR-138 P2b — the word a worker says in [`DelegateFrame::WorkerCaps`] when it
/// keeps a delegated session's peer through the daemon's control-socket loss.
/// Matched by equality, as `RpcCap` is.
pub const KEEP_DELEGATED: &str = "keep-delegated";

/// FR-138 P2b — the words this worker says in its caps frame: it keeps a
/// delegated session's peer through the daemon's control-socket loss, on the
/// daemon's orders ([`KEEP_DELEGATED`]).
///
/// #3864 — `relays_consent`: a worker with no enrollment (a one-row Mac's)
/// lists and decides the root half's consent questions for its person's app.
///
/// FR-149 P1 — `hosts_panel`: such a worker, in a build with the macOS panel
/// and with `ROOMLERD_SESSION_PANEL` on, shows the root daemon's questions on
/// its panel ([`crate::indicator::session_panel::hosts_the_panel`]).
pub fn worker_features(relays_consent: bool, hosts_panel: bool) -> Vec<String> {
    let mut words = vec![KEEP_DELEGATED.to_string()];
    if relays_consent {
        words.push(crate::consent_relay::RELAY_CONSENT.to_string());
    }
    if hosts_panel {
        words.push(crate::indicator::session_panel::CONSENT_PANEL.to_string());
    }
    words
}

/// FR-138 P2b — the feature words the daemon knows. A word a worker gains is
/// added here too, or the daemon never hears it.
const WORKER_FEATURE_WORDS: [&str; 3] = [
    KEEP_DELEGATED,
    crate::consent_relay::RELAY_CONSENT,
    crate::indicator::session_panel::CONSENT_PANEL,
];

/// FR-138 P2b — what the daemon keeps of its worker's feature words, as
/// [`worker_words`] keeps its capability words (#3706): the words this build
/// knows ([`WORKER_FEATURE_WORDS`]), each once, in the worker's order,
/// matched by equality. Any other word is dropped, a near miss of a known
/// word too.
fn worker_feature_words(features: &[String]) -> Vec<String> {
    let mut kept: Vec<String> = Vec::new();
    for word in features {
        if WORKER_FEATURE_WORDS.contains(&word.as_str()) && !kept.contains(word) {
            kept.push(word.clone());
        }
    }
    kept
}

/// `skip_serializing_if` for a flag whose `false` an older reader already
/// assumes.
fn is_false(b: &bool) -> bool {
    !*b
}

/// FR-138 P2b — the daemon's orders about the sessions it will claim, on the
/// worker's own lane: served wherever the worker's signalling loop waits, its
/// own connection's select and its backoff, so a roll's orders and the
/// deadlines are served while the worker's own socket is down too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WorkerOrder {
    /// [`DelegateFrame::Detached`].
    Detached {
        sessions: Vec<String>,
        exit: String,
        netchange: bool,
        keep_ms: u64,
    },
    /// [`DelegateFrame::Resumed`].
    Resumed { session_id: String },
    /// [`DelegateFrame::Close`].
    Close { session_id: String, reason: String },
    /// [`DelegateFrame::Ended`].
    Ended {
        session_id: String,
        reason: roomler_ai_remote_control::models::EndReason,
        limit: Option<String>,
    },
    /// The channel to the daemon ended, and both processes may live on (D5):
    /// the delegated sessions' links stop waiting until the next attach.
    /// `cause` says why the channel ended.
    Paused { cause: String },
    /// The channel is back: the delegated sessions' links point at it again.
    Attached,
}

impl WorkerOrder {
    /// FR-138 P2b (second review LOW-B) — the order's kind, for a line that
    /// says which order was lost.
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Detached { .. } => "detached",
            Self::Resumed { .. } => "resumed",
            Self::Close { .. } => "close",
            Self::Ended { .. } => "ended",
            Self::Paused { .. } => "paused",
            Self::Attached => "attached",
        }
    }

    /// FR-138 P2b (second review LOW-B) — the sessions the order names, for
    /// the same line. None for the channel's own `Paused` and `Attached`.
    pub fn session_ids(&self) -> Vec<String> {
        match self {
            Self::Detached { sessions, .. } => sessions.clone(),
            Self::Resumed { session_id }
            | Self::Close { session_id, .. }
            | Self::Ended { session_id, .. } => vec![session_id.clone()],
            Self::Paused { .. } | Self::Attached => Vec::new(),
        }
    }
}

/// FR-138 P2b — where a frame from the daemon goes in the worker.
#[derive(Debug)]
pub enum WorkerLane {
    /// The signalling loop's inbound lane, in order: params before the offer.
    Inbound(WorkerInbound),
    /// The orders lane ([`WorkerOrder`]).
    Order(WorkerOrder),
    /// Served by the attach loop itself (liveness, keep busy, the footprint).
    Here(DelegateFrame),
}

/// FR-138 P2b — the worker's route for a frame from the daemon: params and rc
/// messages to the inbound lane, the daemon's orders about the sessions it
/// will claim to the orders lane, the rest to the attach loop. A pure function,
/// because the attach loop is `cfg(unix)` and this must be testable everywhere.
pub fn worker_lane(frame: DelegateFrame) -> WorkerLane {
    match frame {
        DelegateFrame::SessionParams(p) => WorkerLane::Inbound(WorkerInbound::Params(p)),
        DelegateFrame::ToWorker { msg } => WorkerLane::Inbound(WorkerInbound::Msg(msg)),
        DelegateFrame::Detached {
            sessions,
            exit,
            netchange,
            keep_ms,
        } => WorkerLane::Order(WorkerOrder::Detached {
            sessions,
            exit,
            netchange,
            keep_ms,
        }),
        DelegateFrame::Resumed { session_id } => {
            WorkerLane::Order(WorkerOrder::Resumed { session_id })
        }
        DelegateFrame::Close { session_id, reason } => {
            WorkerLane::Order(WorkerOrder::Close { session_id, reason })
        }
        // The server's end of a session the daemon keeps a record of: on this
        // lane it is served while the worker's own socket redials, where the
        // `Terminate` beside it on the inbound lane waits for that socket.
        DelegateFrame::Ended {
            session_id,
            reason,
            limit,
        } => WorkerLane::Order(WorkerOrder::Ended {
            session_id,
            reason,
            limit,
        }),
        other => WorkerLane::Here(other),
    }
}

/// FR-138 P2b (A1) — whether a delegable message about a session is served by
/// the daemon instead of crossing: a session the daemon's own table holds,
/// attached or kept, is the daemon's, and a worker that attached since must not
/// be handed its `Terminate` or `Ice`. Only while the table is `keeping`
/// (P4-0): otherwise, the switch on alone included, the gate is what it was.
pub(crate) fn served_by_daemon(keeping: bool, daemon_holds: bool) -> bool {
    keeping && daemon_holds
}

/// FR-138 P2b (A2) — whether a delegated session's params say `keepable`: a
/// window open on this connection (P4-0: the switch alone is not enough), an
/// attached worker that said [`KEEP_DELEGATED`], and not an external session,
/// never kept (FR-138 D3). Anything else is served as today.
pub(crate) fn session_keepable(window_open: bool, worker_keeps: bool, external: bool) -> bool {
    window_open && worker_keeps && !external
}

/// FR-138 P2b (A1) — the session a delegable server message is about.
pub(crate) fn server_session_id(msg: &ServerMsg) -> Option<bson::oid::ObjectId> {
    match msg {
        ServerMsg::SessionCreated { session_id, .. }
        | ServerMsg::SdpOffer { session_id, .. }
        | ServerMsg::SdpAnswer { session_id, .. }
        | ServerMsg::Ice { session_id, .. }
        | ServerMsg::Terminate { session_id, .. } => Some(*session_id),
        _ => None,
    }
}

/// FR-43 P3b — what the person at a one-row Mac asked of every session: the
/// floor their own row's broker used to enforce. Before one row, a person's
/// `auto_grant_session = false` bound their own row; with that row gone, the
/// daemon's `Request` arm is the only consent there is, so the floor has to
/// reach it.
///
/// It can only TIGHTEN the daemon's own floor, never loosen it, so it is not
/// the authority over the root's gates that #2871 left open. A worker that
/// sends a looser value than the daemon's changes nothing.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
pub struct PersonFloor {
    /// The person's `auto_grant_session`. Absent reads as `false`, the
    /// stricter value: a frame that does not say whether it may auto-grant
    /// does not get to.
    #[serde(default)]
    pub auto_grant_session: bool,
    /// The person's `rc_clipboard`, `rc_files` and `rc_audio`. An absent or
    /// unknown value reads as `off` ([`FeaturePolicy`]'s rule).
    ///
    /// [`FeaturePolicy`]: roomler_ai_remote_control::models::FeaturePolicy
    #[serde(default = "PersonFloor::closed_policy")]
    pub session_policy: roomler_ai_remote_control::models::SessionPolicy,
}

impl PersonFloor {
    /// What a frame that names no session policy is held to: everything off.
    fn closed_policy() -> roomler_ai_remote_control::models::SessionPolicy {
        use roomler_ai_remote_control::models::FeaturePolicy;
        roomler_ai_remote_control::models::SessionPolicy {
            clipboard: FeaturePolicy::Off,
            files: FeaturePolicy::Off,
            audio: FeaturePolicy::Off,
        }
    }

    /// The local consent mode with the person's floor folded in: a person who
    /// refuses to auto-grant turns the daemon's `AutoGrant` into a prompt.
    /// Anything else keeps the daemon's own, which is already as strict.
    pub fn consent(floor: Option<Self>, local: crate::consent::Mode) -> crate::consent::Mode {
        match (floor, local) {
            (Some(f), crate::consent::Mode::AutoGrant) if !f.auto_grant_session => {
                crate::consent::Mode::from_config(false)
            }
            (_, local) => local,
        }
    }

    /// The device's `rc_*` floor with the person's folded in, feature by
    /// feature: `off` beats `ask` beats `on`.
    pub fn session_policy(
        floor: Option<Self>,
        device: roomler_ai_remote_control::models::SessionPolicy,
    ) -> roomler_ai_remote_control::models::SessionPolicy {
        let Some(f) = floor else { return device };
        let p = f.session_policy;
        roomler_ai_remote_control::models::SessionPolicy {
            clipboard: device.clipboard.stricter(p.clipboard),
            files: device.files.stricter(p.files),
            audio: device.audio.stricter(p.audio),
        }
    }
}

/// FR-43 P3b — is this process a one-row Mac's daemon: `macos_one_row` with the
/// supervisor on, and not itself the worker? Only there does a secondary org's
/// loop get the host, and only there does the host apply the person's floor
/// and hand a session over only once its params crossed. Everywhere else a
/// secondary org keeps [`Delegation::Off`], as before P3b.
pub fn one_row_daemon(one_row: bool, supervise_gui_worker: bool, supervised: bool) -> bool {
    one_row && supervise_gui_worker && !supervised
}

/// FR-43 P3b — the org a loop hands sessions over for: `None` for the primary,
/// a secondary's `[[orgs]]` label otherwise. Keyed on `is_primary` and not on
/// the label, so no label stands in for the primary.
pub fn org_key(is_primary: bool, label: &str) -> Option<&str> {
    (!is_primary).then_some(label)
}

/// #3695 — the longest attach line the daemon reads off a fresh connection.
/// The line is the worker's secret, `2 * SECRET_BYTES` = 64 hex characters;
/// 1 KiB is 16 times that. A longer line closes the connection before any
/// secret is compared.
pub const ATTACH_LINE_MAX: usize = 1024;

/// #3695 — the longest frame line the daemon reads from its worker. The
/// largest frame a worker sends is a full [`DelegateFrame::WorkerLogs`]:
/// [`WORKER_LOG_LINES_PER_FRAME`] lines of at most [`WORKER_LOG_LINE_MAX`]
/// bytes each, about 1.6 MiB. Every other frame it sends (a session's
/// answer, candidates and stats, a recording's claim, its capabilities, its
/// keep-busy and consent-floor reports, liveness) is under 64 KiB. 4 MiB is
/// 2.5 times the largest; a longer line closes the channel.
pub const DELEGATE_LINE_MAX: usize = 4 * 1024 * 1024;

/// FR-43 P3a — the most log lines one [`DelegateFrame::WorkerLogs`] carries.
pub const WORKER_LOG_LINES_PER_FRAME: usize = 100;

/// FR-43 P3a — the longest message a relayed worker line keeps, in bytes. With
/// [`WORKER_LOG_LINES_PER_FRAME`] it bounds a frame, and it keeps a line well
/// under the server's per-line limit, which refuses a whole batch over it.
pub const WORKER_LOG_MSG_MAX: usize = 8 * 1024;

/// FR-43 P3a — the field and value that mark a line as the GUI worker's on the
/// daemon's row.
pub const WORKER_LOG_FIELD: &str = "process";
pub const WORKER_LOG_PROCESS: &str = "gui-worker";

/// #3695 — the most bytes one relayed worker line takes, JSON-encoded as it
/// travels in a [`DelegateFrame::WorkerLogs`]. With
/// [`WORKER_LOG_LINES_PER_FRAME`] it holds a full frame to about 1.6 MiB,
/// under [`DELEGATE_LINE_MAX`], so a worker never sends a frame its daemon
/// refuses. Twice [`WORKER_LOG_MSG_MAX`]: a message cut to that and a few
/// fields fit whole.
pub const WORKER_LOG_LINE_MAX: usize = 16 * 1024;

/// FR-43 P3a — cut `line`'s message to [`WORKER_LOG_MSG_MAX`] bytes, on a
/// character boundary. #3695 — then hold the whole line, encoded, to
/// [`WORKER_LOG_LINE_MAX`]: its fields go first, then its message and its
/// target are halved until it fits. Both ends run this, the worker before it
/// sends a line and the daemon before it keeps one.
pub fn trim_worker_line(line: &mut crate::logs_upload::LogLine) {
    cut_to(&mut line.msg, WORKER_LOG_MSG_MAX);
    let encoded = |line: &crate::logs_upload::LogLine| {
        serde_json::to_vec(line).map_or(usize::MAX, |bytes| bytes.len())
    };
    if encoded(line) <= WORKER_LOG_LINE_MAX {
        return;
    }
    line.fields.clear();
    while encoded(line) > WORKER_LOG_LINE_MAX {
        if !line.msg.is_empty() {
            let half = line.msg.len() / 2;
            cut_to(&mut line.msg, half);
        } else if !line.target.is_empty() {
            let half = line.target.len() / 2;
            cut_to(&mut line.target, half);
        } else {
            break;
        }
    }
}

/// Cut `s` to at most `max` bytes, on a character boundary.
fn cut_to(s: &mut String, max: usize) {
    if s.len() > max {
        let mut end = max;
        while !s.is_char_boundary(end) {
            end -= 1;
        }
        s.truncate(end);
    }
}

/// #3695 — the `apps`, `audio` and `permissions` words a worker may give for
/// its device: the words this build's own builders write
/// (`encode/caps.rs`: `apps_caps_for`, and `compute_caps`'s audio and
/// permission words). Its `record` words are those [`RecordCap`] reads. A
/// word a builder gains is added here too, or a delegated Mac does not pass
/// it on.
const WORKER_APPS_WORDS: [&str; 4] = ["status", "list", "focus", "launch"];
const WORKER_AUDIO_WORDS: [&str; 1] = ["opus"];
const WORKER_PERMISSION_WORDS: [&str; 3] = ["screen-capture", "input", "no-gui-session"];

/// #3695 — the longest `unavailable["audio"]` code the daemon keeps from its
/// worker, a word of `[a-z0-9-]` (`no-session`). A code that is not one drops
/// the reason.
pub const WORKER_REASON_CODE_MAX: usize = 64;

/// #3695 — the longest `unavailable["audio"]` reason the daemon keeps from
/// its worker, cut on a character boundary. The reason is one sentence for
/// the person at the viewer; the longest the agent writes today is under 200
/// bytes.
pub const WORKER_REASON_MAX: usize = 512;

/// #3695 — what the daemon keeps of its worker's capabilities: the words that
/// are the worker's to say, and nothing else. Those are the fields
/// [`DelegateHost::effective_record`], [`DelegateHost::effective_apps`],
/// [`DelegateHost::effective_audio`] and [`DelegateHost::effective_permissions`]
/// hand on; codecs, encoders and every other field stay the daemon's own and
/// are never read from the worker. Each list keeps the words this build knows,
/// each once, in the worker's order; `permissions` keeps `None` apart from
/// `Some([])`, which says the worker holds neither permission.
fn worker_words(caps: AgentCaps) -> AgentCaps {
    fn known(words: &[String], allowed: impl Fn(&str) -> bool) -> Vec<String> {
        let mut kept: Vec<String> = Vec::new();
        for word in words {
            if allowed(word) && !kept.contains(word) {
                kept.push(word.clone());
            }
        }
        kept
    }
    let mut kept = AgentCaps {
        record: known(&caps.record, |w| RecordCap::from_wire(w).is_some()),
        apps: known(&caps.apps, |w| WORKER_APPS_WORDS.contains(&w)),
        audio: known(&caps.audio, |w| WORKER_AUDIO_WORDS.contains(&w)),
        permissions: caps
            .permissions
            .as_deref()
            .map(|words| known(words, |w| WORKER_PERMISSION_WORDS.contains(&w))),
        has_input_permission: caps.has_input_permission,
        ..AgentCaps::default()
    };
    if let Some(why) = caps.unavailable.get("audio") {
        let code_ok = !why.code.is_empty()
            && why.code.len() <= WORKER_REASON_CODE_MAX
            && why
                .code
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if code_ok {
            let mut reason = why.reason.clone();
            cut_to(&mut reason, WORKER_REASON_MAX);
            kept.unavailable
                .insert("audio".into(), Unavailable::new(&why.code, &reason));
        }
    }
    kept
}

/// The permission pair a worker's held caps give the device
/// ([`DelegateHost::effective_permissions`]). A worker that said no list says
/// it holds neither permission: `[]`, never the root daemon's own words.
fn permission_pair(caps: &AgentCaps) -> (Vec<String>, bool) {
    (
        caps.permissions.clone().unwrap_or_default(),
        caps.has_input_permission,
    )
}

/// #3992 — what the device announces of its attached worker, read in one hold
/// of its caps ([`DelegateHost::worker_announced`]). Each word means what its
/// `effective_*` reader returns.
#[derive(Debug, Clone, PartialEq)]
pub struct WorkerAnnounced {
    /// [`DelegateHost::effective_permissions`]. `([], false)` says the worker
    /// holds neither permission, and the row must read `[]`, never the root
    /// daemon's `no-gui-session`.
    pub permissions: (Vec<String>, bool),
    /// [`DelegateHost::effective_record`].
    pub record: Vec<String>,
    /// [`DelegateHost::effective_apps`].
    pub apps: Vec<String>,
    /// [`DelegateHost::effective_audio`].
    pub audio: crate::encode::caps::AudioWords,
}

/// FR-43 P3a — a worker's line as the daemon uploads it: trimmed, and marked as
/// the worker's. The daemon sets the mark, so a worker cannot pass a line off
/// as the daemon's own.
pub fn mark_worker_line(line: &mut crate::logs_upload::LogLine) {
    trim_worker_line(line);
    line.fields.insert(WORKER_LOG_FIELD, WORKER_LOG_PROCESS);
}

/// FR-92 — how long the daemon waits for the worker's answer to a
/// [`DelegateFrame::KeepBusyAsk`]: a local `off` waits up to
/// [`crate::keep_busy::LOCAL_OFF_WAIT`] for the engine, plus the crossing.
pub const KEEP_BUSY_ASK_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Everything the daemon resolved for a session while answering
/// `rc:session.request`.
///
/// ⚠️ This type exists because the five "rc-session" messages are NOT
/// independent: `Request` RESOLVES a session's parameters and stashes them, and
/// `SdpOffer` CONSUMES them. Delegating only the latter left the worker
/// defaulting all seven — field-measured on 0.4.42, where the browser had
/// negotiated `data-channel-h264` while the worker, defaulting `transport` to
/// `None`, wrote 13 MB to the legacy RTP TRACK the browser was not reading.
/// Input kept working (a separate data channel), so the session looked alive
/// and showed nothing.
///
/// ⚠️ The RESOLVED values travel, not the `Request` itself. The daemon has
/// already told the SERVER what it chose, so its resolution is authoritative;
/// re-resolving in the worker would let the two disagree whenever their
/// capability probes differ — and they are different processes in different
/// sessions, so they can.
///
/// ⚠️ Adding a field here means adding it to the `Request` handler that fills
/// it AND the `SdpOffer` handler that reads it. A seventh parallel map keyed by
/// session id is the smell that made this bug possible; consolidating them is
/// the real cleanup, and this struct is the shape it should take.
#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct SessionParams {
    /// Hex, like every other id this channel carries.
    pub session_id: String,
    pub codec: String,
    pub transport: Option<String>,
    pub chroma: Option<String>,
    pub chunk_framing: bool,
    pub audio: bool,
    pub permissions: roomler_ai_remote_control::permissions::Permissions,
    pub controller_name: String,
    pub input_mode: Option<roomler_ai_remote_control::models::InputMode>,
    pub asking_org: Option<String>,
    /// FR-85 P1e-mac — the session's `record` context. A daemon older than
    /// P1e-mac sends none, and the session's `record` channel then refuses
    /// `unavailable`, exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<DelegatedRecord>,
    /// #1882 — whether the session may use the overlay, and the overlay
    /// blocks the daemon resolved it against: the worker runs no overlay, so
    /// it cannot read them itself. `None` (a daemon older than the field)
    /// reads as the default — off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rc_overlay: Option<crate::rc_overlay::RcOverlay>,
    /// FR-101 P4b-2 — the session's idle limit in seconds (`Request.idle_secs`).
    /// The worker keeps it: it owns the peer, the input and the screen the
    /// limit is measured on. `None` (no limit, or a daemon older than the
    /// field) never ends a session as idle.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idle_secs: Option<u32>,
    /// FR-99 P3b — the device policy's lock ask (`Request.lock_on_end`). The
    /// worker takes it into the lock decision: the session goes live, and
    /// ends, in its process. `None` (nothing asked, or a daemon older than
    /// the field) leaves the owner's own `lock_on_end`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lock_on_end: Option<roomler_ai_remote_control::models::LockOnEnd>,
    /// FR-135 §7.1 — the daemon's `rc_media_legacy` entries, its env fold
    /// included (`RemoteConfigServices::media_legacy_for_delegate`). The worker
    /// adds them to its own before it decides the session's media paths: it
    /// builds the peer from its own file, which a push to the root's row never
    /// reaches. Legacy entries only send a path back, so adding them can never
    /// turn new code on. `None` from a daemon older than the field, or with no
    /// entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_legacy: Option<String>,
    /// FR-138 P2b — the daemon will claim this session through the loss of its
    /// control socket, so the worker builds it on its delegated table, whose
    /// peers it keeps on the daemon's orders. Said only to a worker that said
    /// [`KEEP_DELEGATED`], and only with the device's switch on; absent (an
    /// older daemon) reads `false`, which is today.
    #[serde(default, skip_serializing_if = "is_false")]
    pub keepable: bool,
}

/// FR-85 P1e-mac — what a delegated session's `record` channel needs, carried
/// across the socket. The daemon resolves it while handling `Request` (was the
/// session consented on the host, so a recording must ask again?). The worker
/// is the half that owns the peer, the recorder and the person's own gates:
/// on a supervised Mac it IS the person, in their GUI session, holding the
/// Screen Recording grant it already captures with.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub struct DelegatedRecord {
    /// Hex, like every other id this channel carries.
    pub controller_user_id: String,
    /// `Some` = the session was consented on the host, so a recording asks
    /// the host again within this window; `None` = auto-granted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_window_ms: Option<u64>,
}

/// FR-85 P1e-mac — how many delegated `RECORD` sessions the daemon remembers
/// for [`DelegateHost::relay_upstream`]. Oldest out first: a claim about a
/// session this far back has no live session left for the server to file it
/// under anyway. Generous (≈ 30 KB), so a controller cannot push a live
/// recording's session out by opening sessions while it records.
const RECORD_SESSIONS_KEPT: usize = 1024;

/// FR-43 P3b — how many handed-over sessions the daemon remembers the org of.
/// Oldest out first; a reply for a session this far back goes to the primary,
/// as every reply did before P3b. Generous for the same reason as
/// [`RECORD_SESSIONS_KEPT`]: a controller cannot push a live session's org out
/// by opening sessions.
const SESSION_ORGS_KEPT: usize = 1024;

/// #4543 — how many sessions asked while no worker was attached a one-row
/// Mac's daemon holds the params of ([`Inner::held_params`]). Oldest out: a
/// session pushed out is served by the root daemon, as every such session was
/// before #4543. Only a consent wait holds one, so a few are the most a real
/// Mac ever holds at once.
const HELD_PARAMS_KEPT: usize = 64;

/// What the worker's signalling loop receives over the delegation channel.
///
/// Two shapes, and the ORDER between them is load-bearing: params must land
/// before the offer that consumes them. They do, because both travel one
/// ordered channel and the server always sends `Request` before `SdpOffer`.
#[derive(Debug)]
pub enum WorkerInbound {
    /// Parameters for a session that is about to be offered.
    Params(Box<SessionParams>),
    /// An rc message to serve.
    Msg(Box<ServerMsg>),
}

/// The socket a worker running as `uid` dials.
///
/// Per-uid, so a console-user change cannot leave the new worker dialling the
/// old one's endpoint.
#[cfg(unix)]
pub fn socket_path(uid: u32) -> std::path::PathBuf {
    std::path::Path::new(DELEGATE_DIR).join(format!("{uid}.sock"))
}

/// The GUI worker's end of delegation: what the signalling loop reads and
/// writes while [`crate::delegate_worker`] owns the socket.
///
/// Two ordinary channels rather than the socket itself, because the socket
/// outlives a WS reconnect and the signalling loop does not. The attach loop
/// keeps the socket and reconnects it independently; the signalling loop just
/// sees messages arrive and replies leave.
pub struct WorkerLink {
    /// rc messages the daemon delegated, waiting for the signalling loop.
    pub inbound: tokio::sync::mpsc::Receiver<WorkerInbound>,
    /// Replies from a delegated session — the answer, its peer's ICE, its
    /// stats, its terminate — drained by the attach loop into `FromWorker`
    /// frames.
    ///
    /// ⚠️ ONE queue for all of them, deliberately. On the WS path the
    /// synchronous answer jumps the outbound queue (`handle_server_msg` holds
    /// `&mut ws` for its whole duration), so it always precedes the peer's
    /// first candidates. Here it does not, and that is safe because the
    /// CONTROLLER already buffers early ICE — `useRemoteControl.ts` keeps a
    /// `pendingRemoteIce` list precisely because `addIceCandidate` throws
    /// before `setRemoteDescription`, and flushes it once the answer lands.
    /// Checked rather than assumed; a priority queue here would be machinery
    /// for a guarantee nothing needs.
    pub outbound: tokio::sync::mpsc::Sender<ClientMsg>,
    /// FR-138 P2b — the daemon's orders about the sessions it will claim
    /// ([`WorkerOrder`]), on their own lane: the signalling loop serves them
    /// wherever it waits, its own connection down included. Taken once by the
    /// loop ([`Delegation::worker_side`]); `None` where no attach loop feeds
    /// one.
    pub orders: Option<tokio::sync::mpsc::Receiver<WorkerOrder>>,
}

/// How this process takes part in delegation.
///
/// A process is the supervising DAEMON or the supervised WORKER, never both —
/// so this is one value rather than two options that could disagree, and
/// "neither" is the ordinary case on every platform.
pub enum Delegation {
    /// Not supervising and not supervised. Every platform but macOS, and macOS
    /// too until `macos_supervise_gui_worker` is on.
    Off,
    /// The root daemon: hands delegable rc messages to an attached worker, and
    /// puts the worker's replies on its own control WS.
    Daemon(DelegateHost),
    /// The GUI worker: serves what the daemon hands it, using the session
    /// state it already has.
    Worker(WorkerLink),
}

impl Delegation {
    /// FR-43 P3b — what a SECONDARY org's loop is given: the host on a one-row
    /// Mac's daemon ([`one_row_daemon`]), which is the only caller to pass
    /// one, and [`Delegation::Off`] everywhere else.
    pub fn for_secondary(host: Option<&DelegateHost>) -> Self {
        host.map_or(Delegation::Off, |h| Delegation::Daemon(h.clone()))
    }

    /// The daemon's channel, when this process is the daemon.
    pub fn host(&self) -> Option<&DelegateHost> {
        match self {
            Delegation::Daemon(h) => Some(h),
            _ => None,
        }
    }

    /// The worker's two ends, when this process is the worker. Split so the
    /// receiver can be polled while the sender is lent to a session.
    pub fn worker_mut(
        &mut self,
    ) -> Option<(
        &mut tokio::sync::mpsc::Receiver<WorkerInbound>,
        &tokio::sync::mpsc::Sender<ClientMsg>,
    )> {
        match self {
            Delegation::Worker(link) => Some((&mut link.inbound, &link.outbound)),
            _ => None,
        }
    }

    /// FR-138 P2b (B1) — a worker's delegated side: the orders lane, taken
    /// out once, and the channel's sender its delegated sessions speak up.
    /// `None` for every process that is not a worker.
    pub fn worker_side(
        &mut self,
    ) -> Option<(
        Option<tokio::sync::mpsc::Receiver<WorkerOrder>>,
        tokio::sync::mpsc::Sender<ClientMsg>,
    )> {
        match self {
            Delegation::Worker(link) => Some((link.orders.take(), link.outbound.clone())),
            _ => None,
        }
    }
}

/// May this server message be handed to the GUI worker?
///
/// A **whitelist**: five variants in, everything else stays with the daemon.
///
/// ⚠️ The catch-all is deliberate, and it was not the first design. Listing
/// every variant would make the compiler force a decision on each new one —
/// the `RpcCap::wire()` pattern — but `ServerMsg` has ~25 variants of which
/// only these five are remote-desktop, and the rest are tunnel, SSH, RPC,
/// config and forwarding. An exhaustive arm would be a 25-line list that
/// conflicts with every parallel branch adding a variant, to guard a default
/// that is already the safe one: a new variant NOT being delegated is a
/// feature gap someone notices, while a new variant being delegated by
/// accident would hand device authority to an unprivileged process. The
/// catch-all fails in the right direction, so the test below locks the intent
/// instead of the compiler.
///
/// ⚠️ `Terminate` and `Ice` are shared with the TUNNEL subsystem, which the
/// daemon serves itself. They are delegable only because the tunnel arms carry
/// their own `Tunnel*` variants — if that ever stops being true, this
/// whitelist starts routing tunnel signalling into a GUI worker.
pub fn delegable_inbound(msg: &ServerMsg) -> bool {
    matches!(
        msg,
        ServerMsg::SessionCreated { .. }
            | ServerMsg::SdpOffer { .. }
            | ServerMsg::SdpAnswer { .. }
            | ServerMsg::Ice { .. }
            | ServerMsg::Terminate { .. }
    )
}

/// May this client message come FROM the GUI worker and go up the control WS?
///
/// The mirror of [`delegable_inbound`], and the more security-relevant of the
/// two: the daemon's WS is the device's authenticated identity, so anything the
/// worker can put on it, the worker says **as the device**. An unprivileged
/// process must not be able to emit `SshActivity` (forging the device's own
/// account of itself), `ConfigStatus` (lying about what it applied),
/// `RpcResult`, or a `TunnelOpen`.
///
/// ⚠️ Consent is deliberately absent: FR-27 put the decision in the daemon
/// (`consent::strictest_of`, the local floor) and the prompt on the companion
/// surface, so a worker emitting a verdict would be answering a question it was
/// never asked.
///
/// FR-85 P1e-mac — one message passes WITHOUT being here:
/// `RecordingActivity`, and only for a session the daemon handed over with
/// `RECORD` ([`DelegateHost::relay_upstream`]). This whitelist stays pure, so
/// it still refuses it.
pub fn delegable_outbound(msg: &ClientMsg) -> bool {
    matches!(
        msg,
        ClientMsg::SdpAnswer { .. }
            | ClientMsg::Ice { .. }
            | ClientMsg::SessionStats { .. }
            | ClientMsg::Terminate { .. }
    )
}

/// FR-92 — one deny from any org is enough; an org that never said anything
/// (an older server) does not deny.
fn strictest_keep_busy(policies: &std::collections::BTreeMap<String, bool>) -> bool {
    policies.values().any(|d| *d)
}

/// FR-43 P3b — the session a delegable server message is about, as hex.
fn server_session_of(msg: &ServerMsg) -> Option<String> {
    match msg {
        ServerMsg::SessionCreated { session_id, .. }
        | ServerMsg::SdpOffer { session_id, .. }
        | ServerMsg::SdpAnswer { session_id, .. }
        | ServerMsg::Ice { session_id, .. }
        | ServerMsg::Terminate { session_id, .. } => Some(session_id.to_hex()),
        _ => None,
    }
}

/// FR-43 P3b — the session a worker reply is about, as hex.
fn client_session_of(msg: &ClientMsg) -> Option<String> {
    match msg {
        ClientMsg::SdpAnswer { session_id, .. }
        | ClientMsg::Ice { session_id, .. }
        | ClientMsg::Terminate { session_id, .. }
        | ClientMsg::RecordingActivity { session_id, .. } => Some(session_id.to_hex()),
        ClientMsg::SessionStats { session_id, .. } => Some(session_id.clone()),
        _ => None,
    }
}

/// FR-43 P3b — the org that handed `session` over (`Some(None)` = the
/// primary), or `None` when no org did.
fn owner_of(
    held: &std::collections::VecDeque<(String, Option<String>)>,
    session: &str,
) -> Option<Option<String>> {
    held.iter()
        .find(|(s, _)| s == session)
        .map(|(_, org)| org.clone())
}

/// FR-43 P3b — note that `org` handed `session` over. Once: a second note for
/// the same session changes nothing. Oldest out past [`SESSION_ORGS_KEPT`].
fn note_session(
    held: &mut std::collections::VecDeque<(String, Option<String>)>,
    session: String,
    org: Option<&str>,
) {
    if held.iter().any(|(s, _)| *s == session) {
        return;
    }
    held.push_back((session, org.map(str::to_string)));
    while held.len() > SESSION_ORGS_KEPT {
        held.pop_front();
    }
}

/// #4543 — the params a one-row Mac's daemon resolved for a session while no
/// worker was attached, held for that session's offer ([`Inner::held_params`]).
struct HeldParams {
    /// The session, as hex.
    session: String,
    /// The org that asked ([`org_key`]: `None` = the primary).
    org: Option<String>,
    /// The account the session was asked under: the one the supervisor had
    /// started a worker for at the request, else the first it starts after it
    /// ([`DelegateHost::started_for`]). `None` until then.
    account: Option<u32>,
    params: Box<SessionParams>,
}

/// #1882 — where a [`DelegateHost`] reads the overlay footprint it pushes to an
/// attached worker: the overlay's v4 blocks as `(network, prefix length)`.
pub type FootprintSource = fn() -> Vec<(std::net::Ipv4Addr, u8)>;

/// The daemon's end of the delegation channel.
#[derive(Clone, Default)]
pub struct DelegateHost {
    inner: Arc<Inner>,
}

#[derive(Default)]
struct Inner {
    /// The secret the currently-spawned worker was given. `None` means nobody
    /// may attach — the default, and the disabled state.
    secret: Mutex<Option<String>>,
    attached: AtomicBool,
    /// The socket path currently bound, so [`DelegateHost::revoke`] can unlink
    /// it. `None` = not listening.
    listening: Mutex<Option<std::path::PathBuf>>,
    /// #3864 — the account the worker was started for ([`DelegateHost::open_for`]),
    /// whose person socket its relay asks. `None` once revoked.
    worker_uid: Mutex<Option<u32>>,
    /// The attached worker's capabilities, when it has sent them.
    ///
    /// Cleared when the channel closes — a row that keeps claiming a capture
    /// target which has gone hands the next session a black screen, which is
    /// the bug P2b existed to fix.
    worker_caps: Mutex<Option<AgentCaps>>,
    /// Where a worker's replies go: the primary's control WS outbound queue.
    ///
    /// Re-set on every WS (re)connect, because the sender belongs to the
    /// connection and not to the daemon. `None` = no live WS, and a worker
    /// reply is then dropped with a log line rather than queued for a socket
    /// that may never come back.
    outbound: Mutex<Option<tokio::sync::mpsc::Sender<ClientMsg>>>,
    /// FR-43 P3b — the same, for each secondary org by its label. Only a
    /// one-row Mac's daemon gives a secondary the host, so everywhere else
    /// this stays empty.
    org_outbounds: Mutex<std::collections::HashMap<String, tokio::sync::mpsc::Sender<ClientMsg>>>,
    /// FR-43 P3b — which org handed each session to a worker (`None` = the
    /// primary), so its replies go back on that org's WS and no other org can
    /// reach into it. Written where a session's params cross
    /// ([`DelegateHost::send_params`], or with its offer when they were held:
    /// #4543, [`DelegateHost::send_to_worker`]). Kept across a transient detach, since
    /// the worker re-attaches with its sessions live and a session's org does
    /// not change with the process serving it; forgotten on
    /// [`DelegateHost::revoke`], like [`Inner::record_sessions`], because the
    /// next worker is a new one. Bounded ([`SESSION_ORGS_KEPT`]), oldest out.
    sessions: Mutex<std::collections::VecDeque<(String, Option<String>)>>,
    /// FR-43 P3b — this is a one-row Mac's daemon ([`one_row_daemon`]). Set
    /// once at start.
    one_row: AtomicBool,
    /// FR-43 P3b — the person's floor, as the worker last said it. Kept when
    /// the worker leaves: it can only tighten, and a worker coming back must
    /// not find a window in which the person's "ask me" lapsed. The next
    /// worker's frame replaces it.
    person_floor: Mutex<Option<PersonFloor>>,
    /// #3992 — wakes every connection that holds this host when a word the
    /// worker says changes what the device announces ([`DelegateHost::news`]).
    /// Built as [`crate::encode::caps::news`]'s is, and it lives as long as the
    /// host: no connection sees it closed while the host lives.
    news: std::sync::OnceLock<tokio::sync::watch::Sender<u64>>,
    /// The queue toward the attached worker. Set while a worker is attached,
    /// `None` otherwise — so "is anyone there?" and "where do I send it?" are
    /// one question with one answer, and cannot disagree.
    to_worker: Mutex<Option<tokio::sync::mpsc::Sender<DelegateFrame>>>,
    /// FR-85 P1e-mac — the sessions handed to the worker with `RECORD` in
    /// their grant: the only ones whose `RecordingActivity` it may put on the
    /// control WS. Bounded ([`RECORD_SESSIONS_KEPT`]) and never pruned on
    /// `Terminate`, because a recording outlives its session by the re-attach
    /// grace and its last claims come after.
    record_sessions: Mutex<std::collections::VecDeque<String>>,
    /// FR-92 — every org's last keep-busy policy (tenant hex → denied), as
    /// this daemon's control WS loops received it. On a supervised Mac the
    /// WORKER runs keep busy, and hears no org itself — so the daemon is the
    /// one place that hears every org, and it hands the worker the strictest
    /// ([`DelegateHost::note_keep_busy_policy`]). Off one row only the
    /// primary's loop holds the host and notes its policy; FR-43 P3b gives
    /// every org's loop the host, so there every org's is noted.
    keep_busy: Mutex<std::collections::BTreeMap<String, bool>>,
    /// #1882 — where the frame loop reads the overlay footprint it pushes to
    /// an attached worker ([`DelegateFrame::OverlayFootprint`]). Set by the
    /// daemon to `tunnel_core::overlay_footprint::v4_nets`; unset (every test
    /// host) pushes nothing, so the frame-by-frame tests never meet the frame.
    footprint: Mutex<Option<FootprintSource>>,
    /// FR-92 — the keep-busy questions put to the worker and not yet answered
    /// ([`DelegateHost::ask_worker_keep_busy`]), by id. Emptied when the
    /// channel closes, so a caller is never left waiting on a worker that has
    /// gone.
    keep_busy_asks: Mutex<
        std::collections::HashMap<
            u64,
            tokio::sync::oneshot::Sender<tunnel_core::localapi::KeepBusyInfo>,
        >,
    >,
    next_keep_busy_ask: std::sync::atomic::AtomicU64,
    /// FR-43 P3a — where a worker's log lines go: the daemon's uploader for
    /// them, on its own enrollment. `None` (the default, and every Mac not on
    /// `macos_one_row`) drops them: such a worker uploads its own.
    worker_logs: Mutex<Option<tokio::sync::mpsc::Sender<crate::logs_upload::LogLine>>>,
    /// FR-138 P2b — the attached worker's words ([`KEEP_DELEGATED`]), from its
    /// caps frame. Cleared with the channel, as its caps are.
    worker_features: Mutex<Vec<String>>,
    /// FR-138 P2b — the sessions whose params crossed `keepable`: the gate
    /// makes a record for one when its offer crosses. Bounded
    /// ([`SESSION_ORGS_KEPT`]), oldest out.
    keepable: Mutex<std::collections::VecDeque<String>>,
    /// #4543 — on a one-row Mac's daemon, the params of each session asked
    /// while no worker was attached ([`DelegateHost::hold`]). They cross at
    /// the session's offer, first, to a worker of the account it was asked
    /// under ([`DelegateHost::send_to_worker`]). Dropped when the root serves
    /// that offer or the session ends ([`DelegateHost::served_here`]), when a
    /// worker of another account is started ([`DelegateHost::started_for`]),
    /// and on [`DelegateHost::revoke`]. Bounded ([`HELD_PARAMS_KEPT`]), oldest
    /// out.
    held_params: Mutex<std::collections::VecDeque<HeldParams>>,
    /// FR-138 P2b — where a worker's reply about a session the daemon keeps a
    /// record of goes: that record's link, in its org loop's table, which
    /// forwards it while attached and keeps what the server must hear while
    /// kept. Cleared with the channel.
    bindings: Mutex<std::collections::HashMap<String, tokio::sync::mpsc::Sender<ClientMsg>>>,
    /// FR-138 P2b (A9) — bumped each time a channel ends: a record made under
    /// an older one belongs to a worker that is gone, with its peers.
    generation: std::sync::atomic::AtomicU64,
    /// FR-149 P1 — the panel questions put to the worker and not yet told
    /// ([`DelegateHost::ask_panel`]), by id. Emptied when the channel ends,
    /// which ends each wait at once.
    panel_asks: Mutex<
        std::collections::HashMap<
            String,
            tokio::sync::oneshot::Sender<crate::indicator::session_panel::PanelState>,
        >,
    >,
    /// FR-149 P1 — the questions the worker said `shown` for within their
    /// wait: what [`DelegateHost::hide_panel`] takes down, and what the
    /// channel's end sends to the app (D4).
    on_panel: Mutex<std::collections::HashSet<String>>,
    /// FR-149 P1 — the broker whose markers the channel's end rewrites for the
    /// app (D4). Set on a one-row Mac's root daemon.
    consent: Mutex<Option<crate::consent::ConsentBroker>>,
    /// FR-149 P1 — how many times a question moved to the person's app
    /// started the app ([`DelegateHost::start_the_app`]).
    app_starts: std::sync::atomic::AtomicUsize,
    /// FR-157 P1 — the daemon's switches, which the screen-worker word reads
    /// ([`DelegateHost::set_word_config`]). Set once at start; the default,
    /// every switch off, reads `unsupervised`.
    word_config: Mutex<crate::macos_supervisor::WordConfig>,
    /// FR-157 P1 — the supervisor's last decision
    /// ([`DelegateHost::note_supervisor`]). `None` until its first, and on
    /// every daemon whose supervisor does not run.
    supervisor_last: Mutex<Option<crate::macos_supervisor::Action>>,
}

/// `chown` a path to `uid`, keeping its existing group.
#[cfg(unix)]
fn chown_to(path: &std::path::Path, uid: u32) -> std::io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let c = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| std::io::Error::other("path contains a NUL"))?;
    // SAFETY: `c` is a valid NUL-terminated path for the duration of the call;
    // `-1` for gid means "leave the group unchanged", which is the documented
    // contract of chown(2).
    let rc = unsafe { libc::chown(c.as_ptr(), uid, u32::MAX) };
    if rc == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

impl DelegateHost {
    pub fn new() -> Self {
        Self::default()
    }

    /// #1882 — read the overlay footprint pushed to an attached worker from
    /// `source`. The daemon passes `tunnel_core::overlay_footprint::v4_nets`;
    /// without a source nothing is pushed.
    pub fn set_overlay_footprint(&self, source: FootprintSource) {
        *self.inner.footprint.lock().expect("footprint mutex") = Some(source);
    }

    /// FR-43 P3a — upload an attached worker's log lines through `sink`.
    pub fn set_worker_log_sink(
        &self,
        sink: tokio::sync::mpsc::Sender<crate::logs_upload::LogLine>,
    ) {
        *self.inner.worker_logs.lock().expect("worker_logs mutex") = Some(sink);
    }

    /// FR-43 P3a — a worker's log lines, marked as its own, into the sink. A
    /// full sink drops the rest of the frame: the lines are on the Mac's disk
    /// either way, and waiting here would stall the session frames behind them.
    fn worker_logs(&self, lines: Vec<crate::logs_upload::LogLine>) {
        let Some(sink) = self
            .inner
            .worker_logs
            .lock()
            .expect("worker_logs mutex")
            .clone()
        else {
            return;
        };
        for mut line in lines.into_iter().take(WORKER_LOG_LINES_PER_FRAME) {
            mark_worker_line(&mut line);
            if sink.try_send(line).is_err() {
                tracing::debug!("delegation: the worker's log queue is full; dropped the rest");
                return;
            }
        }
    }

    /// The footprint frame to push to the worker, if the source holds blocks
    /// that `sent` (what this connection was last told) does not.
    fn footprint_update(&self, sent: &mut Vec<(std::net::Ipv4Addr, u8)>) -> Option<DelegateFrame> {
        let source = (*self.inner.footprint.lock().expect("footprint mutex"))?;
        let now = source();
        if now.is_empty() || now == *sent {
            return None;
        }
        sent.clone_from(&now);
        Some(DelegateFrame::OverlayFootprint { v4_nets: now })
    }

    /// Open (or re-open) the delegation socket for `uid` and mint the secret
    /// that authorises a worker on it. Returns the secret to hand the child.
    ///
    /// Two independent gates, and both are needed:
    ///
    /// - **the socket** is `0600` owned by `uid`, in a `0711` directory, so no
    ///   other unprivileged user can even open it;
    /// - **the secret** is what stops any OTHER process of that same uid — the
    ///   worker is an ordinary user process, and so is an attacker's.
    ///
    /// Errors are logged and swallowed: a daemon that cannot open this socket
    /// still supervises a worker that serves its own sessions, which is P1
    /// behaviour and fine. Refusing to spawn would trade a missing feature for
    /// a missing remote-desktop half.
    #[cfg(unix)]
    pub fn open_for(&self, uid: u32) -> String {
        let secret = self.mint();
        self.started_for(uid);
        if let Err(e) = self.listen(uid) {
            tracing::warn!(uid, error = %e, "delegation: could not open the worker socket");
        }
        secret
    }

    /// The supervisor starts a worker for `uid`: noted as the account its
    /// relay asks (#3864). #4543 — and a session held for an offer
    /// ([`Self::hold`]) that was asked before any worker was started is now
    /// that account's, while one asked under another account is dropped: its
    /// offer is the root's. Run at every start, because a worker that ended by
    /// itself is followed by the next one with no revoke between, and the next
    /// may be another account's.
    #[cfg_attr(not(unix), allow(dead_code))]
    fn started_for(&self, uid: u32) {
        // Set first, and let go: `hold` reads it under the store's lock, so a
        // session held at the same moment is bound to `uid` or bound below.
        *self.inner.worker_uid.lock().expect("worker uid mutex") = Some(uid);
        let mut held = self.inner.held_params.lock().expect("held params mutex");
        held.retain_mut(|h| match h.account {
            None => {
                h.account = Some(uid);
                true
            }
            Some(account) if account == uid => true,
            Some(account) => {
                tracing::info!(
                    session = %h.session,
                    asked_under = account,
                    started = uid,
                    "delegation: a worker of another account was started; a session held for its \
                     offer is the root daemon's (#4543)"
                );
                false
            }
        });
    }

    /// Bind the per-uid socket and serve attaches on it until [`revoke`].
    #[cfg(unix)]
    fn listen(&self, uid: u32) -> std::io::Result<()> {
        self.listen_in(std::path::Path::new(DELEGATE_DIR), uid)
    }

    /// [`listen`] with the directory injected, so the permission bits — which
    /// are one of the two authorisation gates, not decoration — can be
    /// asserted by a test that is not root and cannot write to `/var/run`.
    #[cfg(unix)]
    fn listen_in(&self, dir: &std::path::Path, uid: u32) -> std::io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        std::fs::create_dir_all(dir)?;
        // 0711: a worker must TRAVERSE to reach its socket, but nothing needs
        // to enumerate the directory, and not listing it means one user cannot
        // even learn that another has a worker.
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o711))?;

        let path = dir.join(format!("{uid}.sock"));
        // A stale socket from a previous daemon would make bind() fail with
        // EADDRINUSE; nothing else may live at this path.
        let _ = std::fs::remove_file(&path);
        let listener = UnixListener::bind(&path)?;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))?;
        // chown AFTER chmod: the window between them is 0600 root-owned, which
        // is closed, whereas the reverse order would briefly leave a uid-owned
        // socket at the default mode.
        chown_to(&path, uid)?;

        *self.inner.listening.lock().expect("listen mutex") = Some(path.clone());
        let host = self.clone();
        tokio::spawn(async move {
            tracing::info!(uid, path = %path.display(), "delegation: listening for the worker");
            loop {
                match listener.accept().await {
                    Ok((stream, _)) => {
                        let host = host.clone();
                        tokio::spawn(async move { host.serve_stream(stream).await });
                    }
                    Err(e) => {
                        tracing::warn!(error = %e, "delegation: accept failed; stopping listener");
                        return;
                    }
                }
            }
        });
        Ok(())
    }

    /// Read the attach line off a fresh connection, then serve it.
    #[cfg(unix)]
    async fn serve_stream(&self, stream: UnixStream) {
        let (rd, wr) = tokio::io::split(stream);
        let Some((offered, rd)) = read_attach(rd).await else {
            return;
        };
        self.serve(&offered, Box::new(rd), Box::new(wr)).await;
    }

    /// Mint a fresh secret, replacing any previous one.
    ///
    /// Synchronous on purpose: the critical section is one `Option<String>`
    /// swap, and an async lock would force every caller to be async —
    /// including `stop_worker`, which is deliberately blocking because it
    /// waits out a SIGTERM grace period.
    #[cfg_attr(not(unix), allow(dead_code))]
    pub(crate) fn mint(&self) -> String {
        use rand::RngCore;
        let mut raw = [0u8; SECRET_BYTES];
        rand::rng().fill_bytes(&mut raw);
        let secret = raw.iter().map(|b| format!("{b:02x}")).collect::<String>();
        *self.inner.secret.lock().expect("secret mutex") = Some(secret.clone());
        secret
    }

    /// Point the channel at the current control WS's outbound queue, for the
    /// org `org` ([`org_key`]: `None` = the primary).
    ///
    /// Called on every (re)connect. Until it is, a worker's replies are dropped
    /// — which is correct: there is no session without a WS, so a reply that
    /// arrives without one belongs to a session the server has already
    /// forgotten.
    pub fn set_outbound(&self, org: Option<&str>, tx: tokio::sync::mpsc::Sender<ClientMsg>) {
        match org {
            None => *self.inner.outbound.lock().expect("outbound mutex") = Some(tx),
            Some(label) => {
                self.inner
                    .org_outbounds
                    .lock()
                    .expect("org outbounds mutex")
                    .insert(label.to_string(), tx);
            }
        }
    }

    /// FR-43 P3b — this is a one-row Mac's daemon ([`one_row_daemon`]).
    ///
    /// #3864 — its consent questions reach its person's app only through this
    /// host's worker, so the companion's verdict asks this host about that
    /// road ([`crate::consent_relay::register`]). Not from a test, whose hosts
    /// must not stand for the process.
    pub fn set_one_row(&self) {
        self.inner.one_row.store(true, Ordering::Release);
        #[cfg(not(test))]
        crate::consent_relay::register(self);
    }

    fn one_row(&self) -> bool {
        self.inner.one_row.load(Ordering::Acquire)
    }

    /// FR-149 P1 — whether this is a one-row Mac's root daemon, the one
    /// daemon whose questions the session panel can show.
    pub fn is_one_row(&self) -> bool {
        self.one_row()
    }

    /// FR-149 P1 — the broker whose questions this host's worker shows: a
    /// question on its panel when the channel ends is marked for the app, by
    /// that broker's rewrite (D4).
    pub fn set_consent_broker(&self, broker: crate::consent::ConsentBroker) {
        *self.inner.consent.lock().expect("consent mutex") = Some(broker);
    }

    /// FR-149 P1 — whether the attached worker shows this daemon's questions
    /// on its panel: it said [`crate::indicator::session_panel::CONSENT_PANEL`],
    /// matched by equality, on the channel it holds now.
    pub fn says_consent_panel(&self) -> bool {
        self.inner
            .worker_features
            .lock()
            .expect("worker features mutex")
            .iter()
            .any(|w| w == crate::indicator::session_panel::CONSENT_PANEL)
    }

    /// FR-149 P1 — ask the attached worker to show question `id` on its
    /// panel, as [`Self::ask_worker_keep_busy`] asks: `NoAnswer` with no
    /// worker, a full queue, a channel that ends under the question, or no
    /// word within `wait`. A `shown` that comes after the wait is taken down
    /// ([`Self::panel_told`]), so a panel this daemon did not count never
    /// stays up.
    pub async fn ask_panel(
        &self,
        id: &str,
        question: crate::indicator::session_panel::PanelQuestion,
        wait: std::time::Duration,
    ) -> crate::indicator::session_panel::Asked {
        use crate::indicator::session_panel::{Asked, PanelState};
        let Some(tx) = self
            .inner
            .to_worker
            .lock()
            .expect("to_worker mutex")
            .clone()
        else {
            return Asked::NoAnswer;
        };
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel();
        self.inner
            .panel_asks
            .lock()
            .expect("panel_asks mutex")
            .insert(id.to_string(), answer_tx);
        let frame = DelegateFrame::PanelAsk {
            id: id.to_string(),
            question,
        };
        let asked = if tx.try_send(frame).is_ok() {
            match tokio::time::timeout(wait, answer_rx).await {
                Ok(Ok(state)) => Asked::Told(state),
                _ => Asked::NoAnswer,
            }
        } else {
            Asked::NoAnswer
        };
        self.inner
            .panel_asks
            .lock()
            .expect("panel_asks mutex")
            .remove(id);
        // A `shown` told just as the wait ran out was counted on the panel
        // (`panel_told`) and never by this question: it comes down.
        if !matches!(asked, Asked::Told(PanelState::Shown)) && self.off_the_panel(id) {
            let _ = tx.try_send(DelegateFrame::PanelHide { id: id.to_string() });
        }
        asked
    }

    /// FR-149 P1 — the worker's word on question `id`. Counted only while the
    /// question is asked; a late or unasked `shown` gets a `PanelHide`. An
    /// unasked `not_up` is the worker saying that its panel no longer shows
    /// the question ([`Self::panel_let_go`]).
    fn panel_told(&self, id: String, state: crate::indicator::session_panel::PanelState) {
        use crate::indicator::session_panel::PanelState;
        let waiting = self
            .inner
            .panel_asks
            .lock()
            .expect("panel_asks mutex")
            .remove(&id);
        let shown = state == PanelState::Shown;
        let not_up = match &state {
            PanelState::NotUp { why } => Some(why.clone()),
            _ => None,
        };
        if shown {
            self.inner
                .on_panel
                .lock()
                .expect("on_panel mutex")
                .insert(id.clone());
        }
        let counted = waiting.is_some_and(|tx| tx.send(state).is_ok());
        if !counted {
            if shown && self.off_the_panel(&id) {
                tracing::info!(
                    %id,
                    "consent panel: the screen worker showed a question after its wait; taking it \
                     down (FR-149)"
                );
                self.send_panel_hide(&id);
            } else if let Some(why) = not_up {
                self.panel_let_go(&id, &why);
            } else {
                tracing::debug!(%id, "delegation: a panel answer nobody is waiting for");
            }
        }
    }

    /// FR-149 P1 — the worker says, unasked, that its panel no longer shows
    /// question `id` (a click the root half refused: the panel took it down
    /// before the answer was relayed). While this daemon's broker asks `id`
    /// and `id` is on the panel's books, the question moves to the person's
    /// app as D4 moves one whose channel ended ([`Self::to_the_app`]), and
    /// leaves the books. Anything else is dropped. The word routes the
    /// question and never decides, ends or extends it, and it is never put
    /// back on the panel: the refusal may mean the question ended, was
    /// answered elsewhere or the seat moved, which the broker knows.
    fn panel_let_go(&self, id: &str, why: &str) {
        let broker = self.inner.consent.lock().expect("consent mutex").clone();
        if !broker.is_some_and(|b| b.is_asking(id)) {
            tracing::debug!(%id, %why, "delegation: the panel let go of a question nobody asks");
            return;
        }
        if !self.off_the_panel(id) {
            tracing::debug!(%id, %why, "delegation: the panel let go of a question it did not show");
            return;
        }
        let moved = self.to_the_app(id);
        tracing::info!(
            %id,
            %why,
            moved,
            "consent panel: the screen worker's panel no longer shows the question; it goes to \
             the person's app for the rest of its window (FR-149)"
        );
    }

    /// FR-149 P1 — question `id` moves to the person's app for the rest of
    /// its window: its marker says `companion`, its deadline kept, by the
    /// broker's rewrite while it is asked (#4000's rewrite for a
    /// notification), and the app is started ([`Self::start_the_app`]).
    /// Whether the marker moved: `false` for a question that ended, or that
    /// has no marker yet (its caller writes it, and reads the panel's books
    /// after: `session_panel::write_marker`).
    pub fn to_the_app(&self, id: &str) -> bool {
        let broker = self.inner.consent.lock().expect("consent mutex").clone();
        let moved = match broker.map(|b| b.to_the_companion_while_asking(id)) {
            Some(Ok(moved)) => moved,
            Some(Err(e)) => {
                tracing::warn!(%id, %e, "consent panel: could not mark the question for the app");
                false
            }
            None => false,
        };
        if moved {
            self.start_the_app();
        }
        moved
    }

    /// FR-149 P1 — the person's app, started for a question moved to it, by
    /// the start a question whose surface is the app makes from the outset
    /// (`companion::start_for_prompt`, the remote-control prompt's): on a
    /// task of its own, best-effort, with no lock held. A test counts it and
    /// starts nothing: a test never starts the real app.
    fn start_the_app(&self) {
        self.inner.app_starts.fetch_add(1, Ordering::AcqRel);
        // The start is detached: nobody reads its verdict, as the question's
        // own window ends it either way.
        #[cfg(not(test))]
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async {
                drop(crate::companion::start_for_prompt().await);
            });
        }
    }

    /// FR-149 P1 — how many times a moved question started the app.
    #[cfg(test)]
    pub(crate) fn app_starts(&self) -> usize {
        self.inner.app_starts.load(Ordering::Acquire)
    }

    /// Whether `id` was on the session panel, which it leaves now.
    fn off_the_panel(&self, id: &str) -> bool {
        self.inner
            .on_panel
            .lock()
            .expect("on_panel mutex")
            .remove(id)
    }

    fn send_panel_hide(&self, id: &str) {
        let tx = self
            .inner
            .to_worker
            .lock()
            .expect("to_worker mutex")
            .clone();
        if let Some(tx) = tx {
            let _ = tx.try_send(DelegateFrame::PanelHide { id: id.to_string() });
        }
    }

    /// FR-149 P1 — question `id` ended (answered, out of time, withdrawn): the
    /// worker takes it down when it is on the session panel.
    pub fn hide_panel(&self, id: &str) {
        if self.off_the_panel(id) {
            self.send_panel_hide(id);
        }
    }

    /// FR-149 P1 — whether question `id` is on the session panel now.
    pub fn on_the_panel(&self, id: &str) -> bool {
        self.inner
            .on_panel
            .lock()
            .expect("on_panel mutex")
            .contains(id)
    }

    /// FR-149 P1 — whether any of this daemon's questions is on the session
    /// panel now: the root daemon's own panel then takes none (at most one
    /// panel on the screen).
    pub fn panel_shows_one(&self) -> bool {
        !self
            .inner
            .on_panel
            .lock()
            .expect("on_panel mutex")
            .is_empty()
    }

    /// FR-149 P1, D4 — the channel ended: each question that was on the
    /// session panel moves to the person's app for the rest of its window
    /// ([`Self::to_the_app`]: the broker's rewrite of its marker while it is
    /// asked, #4000's rewrite for a notification, and the app started). An
    /// answer stays bound to its id, and once the prompt's look has decided a
    /// question, a later one is refused.
    fn panel_channel_ended(&self) {
        let shown: Vec<String> = self
            .inner
            .on_panel
            .lock()
            .expect("on_panel mutex")
            .drain()
            .collect();
        for id in shown {
            let moved = self.to_the_app(&id);
            tracing::info!(
                %id,
                moved,
                "consent panel: the channel to the screen worker ended while its panel showed a \
                 question; the question goes to the person's app for the rest of its window \
                 (FR-149 D4)"
            );
        }
    }

    /// FR-43 P3b — the person's floor, for a session's `Request` arm to fold
    /// into the daemon's own ([`PersonFloor::consent`],
    /// [`PersonFloor::session_policy`]). `None` until a worker has said it,
    /// and always `None` on a daemon that is not one row's, so the root's
    /// values stand there exactly as before.
    pub fn person_floor(&self) -> Option<PersonFloor> {
        if !self.one_row() {
            return None;
        }
        *self.inner.person_floor.lock().expect("person floor mutex")
    }

    /// #3992 — wakes when a word the worker says changes what this device
    /// announces: its caps held ([`DelegateFrame::WorkerCaps`]), the person's
    /// floor kept ([`Self::person_floor`]), or its caps cleared with its
    /// channel. FR-157 P1 — and when the screen-worker word moves
    /// ([`Self::gui_worker_word`]): the channel's attach and its end, and each
    /// new decision of the supervisor ([`Self::note_supervisor`]). A
    /// connection that holds this host subscribes BEFORE it reads the words
    /// its hello carries, so a word said in between wakes it, and its
    /// heartbeat announces the word at once rather than within its 30 s.
    pub fn news(&self) -> tokio::sync::watch::Receiver<u64> {
        self.news_sender().subscribe()
    }

    fn news_sender(&self) -> &tokio::sync::watch::Sender<u64> {
        self.inner
            .news
            .get_or_init(|| tokio::sync::watch::channel(0).0)
    }

    /// #3992 — what the device announces of its worker changed. Called once
    /// the change is stored, so whoever wakes reads it.
    fn words_moved(&self) {
        self.news_sender().send_modify(|n| *n = n.wrapping_add(1));
    }

    fn note_person_floor(&self, floor: PersonFloor) {
        if !self.one_row() {
            tracing::debug!(
                "delegation: a person's floor on a daemon that is not one row's; ignoring"
            );
            return;
        }
        tracing::info!(
            auto_grant_session = floor.auto_grant_session,
            session_policy = ?floor.session_policy,
            "delegation: the person's consent floor received"
        );
        *self.inner.person_floor.lock().expect("person floor mutex") = Some(floor);
        // #3992 — kept: every connection that holds this host announces it now.
        self.words_moved();
    }

    /// Hand a server message to the attached worker, for the org `org`
    /// ([`org_key`]: `None` = the primary).
    ///
    /// Returns `false` when there is no worker, which is the caller's signal to
    /// serve it locally exactly as before. ⚠️ It does NOT check
    /// [`delegable_inbound`] — that decision belongs at the call site, where
    /// the alternative (handling it locally) is visible.
    ///
    /// FR-43 P3b — a message about a session crosses only for the org that
    /// handed that session over, and on a one-row Mac only once its params did
    /// ([`Self::send_params`]): a session crosses on its own org's consent and
    /// no other. The primary off one row keeps P2's rule, where a session no
    /// org has handed over still crosses.
    ///
    /// #4543 — on one row, a session asked while no worker was attached
    /// crosses at its offer: its held params first ([`Self::hold`]), then the
    /// offer, both or neither, for the org that asked and to a worker of the
    /// account it was asked under ([`Self::take_held`]).
    pub fn send_to_worker(&self, org: Option<&str>, msg: &ServerMsg) -> bool {
        let tx = self
            .inner
            .to_worker
            .lock()
            .expect("to_worker mutex")
            .clone();
        let Some(tx) = tx else { return false };
        if let Some(session) = server_session_of(msg) {
            let held = self.inner.sessions.lock().expect("sessions mutex");
            match owner_of(&held, &session) {
                Some(owner) if owner.as_deref() != org => {
                    tracing::warn!(
                        %session,
                        org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
                        kind = server_msg_kind(msg),
                        "delegation: a session another org handed over; not crossing"
                    );
                    return false;
                }
                Some(_) => {}
                None if org.is_some() || self.one_row() => {
                    if matches!(msg, ServerMsg::SdpOffer { .. })
                        && let Some(params) = self.take_held(org, &session)
                    {
                        return self.cross_held(held, &tx, org, session, params, msg);
                    }
                    tracing::debug!(
                        %session,
                        kind = server_msg_kind(msg),
                        "delegation: a session whose params never crossed; served here"
                    );
                    return false;
                }
                None => {}
            }
        }
        tx.try_send(DelegateFrame::ToWorker {
            msg: Box::new(msg.clone()),
        })
        .is_ok()
    }

    /// FR-43 P3b — the org a worker reply belongs to: the one that handed its
    /// session over. `None` = a session no org handed over (P2's rule, or one
    /// older than [`SESSION_ORGS_KEPT`] crossings); it goes to the primary.
    fn owner_of_reply(&self, msg: &ClientMsg) -> Option<Option<String>> {
        let session = client_session_of(msg)?;
        owner_of(
            &self.inner.sessions.lock().expect("sessions mutex"),
            &session,
        )
    }

    /// FR-92 — one org's keep-busy policy arrived on this daemon's control
    /// WS. The attached worker gets the STRICTEST of every org's (any org's
    /// deny stops keep busy device-wide), as an ordinary
    /// `rc:agent.keep_busy_policy`. The worker files it under its own tenant —
    /// the primary, the one org key its store keeps across restarts — which
    /// is exactly the device-wide answer it needs. No worker attached: it
    /// gets the same frame on attach ([`Self::keep_busy_replay`]).
    pub fn note_keep_busy_policy(&self, tenant: &str, denied: bool) {
        let strictest = {
            let mut m = self.inner.keep_busy.lock().expect("keep_busy mutex");
            m.insert(tenant.to_string(), denied);
            strictest_keep_busy(&m)
        };
        // About no session, so it crosses for any org.
        if self.send_to_worker(None, &ServerMsg::KeepBusyPolicy { denied: strictest }) {
            tracing::info!(
                denied = strictest,
                "delegation: keep-busy policy handed to the GUI worker"
            );
        }
    }

    /// FR-92 — ask the attached worker for its keep-busy state; with `off`,
    /// have it stop first. `None` = nobody to ask: no worker attached, a full
    /// queue, a worker that closed the channel, or no answer within `wait`
    /// (an older worker skips the question). The caller then answers for its
    /// own engine, as it did before the worker could be asked.
    pub async fn ask_worker_keep_busy(
        &self,
        off: bool,
        wait: std::time::Duration,
    ) -> Option<tunnel_core::localapi::KeepBusyInfo> {
        let tx = self
            .inner
            .to_worker
            .lock()
            .expect("to_worker mutex")
            .clone()?;
        let id = self
            .inner
            .next_keep_busy_ask
            .fetch_add(1, Ordering::Relaxed);
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel();
        self.inner
            .keep_busy_asks
            .lock()
            .expect("keep_busy_asks mutex")
            .insert(id, answer_tx);
        let answer = if tx.try_send(DelegateFrame::KeepBusyAsk { id, off }).is_ok() {
            match tokio::time::timeout(wait, answer_rx).await {
                Ok(Ok(info)) => Some(info),
                // No answer in time, or the channel closed under the question.
                _ => None,
            }
        } else {
            None
        };
        // Whatever happened, this question is over: a late answer to it finds
        // no one waiting and is dropped.
        self.inner
            .keep_busy_asks
            .lock()
            .expect("keep_busy_asks mutex")
            .remove(&id);
        answer
    }

    /// The worker's answer to [`Self::ask_worker_keep_busy`]. An `id` nobody
    /// is waiting for (a late answer, or one never asked) is dropped.
    fn keep_busy_told(&self, id: u64, info: tunnel_core::localapi::KeepBusyInfo) {
        let waiting = self
            .inner
            .keep_busy_asks
            .lock()
            .expect("keep_busy_asks mutex")
            .remove(&id);
        match waiting {
            Some(tx) => {
                let _ = tx.send(info);
            }
            None => tracing::debug!(id, "delegation: a keep-busy answer nobody is waiting for"),
        }
    }

    /// The keep-busy frame an attaching worker needs, once any org has said
    /// anything. A policy that arrived while no worker was attached (the
    /// connect-time push always does) would otherwise never reach it.
    fn keep_busy_replay(&self) -> Option<DelegateFrame> {
        let m = self.inner.keep_busy.lock().expect("keep_busy mutex");
        (!m.is_empty()).then(|| DelegateFrame::ToWorker {
            msg: Box::new(ServerMsg::KeepBusyPolicy {
                denied: strictest_keep_busy(&m),
            }),
        })
    }

    /// Hand the worker the parameters the daemon resolved for a session.
    ///
    /// Must reach the worker BEFORE the `SdpOffer` that consumes them. It does,
    /// because both travel the same ordered channel and the daemon resolves
    /// them while handling `Request`, which the server always sends first.
    ///
    /// #4543 — with no worker attached, a one-row Mac's daemon holds them
    /// instead ([`Self::hold`]), and they cross with the session's offer
    /// ([`Self::send_to_worker`]). Either way `false` here: nothing crossed yet.
    pub fn send_params(&self, org: Option<&str>, frame: DelegateFrame) -> bool {
        // FR-85 P1e-mac — remembered HERE, where the grant crosses, so the
        // relay's admission of a worker's `RecordingActivity` cannot drift from
        // what the worker was actually given — and only once it DID cross: a
        // session nobody was attached to receive, or whose params a full queue
        // dropped, is not one any worker can have a recording of.
        let recorded = match &frame {
            DelegateFrame::SessionParams(p)
                if p.permissions
                    .contains(roomler_ai_remote_control::permissions::Permissions::RECORD) =>
            {
                Some(p.session_id.clone())
            }
            _ => None,
        };
        // FR-43 P3b — and the org that handed the session over, by the same
        // rule: noted only once its params crossed.
        let session = match &frame {
            DelegateFrame::SessionParams(p) => Some(p.session_id.clone()),
            _ => None,
        };
        // FR-138 P2b — and whether the daemon will claim it, by the same rule.
        let keepable = match &frame {
            DelegateFrame::SessionParams(p) if p.keepable => Some(p.session_id.clone()),
            _ => None,
        };
        let tx = self
            .inner
            .to_worker
            .lock()
            .expect("to_worker mutex")
            .clone();
        let Some(tx) = tx else {
            self.hold(org, frame);
            return false;
        };
        // Held across the crossing, so no other org's loop can note the same
        // session between the check and the note.
        let mut held = self.inner.sessions.lock().expect("sessions mutex");
        if let Some(session) = &session
            && let Some(owner) = owner_of(&held, session)
            && owner.as_deref() != org
        {
            tracing::warn!(
                %session,
                org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
                "delegation: params for a session another org handed over; not crossing"
            );
            return false;
        }
        if tx.try_send(frame).is_err() {
            return false;
        }
        if let Some(session) = session {
            // #4543 — handed over now: nothing of it stays held.
            self.inner
                .held_params
                .lock()
                .expect("held params mutex")
                .retain(|h| h.session != session);
            note_session(&mut held, session, org);
        }
        drop(held);
        if let Some(session_id) = keepable {
            let mut held = self.inner.keepable.lock().expect("keepable mutex");
            if !held.iter().any(|s| *s == session_id) {
                held.push_back(session_id);
                while held.len() > SESSION_ORGS_KEPT {
                    held.pop_front();
                }
            }
        }
        if let Some(session_id) = recorded {
            self.note_recorded(session_id);
        }
        true
    }

    /// FR-85 P1e-mac — `session` crossed with `RECORD` in its grant: its worker
    /// may report on its recording ([`Self::records_session_of`]).
    fn note_recorded(&self, session: String) {
        let mut held = self
            .inner
            .record_sessions
            .lock()
            .expect("record sessions mutex");
        if !held.iter().any(|s| *s == session) {
            held.push_back(session);
            while held.len() > RECORD_SESSIONS_KEPT {
                held.pop_front();
            }
        }
    }

    /// #4543 — `frame`'s params, kept for its session's offer: a one-row Mac's
    /// daemon with no worker attached at the request (after a reboot before
    /// anyone signed in, across a log-out and log-in, just after a worker
    /// ended). They cross with that offer when a worker of the account the
    /// session was asked under is attached then ([`Self::send_to_worker`]).
    /// Never `keepable`: the worker that will serve the session said nothing
    /// at the request, and the daemon claims no such session (FR-138 P2b). A
    /// session already handed over, or held for another org, is not held. Off
    /// one row nothing is held, as before.
    fn hold(&self, org: Option<&str>, frame: DelegateFrame) {
        if !self.one_row() {
            return;
        }
        let DelegateFrame::SessionParams(mut params) = frame else {
            return;
        };
        params.keepable = false;
        let session = params.session_id.clone();
        // Held across, as `send_params` holds it: no other org's loop notes
        // the session between this check and the hold.
        let noted = self.inner.sessions.lock().expect("sessions mutex");
        if let Some(owner) = owner_of(&noted, &session) {
            if owner.as_deref() != org {
                tracing::warn!(
                    %session,
                    org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
                    "delegation: params for a session another org handed over; not held"
                );
            }
            return;
        }
        let mut held = self.inner.held_params.lock().expect("held params mutex");
        if let Some(at) = held.iter().position(|h| h.session == session) {
            if held[at].org.as_deref() != org {
                tracing::warn!(
                    %session,
                    org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
                    "delegation: params for a session another org asked for; not held (#4543)"
                );
                return;
            }
            // Asked again by the same org: its newest params stand.
            held.remove(at);
        }
        // Read under the store's lock: a worker started at this moment binds
        // this session after it is held, or is the account read here
        // ([`Self::started_for`]).
        let account = *self.inner.worker_uid.lock().expect("worker uid mutex");
        held.push_back(HeldParams {
            session: session.clone(),
            org: org.map(str::to_string),
            account,
            params,
        });
        while held.len() > HELD_PARAMS_KEPT {
            if let Some(out) = held.pop_front() {
                tracing::info!(
                    session = %out.session,
                    "delegation: the oldest session held for its offer is let go; its offer is \
                     the root daemon's (#4543)"
                );
            }
        }
        drop(held);
        drop(noted);
        tracing::info!(
            %session,
            org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
            account = ?account,
            "delegation: no worker attached at the request; the session's params are held for \
             its offer (#4543)"
        );
    }

    /// #4543 — the held params of `session`, taken for its offer: only for the
    /// org that asked, and only while the worker attached is one of the
    /// account the session was asked under (a revoke leaves none). Anything
    /// else leaves them, for [`Self::served_here`] to drop as the root serves
    /// the offer.
    fn take_held(&self, org: Option<&str>, session: &str) -> Option<Box<SessionParams>> {
        let mut held = self.inner.held_params.lock().expect("held params mutex");
        let at = held.iter().position(|h| h.session == session)?;
        if held[at].org.as_deref() != org {
            tracing::warn!(
                %session,
                org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
                "delegation: an offer for a session another org asked for; not crossing (#4543)"
            );
            return None;
        }
        let attached = *self.inner.worker_uid.lock().expect("worker uid mutex");
        if held[at].account.is_none() || held[at].account != attached {
            tracing::info!(
                %session,
                asked_under = ?held[at].account,
                attached = ?attached,
                "delegation: the worker attached is not of the account a held session was asked \
                 under; served here (#4543)"
            );
            return None;
        }
        held.remove(at).map(|h| h.params)
    }

    /// #4543 — a held session's params, then its offer, onto the worker's
    /// queue: two places reserved together, so both cross or neither does,
    /// and in that order. The session is then noted for `org`, with its
    /// `RECORD` grant, as one whose params crossed at the request is
    /// ([`Self::send_params`]), and never as keepable.
    fn cross_held(
        &self,
        mut noted: std::sync::MutexGuard<'_, std::collections::VecDeque<(String, Option<String>)>>,
        tx: &tokio::sync::mpsc::Sender<DelegateFrame>,
        org: Option<&str>,
        session: String,
        params: Box<SessionParams>,
        msg: &ServerMsg,
    ) -> bool {
        let recorded = params
            .permissions
            .contains(roomler_ai_remote_control::permissions::Permissions::RECORD);
        let Ok(mut places) = tx.try_reserve_many(2) else {
            tracing::info!(
                %session,
                "delegation: the worker's queue has no room for a held session's params and \
                 offer; served here (#4543)"
            );
            return false;
        };
        let (Some(first), Some(second)) = (places.next(), places.next()) else {
            return false;
        };
        first.send(DelegateFrame::SessionParams(params));
        second.send(DelegateFrame::ToWorker {
            msg: Box::new(msg.clone()),
        });
        note_session(&mut noted, session.clone(), org);
        drop(noted);
        if recorded {
            self.note_recorded(session.clone());
        }
        tracing::info!(
            %session,
            org = org.unwrap_or(crate::config::PRIMARY_ORG_LABEL),
            "delegation: a session asked while no worker was attached crosses at its offer, its \
             params first (#4543)"
        );
        true
    }

    /// #4543 — the root daemon serves `msg` itself, for `org`: the gate let it
    /// through to the daemon's own handlers. A held session's offer there, or
    /// its end, drops its params, so a session whose offer the root took never
    /// crosses later: moving a live peer is not this channel's job.
    pub fn served_here(&self, org: Option<&str>, msg: &ServerMsg) {
        let session = match msg {
            ServerMsg::SdpOffer { session_id, .. } | ServerMsg::Terminate { session_id, .. } => {
                session_id.to_hex()
            }
            _ => return,
        };
        let mut held = self.inner.held_params.lock().expect("held params mutex");
        let Some(at) = held
            .iter()
            .position(|h| h.session == session && h.org.as_deref() == org)
        else {
            return;
        };
        held.remove(at);
        drop(held);
        tracing::info!(
            %session,
            kind = server_msg_kind(msg),
            "delegation: the root daemon serves a held session's offer, or its end; its params \
             are let go (#4543)"
        );
    }

    /// FR-85 P1e-mac — the `record` caps this DEVICE should advertise, given
    /// who is attached: the worker's. A delegated session's `record` channel
    /// opens on the worker's peer and records with the worker's recorder,
    /// under the person's own gates, so theirs is the only true answer.
    ///
    /// `None` = no worker, or one that has not sent its caps: the caller keeps
    /// its own (on a root macOS daemon, nothing — `RootDaemon`). A worker older
    /// than P1e-mac sends an empty list, so the device advertises nothing it
    /// cannot serve.
    pub fn effective_record(&self) -> Option<Vec<String>> {
        let held = self.inner.worker_caps.lock().expect("worker caps mutex");
        held.as_ref().map(|c| c.record.clone())
    }

    /// FR-97 P2c — the Remote Apps words (`AgentCaps.apps`) this DEVICE
    /// should advertise, given who is attached: the worker's. A delegated
    /// session's control channel ends on the worker's peer, so `rc:apps.*` is
    /// served there, in the person's window-server session, with the
    /// person's grants and config. This root daemon is in no session and
    /// could serve none of it.
    ///
    /// `None` = no worker, or one that has not sent its caps: the caller keeps
    /// its own (`status` alone). A worker older than P2c sends no words, so
    /// the device advertises nothing it cannot serve.
    pub fn effective_apps(&self) -> Option<Vec<String>> {
        let held = self.inner.worker_caps.lock().expect("worker caps mutex");
        held.as_ref().map(|c| c.apps.clone())
    }

    /// FR-97 P2a — the audio offer this DEVICE should make, given who is
    /// attached: the worker's words and its reason. The worker captures a
    /// delegated session's sound through ScreenCaptureKit, in the person's
    /// window-server session; this root daemon is in none.
    ///
    /// `None` = no worker, or one that has not sent its caps: the caller keeps
    /// its own (no `opus`, and `no-session`). A worker older than P2a sends no
    /// `opus` and its own "no backend" reason, so the device offers no track it
    /// cannot fill.
    pub fn effective_audio(&self) -> Option<crate::encode::caps::AudioWords> {
        let held = self.inner.worker_caps.lock().expect("worker caps mutex");
        held.as_ref().map(crate::encode::caps::AudioWords::of)
    }

    /// The `permissions` this DEVICE should advertise, given who is attached.
    ///
    /// `None` = "nothing to override" — no worker, or one that has not sent its
    /// caps — and the caller keeps its own. ⚠️ Deliberately returns only the
    /// permission pair, not whole caps: codecs and encoders stay the DAEMON's,
    /// because the daemon is the half that answers `rc:session.request` and
    /// advertising one half's list while resolving with the other's is exactly
    /// the class of bug P2b-3 was. Both halves were measured to report
    /// identical codecs anyway (2026-09-01).
    pub fn effective_permissions(&self) -> Option<(Vec<String>, bool)> {
        let held = self.inner.worker_caps.lock().expect("worker caps mutex");
        held.as_ref().map(permission_pair)
    }

    /// #3992 — the four words this device announces of its worker
    /// ([`Self::effective_permissions`], [`Self::effective_record`],
    /// [`Self::effective_apps`], [`Self::effective_audio`]) from ONE hold of
    /// its caps, so one announcement never pairs the words of two of its
    /// frames. `None` = no worker, or one that has not sent its caps: the
    /// caller keeps its own four.
    pub fn worker_announced(&self) -> Option<WorkerAnnounced> {
        let held = self.inner.worker_caps.lock().expect("worker caps mutex");
        held.as_ref().map(|c| WorkerAnnounced {
            permissions: permission_pair(c),
            record: c.record.clone(),
            apps: c.apps.clone(),
            audio: crate::encode::caps::AudioWords::of(c),
        })
    }

    /// FR-43 P3c — the worker as the LocalAPI's `Status` reports it
    /// ([`NodeStatus::gui_worker`](tunnel_core::localapi::NodeStatus::gui_worker)):
    /// attached or not, the permission words the row advertises because of it
    /// ([`Self::effective_permissions`]), and whether this daemon runs one row.
    /// What `roomlerd one-row` verifies after its restart.
    pub fn worker_status(&self) -> tunnel_core::localapi::GuiWorkerStatus {
        // FR-157 P1 (D5) — one read of the channel for `attached` and the
        // word, so the two never disagree within one `Status`.
        let attached = self.inner.attached.load(Ordering::Acquire);
        let word = self.word_with(attached);
        tunnel_core::localapi::GuiWorkerStatus {
            attached,
            permissions: self.effective_permissions().map(|(words, _)| words),
            one_row: self.one_row(),
            state: Some(word.state),
            reason: word.reason,
        }
    }

    /// FR-157 P1 — this daemon's switches, which the screen-worker word reads
    /// ([`Self::gui_worker_word`]). Set once at its start, before any
    /// connection reads the word. A host nobody sets reads as a daemon with
    /// every switch off: `unsupervised`.
    pub fn set_word_config(&self, config: crate::macos_supervisor::WordConfig) {
        *self.inner.word_config.lock().expect("word config mutex") = config;
    }

    /// FR-157 P1 — the supervisor's decision, noted at the transition it
    /// logs once. A new one is news to every connection that holds this host
    /// ([`Self::news`]); the same one again is none, so a tick that repeats
    /// it never wakes a connection.
    pub fn note_supervisor(&self, action: crate::macos_supervisor::Action) {
        let moved = {
            let mut last = self
                .inner
                .supervisor_last
                .lock()
                .expect("supervisor last mutex");
            last.replace(action) != Some(action)
        };
        // Stored first, and the guard dropped, so whoever wakes reads it.
        if moved {
            self.words_moved();
        }
    }

    /// FR-157 P1 — the screen worker as this daemon says it, on the row of
    /// every connection that holds this host and in its `Status`
    /// ([`Self::worker_status`]): one read of the switches, the channel and
    /// the supervisor's last decision, through
    /// [`crate::macos_supervisor::gui_worker_word`].
    pub fn gui_worker_word(&self) -> GuiWorkerBrief {
        self.word_with(self.inner.attached.load(Ordering::Acquire))
    }

    /// The word with the channel as `attached` read it.
    fn word_with(&self, attached: bool) -> GuiWorkerBrief {
        let config = *self.inner.word_config.lock().expect("word config mutex");
        let last = *self
            .inner
            .supervisor_last
            .lock()
            .expect("supervisor last mutex");
        crate::macos_supervisor::gui_worker_word(crate::macos_supervisor::WordInputs {
            config,
            attached,
            last,
        })
    }

    /// Forget the current secret — the worker it belonged to is gone.
    ///
    /// [`crate::macos_supervisor`] calls this from `stop_worker`, which takes a
    /// `&DelegateHost` for exactly this reason: revocation is not something a
    /// caller can forget at one of the four places a worker can stop.
    pub fn revoke(&self) {
        *self.inner.secret.lock().expect("secret mutex") = None;
        // #3864 — and whose account it ran for: no worker, no road.
        *self.inner.worker_uid.lock().expect("worker uid mutex") = None;
        // FR-85 P1e-mac — and what that worker was handed. The next worker is
        // a new one (another console user, after a switch), and it must not
        // report on sessions it never had. A transient channel drop does not
        // come here, so a worker re-attaching keeps its memory, and the claims
        // a recording makes after its session ends still pass.
        self.inner
            .record_sessions
            .lock()
            .expect("record sessions mutex")
            .clear();
        // FR-43 P3b — and which org handed it what, by the same rule. The
        // person's floor stays: it only tightens, and the next worker's first
        // frames replace it.
        self.inner.sessions.lock().expect("sessions mutex").clear();
        // FR-138 P2b — and which sessions the daemon would have claimed: the
        // next worker never got their params.
        self.inner.keepable.lock().expect("keepable mutex").clear();
        // #4543 — and the sessions held for their offers: asked under the
        // worker that is gone, or before it, and the next is a new one.
        self.inner
            .held_params
            .lock()
            .expect("held params mutex")
            .clear();
        // Unlink the socket too. The accept loop ends when the listener drops
        // with the process, but a path left behind is an endpoint a later
        // worker could dial and sit on forever waiting for a greeting.
        if let Some(path) = self.inner.listening.lock().expect("listen mutex").take() {
            let _ = std::fs::remove_file(path);
        }
        #[cfg(not(unix))]
        let _ = &self.inner.listening;
    }

    /// Serve one attach attempt. Returns when the channel closes.
    ///
    /// ⚠️ Every refusal is silent and identical from the caller's side: the
    /// connection simply closes. Distinguishing "wrong secret" from "already
    /// attached" from "not accepting" would hand a local attacker an oracle,
    /// and there is nothing a legitimate worker could usefully do differently.
    /// The daemon log says which, because the operator is not the attacker.
    pub async fn serve(
        &self,
        offered: &str,
        rd: Box<dyn AsyncRead + Send + Unpin>,
        wr: Box<dyn AsyncWrite + Send + Unpin>,
    ) {
        {
            // Scoped so the (std, non-async) guard is dropped before any await
            // below — holding it across one would be a deadlock waiting to
            // happen and a clippy error besides.
            let held = self.inner.secret.lock().expect("secret mutex");
            let Some(expected) = held.as_deref() else {
                tracing::warn!("delegation attach refused: no worker secret is currently issued");
                return;
            };
            if !secret_eq(expected, offered) {
                tracing::warn!("delegation attach refused: secret mismatch");
                return;
            }
        }
        if self
            .inner
            .attached
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            tracing::warn!("delegation attach refused: a worker is already attached");
            return;
        }
        tracing::info!("delegation channel attached");
        // FR-157 P1 — the row's screen-worker word reads `attached` from now,
        // before the worker's caps arrive, so every connection that holds this
        // host hears it at once.
        self.words_moved();
        // ⚠️ `run` clears the sender, the caps and the questions without a
        // check of which channel set them. It requires that no other channel
        // attaches until that clear is done: `attached` is released only after
        // `run` returns, and one channel is attached at a time.
        let result = self.run(rd, wr).await;
        // FR-138 P2b — what P2b holds for the channel ends with it however
        // `run` ended, a write or read error too, and BEFORE the flag clears,
        // so the next worker to attach never shares this one's generation or
        // bindings. (What `run` clears however the channel ended, the sender,
        // the caps and the questions, is master's.)
        let cause = match &result {
            Ok(()) => "closed".to_string(),
            Err(e) => e.to_string(),
        };
        self.records_channel_ended(&cause);
        self.inner.attached.store(false, Ordering::Release);
        // #3992, FR-157 P1 — the channel's end is news, ONE wake after both
        // its caps are cleared (`channel_ended`) and the flag is down, so the
        // woken beat reads the two together: a wake between them would announce
        // the caps gone with the word still `attached`, and then the word.
        self.words_moved();
        match result {
            Ok(()) => tracing::info!("delegation channel closed"),
            Err(e) => tracing::warn!(error = %e, "delegation channel ended with an error"),
        }
    }

    /// The channel, and what it leaves behind cleared however it ends.
    /// #3695 — a read or write error, or a line over [`DELEGATE_LINE_MAX`],
    /// ends it as the worker's own close does.
    async fn run(
        &self,
        rd: Box<dyn AsyncRead + Send + Unpin>,
        wr: Box<dyn AsyncWrite + Send + Unpin>,
    ) -> std::io::Result<()> {
        let ended = self.frames(rd, wr).await;
        self.channel_ended();
        ended
    }

    /// The frame loop: liveness, plus the rc-session messages in both
    /// directions (P2b).
    async fn frames(
        &self,
        rd: Box<dyn AsyncRead + Send + Unpin>,
        mut wr: Box<dyn AsyncWrite + Send + Unpin>,
    ) -> std::io::Result<()> {
        write_frame(
            &mut wr,
            &DelegateFrame::Attached {
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            },
        )
        .await?;
        // #1882 — the worker's OWN sessions need the overlay's blocks too.
        // #3359 — subscribed BEFORE the first read, so a block recorded
        // between the two still wakes the push in the loop below.
        let mut grown = tunnel_core::overlay_footprint::grown();
        let mut hears_growth = true;
        let mut footprint_sent = Vec::new();
        if let Some(frame) = self.footprint_update(&mut footprint_sent) {
            write_frame(&mut wr, &frame).await?;
        }
        // FR-92 — and keep busy needs the orgs' policy, which the server
        // pushed on connect, before this worker was here to hear it.
        if let Some(frame) = self.keep_busy_replay() {
            write_frame(&mut wr, &frame).await?;
        }

        // Bounded on purpose. An unbounded queue toward a worker that has
        // stopped reading is a memory leak that looks like a working channel;
        // a full one is a `send_to_worker` that returns false, and the caller
        // then serves locally, which is the honest degradation.
        let (to_worker_tx, mut to_worker_rx) = tokio::sync::mpsc::channel(64);
        *self.inner.to_worker.lock().expect("to_worker mutex") = Some(to_worker_tx);

        // #3695 — lines of at most DELEGATE_LINE_MAX: a longer one is an
        // error, which ends the channel with it as the reason.
        let mut lines = crate::line_limit::Lines::new(BufReader::new(rd), DELEGATE_LINE_MAX);
        loop {
            let line = tokio::select! {
                // #3359 — the footprint grew: the worker hears it now, not
                // with its next ping, so its sessions filter by the block
                // from the moment the daemon has it.
                changed = grown.changed(), if hears_growth => {
                    if changed.is_err() {
                        // The sender is a process-wide static and never
                        // closes. Should it, the ping-time check below still
                        // pushes, and this arm stops waking for nothing.
                        hears_growth = false;
                    } else if let Some(frame) = self.footprint_update(&mut footprint_sent) {
                        write_frame(&mut wr, &frame).await?;
                    }
                    continue;
                }
                queued = to_worker_rx.recv() => {
                    match queued {
                        Some(frame) => {
                            // #3359 — whichever arm woke first, a block the
                            // daemon recorded before this frame was queued
                            // goes out AHEAD of it. The worker reads its
                            // channel in order, so an offer never reaches it
                            // ahead of a footprint the daemon already had.
                            if let Some(update) = self.footprint_update(&mut footprint_sent) {
                                write_frame(&mut wr, &update).await?;
                            }
                            write_frame(&mut wr, &frame).await?;
                            continue;
                        }
                        None => break,
                    }
                }
                line = lines.next_line() => match line? {
                    Some(l) => l,
                    None => break,
                },
            };
            if line.trim().is_empty() {
                continue;
            }
            match serde_json::from_str::<DelegateFrame>(&line) {
                Ok(DelegateFrame::Ping) => {
                    write_frame(&mut wr, &DelegateFrame::Pong).await?;
                    // #1882 — and behind the pong, a grown footprint that no
                    // growth signal announced (#3359 pushes the daemon's own
                    // at once, above): a source other than the process's
                    // footprint is read only here.
                    if let Some(frame) = self.footprint_update(&mut footprint_sent) {
                        write_frame(&mut wr, &frame).await?;
                    }
                }
                Ok(DelegateFrame::Pong) => {}
                Ok(DelegateFrame::Attached { .. }) => {
                    // Daemon to worker only. A worker sending it is confused
                    // about which end it is; say so rather than ignore it.
                    tracing::warn!("delegation: worker sent an `attached` frame; ignoring");
                }
                Ok(DelegateFrame::FromWorker { msg }) => self.relay_upstream(*msg),
                // FR-92 — the worker's keep-busy state, for a LocalAPI caller
                // of this daemon. Data for that caller only; nothing here
                // reaches the control WS.
                Ok(DelegateFrame::KeepBusyTold { id, info }) => self.keep_busy_told(id, *info),
                // FR-43 P3a — a worker with no enrollment's log lines.
                Ok(DelegateFrame::WorkerLogs { lines }) => self.worker_logs(lines),
                // FR-43 P3b — and its person's consent floor.
                Ok(DelegateFrame::PersonFloor(floor)) => self.note_person_floor(floor),
                // FR-149 P1 — what its panel did with a question of ours.
                Ok(DelegateFrame::PanelTold { id, state }) => self.panel_told(id, state),
                Ok(DelegateFrame::WorkerCaps { caps, features }) => {
                    // #3695 — only the words that are the worker's to say.
                    let caps = worker_words(*caps);
                    // FR-138 P2b — and of its feature words, the known ones.
                    let features = worker_feature_words(&features);
                    tracing::info!(
                        permissions = ?caps.permissions,
                        has_input = caps.has_input_permission,
                        ?features,
                        "delegation: worker announced its capabilities"
                    );
                    *self.inner.worker_caps.lock().expect("worker caps mutex") = Some(caps);
                    *self
                        .inner
                        .worker_features
                        .lock()
                        .expect("worker features mutex") = features;
                    // #3992 — held: every connection that holds this host
                    // announces the words now, not at its next beat.
                    self.words_moved();
                }
                Ok(
                    DelegateFrame::ToWorker { .. }
                    | DelegateFrame::SessionParams { .. }
                    | DelegateFrame::OverlayFootprint { .. }
                    | DelegateFrame::KeepBusyAsk { .. }
                    | DelegateFrame::Detached { .. }
                    | DelegateFrame::Resumed { .. }
                    | DelegateFrame::Close { .. }
                    | DelegateFrame::Ended { .. }
                    | DelegateFrame::PanelAsk { .. }
                    | DelegateFrame::PanelHide { .. },
                ) => {
                    // Daemon → worker only. A worker sending one is confused
                    // about which end it is.
                    tracing::warn!("delegation: worker sent a daemon-only frame; ignoring");
                }
                Err(e) => {
                    // Do NOT close on an unknown frame: a NEWER worker may send
                    // something this daemon has never heard of, and an additive
                    // protocol is only additive if old readers skip what they
                    // do not know. Same rule as `AgentCaps.rpc`.
                    tracing::debug!(error = %e, "delegation: skipping an unparseable frame");
                }
            }
        }
        Ok(())
    }

    /// The channel to the worker ended: what belonged to it goes with it.
    /// [`Self::run`] runs it however the channel ends.
    fn channel_ended(&self) {
        *self.inner.to_worker.lock().expect("to_worker mutex") = None;
        // ⚠️ Clear the caps with the channel. Keeping them would leave the row
        // advertising a capture target that has gone, and the next session
        // would get the black screen P2b existed to fix. #3992 — the row hears
        // it now, not at the next beat: [`Self::serve`] tells the news once
        // the flag is down too (FR-157 P1), with or without caps held, since
        // the screen-worker word moves either way.
        *self.inner.worker_caps.lock().expect("worker caps mutex") = None;
        // FR-92 — and the questions it will now never answer: dropping each
        // sender ends its caller's wait at once instead of at the timeout.
        self.inner
            .keep_busy_asks
            .lock()
            .expect("keep_busy_asks mutex")
            .clear();
        // FR-149 P1 — its panel's questions too, and (D4) each one its panel
        // showed goes to the person's app for the rest of its window.
        self.inner
            .panel_asks
            .lock()
            .expect("panel_asks mutex")
            .clear();
        self.panel_channel_ended();
    }

    /// FR-138 P2b — the channel to the worker ended, `cause` its why: what P2b
    /// holds for it goes with it. Run by [`Self::serve`] on EVERY end of
    /// [`Self::run`], an I/O error's too (a worker gone mid-write is EPIPE),
    /// and a line over [`DELEGATE_LINE_MAX`]'s.
    /// Before, only a clean end ran it, and a record of a worker gone that way
    /// kept its generation: counted, claimed at the next roll, with no peer
    /// behind it. With the switch off it changes nothing: the worker's word it
    /// clears is read only with the switch on, no record reads the generation
    /// it bumps, and the bindings it drains are empty.
    fn records_channel_ended(&self, cause: &str) {
        // The worker's word goes with it: a session asked next is not
        // keepable until a worker says it again.
        self.inner
            .worker_features
            .lock()
            .expect("worker features mutex")
            .clear();
        // (A9) The sessions it kept for the daemon's claim: a record of this
        // generation belongs to a worker whose channel ended, whose process
        // took its peers, or, alive, closes them (MEDIUM-1). Bumped BEFORE the
        // ends below, so the table that reads one reads the record as gone.
        // (D6) Each bound record hears its session end as `error`: attached,
        // the table says it to the server on this connection, and the viewer
        // stops watching a frozen picture; kept, after the next hello. The
        // sends never wait.
        self.inner.generation.fetch_add(1, Ordering::AcqRel);
        let bound: Vec<(String, tokio::sync::mpsc::Sender<ClientMsg>)> = self
            .inner
            .bindings
            .lock()
            .expect("bindings mutex")
            .drain()
            .collect();
        for (session, link) in bound {
            let Ok(session_id) = bson::oid::ObjectId::parse_str(&session) else {
                continue;
            };
            tracing::info!(
                %session,
                %cause,
                "delegation: the channel to the GUI worker that held a kept-for-claim session \
                 ended; it ends as `error` (FR-138 P2b)"
            );
            let _ = link.try_send(ClientMsg::Terminate {
                session_id,
                reason: roomler_ai_remote_control::models::EndReason::Error,
                limit: None,
            });
        }
    }

    /// FR-138 P2b (A2) — whether the attached worker keeps a delegated
    /// session's peer through the daemon's control-socket loss: it said
    /// [`KEEP_DELEGATED`], matched by equality. No worker, or an older one:
    /// `false`, and its sessions are served as today.
    pub fn worker_keeps(&self) -> bool {
        self.inner
            .worker_features
            .lock()
            .expect("worker features mutex")
            .iter()
            .any(|w| w == KEEP_DELEGATED)
    }

    /// #3864 — whether the attached worker lists and decides this daemon's
    /// consent questions for its person's app: it said
    /// [`crate::consent_relay::RELAY_CONSENT`], matched by equality, on the
    /// channel it holds now. No worker, or one that did not say it: `false`.
    pub fn relays_consent(&self) -> bool {
        self.inner
            .worker_features
            .lock()
            .expect("worker features mutex")
            .iter()
            .any(|w| w == crate::consent_relay::RELAY_CONSENT)
    }

    /// #3864 — the account the worker was started for, until it is revoked.
    pub fn worker_uid(&self) -> Option<u32> {
        *self.inner.worker_uid.lock().expect("worker uid mutex")
    }

    /// FR-149 P1 — the attached worker as the session panel reads it
    /// (`indicator::session_panel::TheRoad`): the account it was started for
    /// ([`Self::worker_uid`]), and whether it said
    /// [`crate::indicator::session_panel::CONSENT_PANEL`] on the channel it
    /// holds now ([`Self::says_consent_panel`]).
    ///
    /// #4421 — `None` while no worker is attached. From a channel's end to the
    /// next attach the account stays until a revoke (the app's road reads it),
    /// and a question asked then is not asked for `no_worker`, not for an
    /// attached worker's `no_word`. `attached` is read first: the word is said
    /// only on an attached channel and cleared before `attached` is
    /// ([`Self::serve`]), so with a worker attached this reads what it read
    /// before.
    pub fn panel_worker(&self) -> Option<(u32, bool)> {
        if !self.inner.attached.load(Ordering::Acquire) {
            return None;
        }
        Some((self.worker_uid()?, self.says_consent_panel()))
    }

    /// FR-138 P2b — whether `session`'s params crossed `keepable`.
    pub(crate) fn is_keepable(&self, session: &str) -> bool {
        self.inner
            .keepable
            .lock()
            .expect("keepable mutex")
            .iter()
            .any(|s| s == session)
    }

    /// FR-138 P2b (A9) — the attach generation: bumped each time a channel
    /// ends.
    pub(crate) fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::Acquire)
    }

    /// FR-138 P2b (A3) — send the worker's replies about `session` into
    /// `link`, a record's link in its org loop's table.
    pub(crate) fn bind(&self, session: String, link: tokio::sync::mpsc::Sender<ClientMsg>) {
        self.inner
            .bindings
            .lock()
            .expect("bindings mutex")
            .insert(session, link);
    }

    /// FR-138 P2b — the record of `session` is gone: its replies go where
    /// every reply goes.
    pub(crate) fn unbind(&self, session: &str) {
        self.inner
            .bindings
            .lock()
            .expect("bindings mutex")
            .remove(session);
    }

    /// FR-138 P2b — an order about a session the daemon holds a record of
    /// ([`DelegateFrame::Detached`], [`DelegateFrame::Resumed`],
    /// [`DelegateFrame::Close`], [`DelegateFrame::Ended`]). Never waits: a full
    /// queue costs the order. A session the worker keeps still closes at its
    /// own deadline, and the `Ended` of an attached session has the server's
    /// `Terminate` crossing beside it. `false` with no worker.
    pub(crate) fn send_order(&self, frame: DelegateFrame) -> bool {
        let tx = self
            .inner
            .to_worker
            .lock()
            .expect("to_worker mutex")
            .clone();
        tx.is_some_and(|tx| tx.try_send(frame).is_ok())
    }

    /// A worker "attached" the way `run` attaches one, its queue set, for a
    /// test that reads the frames the daemon sends it.
    #[cfg(test)]
    pub(crate) fn attach_for_test(&self) -> tokio::sync::mpsc::Receiver<DelegateFrame> {
        let (tx, rx) = tokio::sync::mpsc::channel(RECORD_SESSIONS_KEPT * 2);
        *self.inner.to_worker.lock().expect("to_worker mutex") = Some(tx);
        rx
    }

    /// The channel's clean end, as `run` and `serve` end it, for a test.
    #[cfg(test)]
    pub(crate) fn end_channel_for_test(&self) {
        self.channel_ended();
        self.records_channel_ended("closed");
        self.inner.attached.store(false, Ordering::Release);
        self.words_moved();
    }

    /// #4421 — the account a worker is started for, noted as
    /// [`Self::open_for`] notes it at each spawn, for a test (that one is
    /// Unix's, and binds the worker's socket).
    #[cfg(test)]
    pub(crate) fn started_for_test(&self, uid: u32) {
        self.started_for(uid);
    }

    /// #3992 — a worker's capabilities held as `serve` holds the ones its frame
    /// brings, only its words ([`worker_words`]), and its news told, for a test
    /// of what the daemon announces with them.
    #[cfg(test)]
    pub(crate) fn hold_worker_caps_for_test(&self, caps: AgentCaps) {
        *self.inner.worker_caps.lock().expect("worker caps mutex") = Some(worker_words(caps));
        self.words_moved();
    }

    /// #3992 — and the person's floor, as their worker's frame gives it.
    #[cfg(test)]
    pub(crate) fn note_person_floor_for_test(&self, floor: PersonFloor) {
        self.note_person_floor(floor);
    }

    /// Put a worker's reply on the control WS — if the whitelist allows it.
    ///
    /// ⚠️ The check is HERE, not at the worker, and that is the whole point:
    /// the worker is unprivileged and may be compromised, so a filter it
    /// applies to itself is not a filter. Anything it may put on this socket it
    /// says AS THE DEVICE.
    pub(crate) fn relay_upstream(&self, msg: ClientMsg) {
        if !delegable_outbound(&msg) && !self.records_session_of(&msg) {
            tracing::warn!(
                kind = msg_kind(&msg),
                "delegation: worker tried to send a message it is not allowed to; dropping"
            );
            return;
        }
        // FR-138 P2b (A3) — a session the daemon keeps a record of: into that
        // record's link, which forwards it to the connection while attached,
        // and while kept hands what the server must hear to its table and drops
        // the rest. Never waits, and never falls through to a connection: one
        // the record has left may be a dead one.
        if let Some(session) = client_session_of(&msg) {
            let bound = self
                .inner
                .bindings
                .lock()
                .expect("bindings mutex")
                .get(&session)
                .cloned();
            if let Some(link) = bound {
                if link.try_send(msg).is_err() {
                    tracing::debug!(
                        %session,
                        "delegation: a kept-for-claim session's link is full; dropped a reply \
                         (FR-138 P2b)"
                    );
                }
                return;
            }
        }
        // FR-43 P3b — back on the WS of the org that handed the session over.
        // A secondary's reply with its WS down is dropped, never sent to the
        // primary, whose server holds no such session. A session no org
        // handed over goes to the primary, as every reply did before P3b.
        let tx = match self.owner_of_reply(&msg) {
            Some(Some(label)) => self
                .inner
                .org_outbounds
                .lock()
                .expect("org outbounds mutex")
                .get(&label)
                .cloned(),
            Some(None) | None => self.inner.outbound.lock().expect("outbound mutex").clone(),
        };
        match tx {
            Some(tx) => {
                if tx.try_send(msg).is_err() {
                    tracing::warn!("delegation: control WS queue full or closed; dropped a reply");
                }
            }
            None => tracing::debug!("delegation: no control WS; dropped a worker reply"),
        }
    }

    /// FR-85 P1e-mac — a `RecordingActivity` about a session this daemon handed
    /// to the worker with `RECORD`: the one message outside
    /// [`delegable_outbound`] a worker may send, and only about its own
    /// recordings.
    ///
    /// It is the host's ACCOUNT of a recording, as `SshActivity` is of an SSH
    /// session, which is why it is not simply whitelisted. But on a supervised
    /// Mac the worker IS the recorder, so there is no other account to give.
    /// The server bounds it again: it files a claim only for a live session of
    /// this agent whose grant holds `RECORD`.
    fn records_session_of(&self, msg: &ClientMsg) -> bool {
        let ClientMsg::RecordingActivity { session_id, .. } = msg else {
            return false;
        };
        let hex = session_id.to_hex();
        self.inner
            .record_sessions
            .lock()
            .expect("record sessions mutex")
            .iter()
            .any(|s| *s == hex)
    }
}

/// Read the attach line off a fresh connection: the secret a worker offers,
/// and the reader positioned at the first frame after it. `None` when the
/// connection ends before offering one.
/// #3695 — read with [`ATTACH_LINE_MAX`]: a longer line closes the
/// connection, with the reason in the log.
#[cfg_attr(not(unix), allow(dead_code))]
async fn read_attach<R: AsyncRead + Unpin>(rd: R) -> Option<(String, BufReader<R>)> {
    let mut lines = crate::line_limit::Lines::new(BufReader::new(rd), ATTACH_LINE_MAX);
    match lines.next_line().await {
        Ok(Some(line)) => Some((line.trim().to_string(), lines.into_inner())),
        Ok(None) => {
            tracing::debug!("delegation: connection closed before offering a secret");
            None
        }
        Err(e) => {
            tracing::warn!(error = %e, "delegation attach refused: the attach line was not read");
            None
        }
    }
}

/// Write one newline-delimited frame and flush it.
///
/// Flushing per frame is deliberate: this channel is latency-sensitive at
/// session setup and idle the rest of the time, so there is nothing to batch
/// and a buffered ICE candidate is a slower session for no gain.
pub async fn write_frame<W: AsyncWrite + Unpin>(
    wr: &mut W,
    frame: &DelegateFrame,
) -> std::io::Result<()> {
    let line = serde_json::to_string(frame).expect("DelegateFrame serialises");
    wr.write_all(line.as_bytes()).await?;
    wr.write_all(b"\n").await?;
    wr.flush().await
}

/// Constant-time comparison.
///
/// The channel is local, so a timing side channel is a stretch — but this is
/// the authorisation path, the fix is three lines, and "the attacker is already
/// local" is exactly the threat this secret exists for. Length is compared
/// first and in variable time on purpose: the length of a hex secret is not a
/// secret.
pub(crate) fn secret_eq(expected: &str, offered: &str) -> bool {
    use subtle::ConstantTimeEq;
    let a = expected.as_bytes();
    let b = offered.as_bytes();
    a.len() == b.len() && bool::from(a.ct_eq(b))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tokio::io::AsyncBufReadExt;

    /// Read one line from the client side, or `None` if the daemon just closed.
    async fn first_line(client: tokio::io::DuplexStream) -> Option<String> {
        let (rd, _wr) = tokio::io::split(client);
        BufReader::new(rd).lines().next_line().await.unwrap()
    }

    #[tokio::test]
    async fn refuses_when_no_secret_is_issued() {
        let host = DelegateHost::new();
        let (client, server) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(server);
        host.serve("anything", Box::new(rd), Box::new(wr)).await;
        // A refusal is a close with no bytes written: the caller learns nothing.
        assert!(first_line(client).await.is_none());
    }

    #[tokio::test]
    async fn refuses_a_wrong_secret() {
        let host = DelegateHost::new();
        let _secret = host.mint();
        let (client, server) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(server);
        host.serve("not-it", Box::new(rd), Box::new(wr)).await;
        assert!(
            first_line(client).await.is_none(),
            "a wrong secret must not be greeted"
        );
    }

    #[tokio::test]
    async fn accepts_the_right_secret_and_answers_liveness() {
        let host = DelegateHost::new();
        let secret = host.mint();
        assert_eq!(
            secret.len(),
            SECRET_BYTES * 2,
            "hex of {SECRET_BYTES} bytes"
        );

        let (client, server) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });

        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        let greeting = lines.next_line().await.unwrap().expect("greeting");
        assert!(greeting.contains("\"attached\""), "got {greeting}");

        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let pong = lines.next_line().await.unwrap().expect("pong");
        assert!(pong.contains("\"pong\""), "got {pong}");

        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// #3695 — attach a worker with `secret`; the client's reader and writer.
    async fn attached(
        host: &DelegateHost,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(1 << 20);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        let greeting = lines.next_line().await.unwrap().unwrap();
        assert!(greeting.contains("\"attached\""), "got {greeting}");
        (task, lines, cwr)
    }

    /// #3695 — the frame reader has a limit: a line over it closes the
    /// channel, and nothing behind it is answered.
    #[tokio::test]
    async fn a_line_over_the_limit_closes_the_channel() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached(&host).await;
        let writer = tokio::spawn(async move {
            let _ = cwr.write_all(&vec![b' '; 4 * 1024 * 1024 + 1]).await;
            let _ = cwr.write_all(b"\n{\"t\":\"ping\"}\n").await;
            cwr
        });
        assert_eq!(lines.next_line().await.unwrap(), None, "closed, no pong");
        task.await.unwrap();
        drop(writer);
    }

    /// #3695 — the log frame's limit bounds what is read: a frame over it
    /// closes the channel before any of its lines reach the sink.
    #[tokio::test]
    async fn a_log_frame_over_the_limit_reaches_no_sink() {
        let host = DelegateHost::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel(256);
        host.set_worker_log_sink(tx);
        let (task, mut lines, mut cwr) = attached(&host).await;
        let msg = "x".repeat(48 * 1024);
        let frame = DelegateFrame::WorkerLogs {
            lines: (0..101)
                .map(|_| log_line(&msg, bson::Document::new()))
                .collect(),
        };
        let writer = tokio::spawn(async move {
            let _ = write_frame(&mut cwr, &frame).await;
            let _ = cwr.write_all(b"{\"t\":\"ping\"}\n").await;
            cwr
        });
        assert_eq!(lines.next_line().await.unwrap(), None, "closed, no pong");
        task.await.unwrap();
        assert!(rx.try_recv().is_err(), "no line of the frame was kept");
        drop(writer);
    }

    /// #3695 — a channel closed over the limit ends as the worker's own
    /// close does: the words it advertised for the device are cleared.
    #[tokio::test]
    async fn a_channel_closed_over_the_limit_clears_the_workers_words() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached(&host).await;
        let caps = DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps {
                record: vec!["remote".into()],
                ..Default::default()
            }),
            features: Vec::new(),
        };
        write_frame(&mut cwr, &caps).await.unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let pong = lines.next_line().await.unwrap().unwrap();
        assert!(pong.contains("\"pong\""), "got {pong}");
        assert!(host.effective_record().is_some(), "held while attached");
        let writer = tokio::spawn(async move {
            let _ = cwr.write_all(&vec![b' '; DELEGATE_LINE_MAX + 1]).await;
            cwr
        });
        assert_eq!(lines.next_line().await.unwrap(), None, "closed");
        task.await.unwrap();
        assert_eq!(host.effective_record(), None, "cleared with the channel");
        drop(writer);
    }

    /// #3695 — what the daemon takes from its worker's capabilities is known
    /// words, each once, and a reason of bounded length.
    #[tokio::test]
    async fn the_workers_capability_words_are_known_words_only() {
        use roomler_ai_remote_control::models::Unavailable;
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached(&host).await;
        let mut caps = AgentCaps {
            record: vec!["remote".into(), "remote".into(), "everything".into()],
            apps: vec!["status".into(), "x".repeat(1 << 16)],
            audio: vec!["opus".into(), "pcm".into()],
            permissions: Some(vec!["screen-capture".into(), "root".into()]),
            has_input_permission: true,
            ..Default::default()
        };
        caps.unavailable.insert(
            "audio".into(),
            Unavailable::new("no-session", &"why ".repeat(1000)),
        );
        let frame = DelegateFrame::WorkerCaps {
            caps: Box::new(caps),
            features: Vec::new(),
        };
        write_frame(&mut cwr, &frame).await.unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let pong = lines.next_line().await.unwrap().unwrap();
        assert!(pong.contains("\"pong\""), "got {pong}");

        assert_eq!(host.effective_record(), Some(vec!["remote".to_string()]));
        assert_eq!(host.effective_apps(), Some(vec!["status".to_string()]));
        let audio = host.effective_audio().unwrap();
        assert_eq!(audio.audio, vec!["opus".to_string()]);
        let why = audio.why.unwrap();
        assert_eq!(why.code, "no-session");
        assert!(why.reason.len() <= 512, "{}", why.reason.len());
        assert_eq!(
            host.effective_permissions(),
            Some((vec!["screen-capture".to_string()], true))
        );
        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// #3695 — the attach line has a limit: a line over it is refused, and
    /// one within it leaves the reader at the frame after it.
    #[tokio::test]
    async fn an_attach_line_over_the_limit_is_refused() {
        let over = format!("{}\n{{\"t\":\"ping\"}}\n", "a".repeat(1024 + 1));
        assert!(read_attach(over.as_bytes()).await.is_none());

        let at = format!("{}\n{{\"t\":\"ping\"}}\n", "a".repeat(1024));
        let (offered, rest) = read_attach(at.as_bytes()).await.expect("within it");
        assert_eq!(offered.len(), 1024);
        let next = rest.lines().next_line().await.unwrap();
        assert_eq!(next.as_deref(), Some("{\"t\":\"ping\"}"));
    }

    fn log_line(msg: &str, fields: bson::Document) -> crate::logs_upload::LogLine {
        crate::logs_upload::LogLine {
            ts: bson::DateTime::now(),
            level: crate::logs_upload::LogLevel::Info,
            target: "roomlerd::signaling".into(),
            msg: msg.into(),
            fields,
        }
    }

    /// FR-43 P3a — an attached worker's log lines reach the daemon's sink, each
    /// marked as the worker's by the daemon, whatever the worker put in the
    /// field, and a message too long for the server is cut. The control is the
    /// same frame with no sink: nothing is kept.
    #[tokio::test]
    async fn a_workers_log_lines_reach_the_sink_marked_as_its_own() {
        for with_sink in [true, false] {
            let host = DelegateHost::new();
            let (tx, mut rx) = tokio::sync::mpsc::channel(16);
            if with_sink {
                host.set_worker_log_sink(tx);
            } else {
                drop(tx);
            }
            let secret = host.mint();
            let (client, server) = tokio::io::duplex(1 << 20);
            let (rd, wr) = tokio::io::split(server);
            let h = host.clone();
            let task =
                tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
            let (crd, mut cwr) = tokio::io::split(client);
            let mut lines = BufReader::new(crd).lines();
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("\"attached\"")
            );

            let spoofed = bson::doc! { WORKER_LOG_FIELD: "daemon", "session": "s1" };
            let frame = DelegateFrame::WorkerLogs {
                lines: vec![
                    log_line("attached", spoofed),
                    log_line(&"é".repeat(WORKER_LOG_MSG_MAX), bson::Document::new()),
                ],
            };
            write_frame(&mut cwr, &frame).await.unwrap();
            // A ping behind it: its pong proves the frame was read.
            cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
            assert!(
                lines
                    .next_line()
                    .await
                    .unwrap()
                    .unwrap()
                    .contains("\"pong\"")
            );

            if with_sink {
                let first = rx.recv().await.unwrap();
                assert_eq!(first.msg, "attached");
                assert_eq!(
                    first.fields.get_str(WORKER_LOG_FIELD),
                    Ok(WORKER_LOG_PROCESS)
                );
                assert_eq!(first.fields.get_str("session"), Ok("s1"));
                let second = rx.recv().await.unwrap();
                assert!(second.msg.len() <= WORKER_LOG_MSG_MAX);
                assert!(second.msg.len() > WORKER_LOG_MSG_MAX - 4);
                assert_eq!(
                    second.fields.get_str(WORKER_LOG_FIELD),
                    Ok(WORKER_LOG_PROCESS)
                );
            } else {
                assert!(rx.try_recv().is_err(), "no sink keeps nothing");
            }
            drop(cwr);
            drop(lines);
            task.await.unwrap();
        }
    }

    /// #1882 — the source a test daemon's footprint is read from. A static,
    /// not the process-global registry, so no other test can change what this
    /// one sees.
    static TEST_FOOTPRINT: std::sync::Mutex<Vec<(std::net::Ipv4Addr, u8)>> =
        std::sync::Mutex::new(Vec::new());

    fn test_footprint() -> Vec<(std::net::Ipv4Addr, u8)> {
        TEST_FOOTPRINT.lock().unwrap().clone()
    }

    /// #1882 — the daemon tells an attached worker the overlay's blocks: right
    /// after `attached`, and again after a `pong` once they have grown — never
    /// twice for the same set, so liveness does not turn into a broadcast.
    /// (#3359's push at the moment of growth has cells of its own below.)
    #[tokio::test]
    async fn the_daemon_pushes_its_overlay_footprint_to_the_worker() {
        let a = (std::net::Ipv4Addr::new(100, 65, 4, 0), 22);
        let b = (std::net::Ipv4Addr::new(100, 65, 8, 0), 22);
        *TEST_FOOTPRINT.lock().unwrap() = vec![a];

        let host = DelegateHost::new();
        host.set_overlay_footprint(test_footprint);
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(4096);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        async fn next<R: tokio::io::AsyncBufRead + Unpin>(
            lines: &mut tokio::io::Lines<R>,
        ) -> DelegateFrame {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("a frame within 5 s")
                .unwrap()
                .expect("a frame, not EOF");
            serde_json::from_str(&line).unwrap()
        }

        assert!(matches!(
            next(&mut lines).await,
            DelegateFrame::Attached { .. }
        ));
        match next(&mut lines).await {
            DelegateFrame::OverlayFootprint { v4_nets } => assert_eq!(v4_nets, [a]),
            other => panic!("expected the footprint after attached, got {other:?}"),
        }

        // Unchanged: a ping is answered, and nothing else follows it (the
        // next ping's pong would otherwise come second).
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next(&mut lines).await, DelegateFrame::Pong));
        // Grown: the next ping's pong carries the new set behind it. #3359 —
        // or the set goes out ahead of the pong: another test that records a
        // block in this process wakes the push, which then reads this source
        // too. Either order, the grown set exactly once.
        TEST_FOOTPRINT.lock().unwrap().push(b);
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let (mut ponged, mut grown) = (false, false);
        while !(ponged && grown) {
            match next(&mut lines).await {
                DelegateFrame::Pong if !ponged => ponged = true,
                DelegateFrame::OverlayFootprint { v4_nets } if !grown => {
                    assert_eq!(v4_nets, [a, b]);
                    grown = true;
                }
                other => panic!("expected the pong and the grown footprint, got {other:?}"),
            }
        }

        // ⚠️ Both halves: the daemon sees EOF only when the whole client
        // stream is gone. Dropping the write half alone left this test
        // waiting on `task` forever (measured: 10 h, on the first draft).
        drop(cwr);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// #3359 — the next frame from the daemon, or `None` when none comes
    /// within `wait`.
    async fn within<R: tokio::io::AsyncBufRead + Unpin>(
        lines: &mut tokio::io::Lines<R>,
        wait: std::time::Duration,
    ) -> Option<DelegateFrame> {
        let line = tokio::time::timeout(wait, lines.next_line()).await.ok()?;
        let line = line.unwrap().expect("a frame, not EOF");
        Some(serde_json::from_str(&line).unwrap())
    }

    /// #3359 — read a fresh channel up to a settled point: `attached`, then
    /// a pong behind whatever footprint went out on attach.
    async fn settle<R, W>(lines: &mut tokio::io::Lines<R>, wr: &mut W)
    where
        R: tokio::io::AsyncBufRead + Unpin,
        W: tokio::io::AsyncWrite + Unpin,
    {
        let five = std::time::Duration::from_secs(5);
        assert!(matches!(
            within(lines, five).await,
            Some(DelegateFrame::Attached { .. })
        ));
        wr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        loop {
            match within(lines, five).await {
                Some(DelegateFrame::Pong) => break,
                Some(DelegateFrame::OverlayFootprint { .. }) => continue,
                other => panic!("expected the pong, got {other:?}"),
            }
        }
    }

    /// #3359 — a grown footprint goes to the worker the moment it grows, not
    /// with the worker's next ping. The source is the process's own footprint,
    /// as in the daemon. Once the channel has settled (a pong behind whatever
    /// went out on attach), a block is recorded, and the frame that carries it
    /// arrives with no ping sent.
    #[tokio::test]
    async fn a_grown_footprint_reaches_the_worker_without_waiting_for_a_ping() {
        // Process-global: asserts only on a block this test owns.
        let block = (std::net::Ipv4Addr::new(100, 72, 12, 0), 22);
        let host = DelegateHost::new();
        host.set_overlay_footprint(tunnel_core::overlay_footprint::v4_nets);
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(1 << 16);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        let five = std::time::Duration::from_secs(5);
        settle(&mut lines, &mut cwr).await;
        tunnel_core::overlay_footprint::note_v4_blocks(&[block]);
        // No ping from here on: a frame that carries the block is there
        // because the footprint grew.
        loop {
            match within(&mut lines, std::time::Duration::from_secs(3)).await {
                Some(DelegateFrame::OverlayFootprint { v4_nets }) if v4_nets.contains(&block) => {
                    break;
                }
                // Another test's block, recorded meanwhile in this process.
                Some(DelegateFrame::OverlayFootprint { .. }) => continue,
                Some(other) => panic!("expected the grown footprint, got {other:?}"),
                None => panic!(
                    "no footprint frame within 3 s of the block being recorded, with no ping sent: \
                     the push waits for the worker's next pong"
                ),
            }
        }

        drop(cwr);
        drop(lines);
        tokio::time::timeout(five, task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// #3359 — the worker needs no wait for its first push, because the order
    /// closes the window: a frame queued for the worker after the footprint
    /// grew goes out BEHIND the grown footprint. The worker reads its channel
    /// in order, so an offer the daemon forwards never reaches it ahead of a
    /// block the daemon had recorded by then, and the session that offer
    /// starts filters by that block.
    #[tokio::test]
    async fn a_frame_for_the_worker_goes_out_behind_the_footprint_grown_before_it() {
        // Process-global: asserts only on a block this test owns.
        let block = (std::net::Ipv4Addr::new(100, 72, 20, 0), 22);
        let host = DelegateHost::new();
        host.set_overlay_footprint(tunnel_core::overlay_footprint::v4_nets);
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(1 << 16);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        let five = std::time::Duration::from_secs(5);
        settle(&mut lines, &mut cwr).await;

        tunnel_core::overlay_footprint::note_v4_blocks(&[block]);
        assert!(
            host.send_to_worker(None, &ServerMsg::KeepBusyPolicy { denied: true }),
            "queued for the worker"
        );
        let mut told = false;
        loop {
            match within(&mut lines, five).await {
                Some(DelegateFrame::OverlayFootprint { v4_nets }) => {
                    told |= v4_nets.contains(&block);
                }
                Some(DelegateFrame::ToWorker { .. }) => break,
                other => panic!("expected the footprint, then the queued frame; got {other:?}"),
            }
        }
        assert!(
            told,
            "the queued frame went out ahead of the block the daemon had recorded before it"
        );

        drop(cwr);
        drop(lines);
        tokio::time::timeout(five, task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// FR-92 — keep busy runs in the WORKER of a supervised Mac, and the
    /// server pushes the org policy to the DAEMON, on connect — before any
    /// worker is there. So: a policy heard before the attach is replayed
    /// right after it, and a later one goes straight through, always as the
    /// strictest of every org's (a secondary org's deny included).
    #[tokio::test]
    async fn the_worker_gets_the_strictest_keep_busy_policy_on_attach_and_on_change() {
        fn denied(frame: DelegateFrame) -> bool {
            match frame {
                DelegateFrame::ToWorker { msg } => match *msg {
                    ServerMsg::KeepBusyPolicy { denied } => denied,
                    other => panic!("expected a keep-busy policy, got {other:?}"),
                },
                other => panic!("expected a ToWorker frame, got {other:?}"),
            }
        }
        let host = DelegateHost::new();
        // Heard on connect, with no worker yet: the primary allows.
        host.note_keep_busy_policy("primary", false);
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(4096);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        async fn next<R: tokio::io::AsyncBufRead + Unpin>(
            lines: &mut tokio::io::Lines<R>,
        ) -> DelegateFrame {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("a frame within 5 s")
                .unwrap()
                .expect("a frame, not EOF");
            serde_json::from_str(&line).unwrap()
        }
        assert!(matches!(
            next(&mut lines).await,
            DelegateFrame::Attached { .. }
        ));
        assert!(!denied(next(&mut lines).await), "replayed on attach");

        // A SECONDARY org denies: the worker hears the device-wide answer.
        host.note_keep_busy_policy("secondary", true);
        assert!(denied(next(&mut lines).await));
        // The primary allowing again changes nothing while the secondary
        // still denies.
        host.note_keep_busy_policy("primary", false);
        assert!(denied(next(&mut lines).await));
        // The secondary re-allows: allowed.
        host.note_keep_busy_policy("secondary", false);
        assert!(!denied(next(&mut lines).await));

        drop(cwr);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// With no org heard from yet, an attaching worker gets no policy frame
    /// at all — silence is not a deny, and not an allow either.
    #[test]
    fn no_policy_heard_means_no_frame_on_attach() {
        let host = DelegateHost::new();
        assert!(host.keep_busy_replay().is_none());
        host.note_keep_busy_policy("primary", true);
        assert!(matches!(
            host.keep_busy_replay(),
            Some(DelegateFrame::ToWorker { .. })
        ));
    }

    /// FR-43 P3b — the person's floor crosses the real frame loop to a one-row
    /// daemon, and a frame that leaves a value out is held to the strict one.
    #[tokio::test]
    async fn the_persons_floor_crosses_the_channel_to_a_one_row_daemon() {
        let host = DelegateHost::new();
        host.set_one_row();
        let (_task, _lines, mut wr) = attached_worker(&host).await;
        wr.write_all(b"{\"t\":\"person_floor\",\"d\":{\"auto_grant_session\":false}}\n")
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
        while host.person_floor().is_none() {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the floor within 5 s"
            );
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        let floor = host.person_floor().unwrap();
        assert!(!floor.auto_grant_session);
        assert_eq!(
            floor.session_policy.clipboard,
            roomler_ai_remote_control::models::FeaturePolicy::Off
        );
    }

    /// #3992 — a frame the worker sends, read: the daemon reads in order, so
    /// its Pong to the ping after the frame means the frame was handled.
    async fn worker_sends(
        cwr: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
        lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        frame: &[u8],
    ) {
        cwr.write_all(frame).await.unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next_frame(lines).await, DelegateFrame::Pong));
    }

    /// #3992 — a `worker_caps` frame that says the worker holds neither
    /// permission.
    fn caps_frame() -> Vec<u8> {
        let frame = DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps {
                permissions: Some(Vec::new()),
                ..Default::default()
            }),
            features: Vec::new(),
        };
        let mut line = serde_json::to_vec(&frame).unwrap();
        line.push(b'\n');
        line
    }

    /// #3992 W1 — the worker's caps, once held, are news to a connection that
    /// subscribed, so its heartbeat announces them at once.
    #[tokio::test]
    async fn the_workers_caps_held_are_news() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        let news = host.news();
        // Subscribed after the attach, whose news (FR-157 P1) it has seen.
        assert!(
            !news.has_changed().unwrap(),
            "no caps yet, so nothing since"
        );
        worker_sends(&mut cwr, &mut lines, &caps_frame()).await;
        assert_eq!(host.effective_permissions(), Some((Vec::new(), false)));
        assert!(news.has_changed().unwrap(), "the caps held are news");
        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// #3992 W2 — on one row, the person's floor, once kept, is news.
    #[tokio::test]
    async fn on_one_row_the_persons_floor_kept_is_news() {
        let host = DelegateHost::new();
        host.set_one_row();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        let news = host.news();
        worker_sends(
            &mut cwr,
            &mut lines,
            b"{\"t\":\"person_floor\",\"d\":{\"auto_grant_session\":false}}\n",
        )
        .await;
        assert!(host.person_floor().is_some(), "kept");
        assert!(news.has_changed().unwrap(), "and news");
        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// #3992 W3 — off one row the daemon ignores a person's floor, and an
    /// ignored frame is no news.
    #[tokio::test]
    async fn off_one_row_an_ignored_floor_is_no_news() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        let news = host.news();
        worker_sends(
            &mut cwr,
            &mut lines,
            b"{\"t\":\"person_floor\",\"d\":{\"auto_grant_session\":false}}\n",
        )
        .await;
        assert_eq!(host.person_floor(), None, "ignored");
        assert!(!news.has_changed().unwrap(), "no news");
        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// #3992 W4 — the channel ends while the worker's caps are held: they are
    /// cleared, and that is news. FR-157 P1 — and a worker that leaves without
    /// having sent its caps is news too: the row's screen-worker word says it
    /// has gone. Before P1 that end told nothing.
    #[tokio::test]
    async fn a_channel_that_ends_with_the_caps_held_is_news() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        worker_sends(&mut cwr, &mut lines, &caps_frame()).await;
        let news = host.news();
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert_eq!(host.effective_permissions(), None, "cleared");
        assert!(news.has_changed().unwrap(), "the clear is news");

        let quiet = DelegateHost::new();
        let (task, lines, cwr) = attached_worker(&quiet).await;
        let news = quiet.news();
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert!(
            news.has_changed().unwrap(),
            "nothing held, and the worker's leaving is news"
        );
    }

    /// FR-157 P1 — a root daemon with the supervisor on, on one row.
    fn on_one_row() -> crate::macos_supervisor::WordConfig {
        crate::macos_supervisor::WordConfig {
            is_root: true,
            supervise: true,
            one_row: true,
        }
    }

    /// FR-157 P1 — a word as `(state, reason, one_row)`.
    fn said(word: &GuiWorkerBrief) -> (&str, Option<&str>, bool) {
        (word.state.as_str(), word.reason.as_deref(), word.one_row)
    }

    /// FR-157 P1 (AC3) — the attach and the detach of the channel are news,
    /// so the row hears the word at once: `attached` as soon as a worker holds
    /// the channel, before its caps, and `not-attached` the moment it leaves.
    /// Before, the attach told nothing, and the row moved only with the caps
    /// frame, 0.3 to 2.6 s later in P0's reads.
    #[tokio::test]
    async fn the_attach_and_the_detach_wake_the_news() {
        use crate::macos_supervisor::Action;
        let host = DelegateHost::new();
        host.set_word_config(on_one_row());
        host.note_supervisor(Action::Spawn(501));
        let mut news = host.news();
        let (task, lines, cwr) = attached_worker(&host).await;
        assert!(news.has_changed().unwrap(), "the attach is news");
        news.borrow_and_update();
        assert_eq!(
            said(&host.gui_worker_word()),
            (GuiWorkerBrief::ATTACHED, None, true),
            "attached, before any caps"
        );
        assert_eq!(
            host.effective_permissions(),
            None,
            "the row's permissions wait for the caps"
        );
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert!(news.has_changed().unwrap(), "the detach is news");
        assert_eq!(
            said(&host.gui_worker_word()),
            (
                GuiWorkerBrief::NOT_ATTACHED,
                Some(GuiWorkerBrief::STARTING),
                true
            ),
            "the supervisor's last decision, once the worker has gone"
        );
    }

    /// FR-157 P1 (AC3) — a change of the supervisor's state is news once, and
    /// the same state noted again, as a tick that repeats it would, is none.
    #[test]
    fn a_change_of_the_supervisors_state_is_news_once() {
        use crate::macos_supervisor::Action;
        let host = DelegateHost::new();
        host.set_word_config(on_one_row());
        let mut news = host.news();
        host.note_supervisor(Action::NoGuiSession);
        assert!(news.has_changed().unwrap(), "a new state is news");
        news.borrow_and_update();
        assert_eq!(
            said(&host.gui_worker_word()),
            (
                GuiWorkerBrief::NOT_ATTACHED,
                Some(GuiWorkerBrief::NO_CONSOLE_USER),
                true
            )
        );
        host.note_supervisor(Action::NoGuiSession);
        assert!(!news.has_changed().unwrap(), "the same state again is none");
        host.note_supervisor(Action::Spawn(501));
        assert!(news.has_changed().unwrap(), "the next state is news");
        news.borrow_and_update();
        assert_eq!(
            said(&host.gui_worker_word()),
            (
                GuiWorkerBrief::NOT_ATTACHED,
                Some(GuiWorkerBrief::STARTING),
                true
            )
        );
        host.note_supervisor(Action::Spawn(501));
        assert!(!news.has_changed().unwrap(), "and a repeated tick none");
    }

    /// FR-157 P1 (D5) — `Status` says the word the row says, from the same
    /// read, and FR-43's three fields keep their meaning.
    #[tokio::test]
    async fn the_status_says_the_word_the_row_says() {
        use crate::macos_supervisor::{Action, WordConfig};
        let two_rows_root = WordConfig {
            is_root: true,
            ..WordConfig::default()
        };
        let one_row_supervisor_off = WordConfig {
            is_root: true,
            one_row: true,
            ..WordConfig::default()
        };
        let cells = [
            (WordConfig::default(), None),
            (two_rows_root, None),
            (one_row_supervisor_off, None),
            (on_one_row(), None),
            (on_one_row(), Some(Action::NoGuiSession)),
            (on_one_row(), Some(Action::LaunchdOwns)),
            (on_one_row(), Some(Action::GaveUp)),
        ];
        for (config, last) in cells {
            let host = DelegateHost::new();
            host.set_word_config(config);
            if let Some(action) = last {
                host.note_supervisor(action);
            }
            let word = host.gui_worker_word();
            let status = host.worker_status();
            assert_eq!(
                (status.state.as_deref(), status.reason.as_deref()),
                (Some(word.state.as_str()), word.reason.as_deref()),
                "{config:?} {last:?}"
            );
            assert!(!status.attached, "{config:?} {last:?}");
            assert_eq!(status.permissions, None, "{config:?} {last:?}");
            assert!(!status.one_row, "the host's own flag: {config:?} {last:?}");
        }

        // And with a worker attached that holds both permissions.
        let host = DelegateHost::new();
        host.set_word_config(on_one_row());
        host.set_one_row();
        host.note_supervisor(Action::Healthy);
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        let both = DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps {
                permissions: Some(vec!["screen-capture".into(), "input".into()]),
                has_input_permission: true,
                ..Default::default()
            }),
            features: Vec::new(),
        };
        let mut line = serde_json::to_vec(&both).unwrap();
        line.push(b'\n');
        worker_sends(&mut cwr, &mut lines, &line).await;
        let status = host.worker_status();
        assert_eq!(
            (status.state.as_deref(), status.reason.as_deref()),
            (Some(GuiWorkerBrief::ATTACHED), None)
        );
        assert!(status.attached);
        assert!(status.one_row);
        assert_eq!(
            status.permissions,
            Some(vec!["screen-capture".to_string(), "input".to_string()])
        );
        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// #3992 L1 — the four words the device announces of its worker come from
    /// one hold of its caps ([`DelegateHost::worker_announced`]) and are what
    /// the four `effective_*` readers return. `Some([])` stays `[]`.
    #[test]
    fn the_workers_four_words_read_at_once_are_the_four_readers_words() {
        let host = DelegateHost::new();
        assert_eq!(host.worker_announced(), None, "no worker: our own four");
        for caps in [
            AgentCaps {
                permissions: Some(Vec::new()),
                ..Default::default()
            },
            AgentCaps {
                record: vec!["remote".into()],
                apps: vec!["status".into()],
                audio: vec!["opus".into()],
                permissions: Some(vec!["screen-capture".into(), "input".into()]),
                has_input_permission: true,
                ..Default::default()
            },
        ] {
            let neither = caps.permissions == Some(Vec::new());
            host.hold_worker_caps_for_test(caps);
            let w = host
                .worker_announced()
                .expect("a worker that said its caps");
            if neither {
                assert_eq!(w.permissions, (Vec::new(), false), "`[]`, never ours");
            }
            assert_eq!(Some(w.permissions), host.effective_permissions());
            assert_eq!(Some(w.record), host.effective_record());
            assert_eq!(Some(w.apps), host.effective_apps());
            assert_eq!(Some(w.audio), host.effective_audio());
        }
    }

    /// Attach a fake worker and wait until the daemon's frame loop is up (its
    /// queue toward the worker exists only once it is): a ping answered.
    pub(crate) async fn attached_worker(
        host: &DelegateHost,
    ) -> (
        tokio::task::JoinHandle<()>,
        tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
    ) {
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(4096);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });
        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        assert!(matches!(
            next_frame(&mut lines).await,
            DelegateFrame::Attached { .. }
        ));
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
        (task, lines, cwr)
    }

    pub(crate) async fn next_frame<R: tokio::io::AsyncBufRead + Unpin>(
        lines: &mut tokio::io::Lines<R>,
    ) -> DelegateFrame {
        let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
            .await
            .expect("a frame within 5 s")
            .unwrap()
            .expect("a frame, not EOF");
        serde_json::from_str(&line).unwrap()
    }

    fn worker_says(on: bool, phase: &str) -> tunnel_core::localapi::KeepBusyInfo {
        tunnel_core::localapi::KeepBusyInfo {
            available: true,
            on,
            phase: phase.into(),
            pattern: "wander".into(),
            ..Default::default()
        }
    }

    /// FR-92 — `roomler exec <mac> roomler keep-busy off` reaches the ROOT
    /// daemon, while on a supervised Mac keep busy runs in the WORKER. The
    /// daemon asks the worker and answers with what it says. Field, 0.4.126:
    /// it answered for its own engine — "off" — while the worker kept moving
    /// the pointer.
    #[tokio::test]
    async fn a_keep_busy_question_is_answered_by_the_attached_worker() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;

        let h = host.clone();
        let asked = tokio::spawn(async move {
            h.ask_worker_keep_busy(true, std::time::Duration::from_secs(5))
                .await
        });
        let id = match next_frame(&mut lines).await {
            DelegateFrame::KeepBusyAsk { id, off } => {
                assert!(off, "an `off` crosses as an `off`");
                id
            }
            other => panic!("expected the question, got {other:?}"),
        };
        let mut told = worker_says(false, "off");
        told.reason = Some("stopped_locally".into());
        write_frame(
            &mut cwr,
            &DelegateFrame::KeepBusyTold {
                id,
                info: Box::new(told),
            },
        )
        .await
        .unwrap();
        let info = asked.await.unwrap().expect("the worker's answer");
        assert_eq!(
            (info.on, info.phase.as_str(), info.reason.as_deref()),
            (false, "off", Some("stopped_locally"))
        );
        assert!(
            host.inner.keep_busy_asks.lock().unwrap().is_empty(),
            "nothing is left waiting"
        );

        drop(cwr);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// With no worker attached there is nobody to ask, and nothing to wait
    /// for: the caller answers for its own engine at once.
    #[tokio::test]
    async fn with_no_worker_a_keep_busy_question_returns_at_once() {
        let host = DelegateHost::new();
        let t0 = std::time::Instant::now();
        assert!(
            host.ask_worker_keep_busy(true, std::time::Duration::from_secs(5))
                .await
                .is_none()
        );
        assert!(t0.elapsed() < std::time::Duration::from_secs(1));
    }

    /// A worker that never answers (an older one skips the frame) costs the
    /// caller the bounded wait, no more. Its late answer finds nobody waiting
    /// and is dropped, and the channel lives on.
    #[tokio::test]
    async fn a_silent_worker_times_out_and_a_late_answer_is_dropped() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;

        let t0 = std::time::Instant::now();
        assert!(
            host.ask_worker_keep_busy(false, std::time::Duration::from_millis(200))
                .await
                .is_none()
        );
        assert!(t0.elapsed() < std::time::Duration::from_secs(2));
        let id = match next_frame(&mut lines).await {
            DelegateFrame::KeepBusyAsk { id, off } => {
                assert!(!off, "a status is not an off");
                id
            }
            other => panic!("expected the question, got {other:?}"),
        };
        write_frame(
            &mut cwr,
            &DelegateFrame::KeepBusyTold {
                id,
                info: Box::new(worker_says(true, "running")),
            },
        )
        .await
        .unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
        assert!(host.inner.keep_busy_asks.lock().unwrap().is_empty());

        drop(cwr);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
    }

    /// A worker that goes away mid-question ends the caller's wait when the
    /// channel closes, not at the timeout.
    #[tokio::test]
    async fn a_worker_that_leaves_ends_the_wait_at_once() {
        let host = DelegateHost::new();
        let (task, mut lines, cwr) = attached_worker(&host).await;

        let h = host.clone();
        let t0 = std::time::Instant::now();
        let asked = tokio::spawn(async move {
            h.ask_worker_keep_busy(true, std::time::Duration::from_secs(30))
                .await
        });
        assert!(matches!(
            next_frame(&mut lines).await,
            DelegateFrame::KeepBusyAsk { .. }
        ));
        drop(cwr);
        drop(lines);
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the daemon loop ends with its channel")
            .unwrap();
        let answer = tokio::time::timeout(std::time::Duration::from_secs(5), asked)
            .await
            .expect("the wait ends with the channel")
            .unwrap();
        assert!(answer.is_none());
        assert!(t0.elapsed() < std::time::Duration::from_secs(10));
    }

    /// The two frames' wire, which both halves of one install must agree on.
    #[test]
    fn the_keep_busy_frames_have_a_stable_wire() {
        let ask = serde_json::to_value(DelegateFrame::KeepBusyAsk { id: 7, off: true }).unwrap();
        assert_eq!(
            ask,
            serde_json::json!({"t": "keep_busy_ask", "d": {"id": 7, "off": true}})
        );
        let told = serde_json::to_string(&DelegateFrame::KeepBusyTold {
            id: 7,
            info: Box::new(worker_says(true, "running")),
        })
        .unwrap();
        match serde_json::from_str::<DelegateFrame>(&told).unwrap() {
            DelegateFrame::KeepBusyTold { id, info } => {
                assert_eq!((id, info.on, info.phase.as_str()), (7, true, "running"));
            }
            other => panic!("expected a told frame, got {other:?}"),
        }
    }

    /// An unknown frame must not close the channel: a NEWER worker may send one,
    /// and an additive protocol is only additive if old readers skip it.
    #[tokio::test]
    async fn an_unknown_frame_does_not_close_the_channel() {
        let host = DelegateHost::new();
        let secret = host.mint();
        let (client, server) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(server);
        let h = host.clone();
        let task = tokio::spawn(async move { h.serve(&secret, Box::new(rd), Box::new(wr)).await });

        let (crd, mut cwr) = tokio::io::split(client);
        let mut lines = BufReader::new(crd).lines();
        let _greeting = lines.next_line().await.unwrap().expect("greeting");

        cwr.write_all(b"{\"t\":\"from_the_future\"}\n")
            .await
            .unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let pong = lines.next_line().await.unwrap().expect("still alive");
        assert!(pong.contains("\"pong\""), "got {pong}");

        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// Revocation is what stops a worker the supervisor already released from
    /// coming back — the stale-orphan class that cost two releases in P1.
    #[tokio::test]
    async fn a_revoked_secret_stops_working() {
        let host = DelegateHost::new();
        let secret = host.mint();
        host.revoke();
        let (client, server) = tokio::io::duplex(1024);
        let (rd, wr) = tokio::io::split(server);
        host.serve(&secret, Box::new(rd), Box::new(wr)).await;
        assert!(first_line(client).await.is_none());
    }

    /// A second attach is refused, not allowed to displace the first: otherwise
    /// any local process that learned the secret could knock the real worker
    /// off at will.
    #[tokio::test]
    async fn a_second_attach_is_refused_rather_than_displacing() {
        let host = DelegateHost::new();
        let secret = host.mint();

        let (client1, server1) = tokio::io::duplex(1024);
        let (rd1, wr1) = tokio::io::split(server1);
        let h = host.clone();
        let s1 = secret.clone();
        let first = tokio::spawn(async move { h.serve(&s1, Box::new(rd1), Box::new(wr1)).await });

        let (crd1, cwr1) = tokio::io::split(client1);
        let mut l1 = BufReader::new(crd1).lines();
        assert!(
            l1.next_line().await.unwrap().unwrap().contains("attached"),
            "the first attach should be greeted"
        );

        let (client2, server2) = tokio::io::duplex(1024);
        let (rd2, wr2) = tokio::io::split(server2);
        host.serve(&secret, Box::new(rd2), Box::new(wr2)).await;
        assert!(
            first_line(client2).await.is_none(),
            "the second attach must be refused, not served"
        );

        drop(cwr1);
        drop(l1);
        let _ = first.await;
    }

    #[test]
    fn secret_comparison_rejects_prefixes_and_lengths() {
        assert!(secret_eq("abc", "abc"));
        assert!(!secret_eq("abc", "ab"));
        assert!(!secret_eq("ab", "abc"));
        assert!(!secret_eq("abc", "abd"));
        assert!(!secret_eq("", "x"));
    }

    /// FR-138 P2b (R12, A2) — a delegated session is said `keepable` only to a
    /// worker that said `keep-delegated` (by equality: a near miss is not the
    /// word), only with a window open (P4-0), and never for an external
    /// session; and this build's worker says the word.
    #[tokio::test]
    async fn p2b_only_a_worker_that_says_keep_delegated_gets_keepable_sessions() {
        assert!(
            worker_features(false, false).contains(&KEEP_DELEGATED.to_string()),
            "this build's worker says it"
        );
        assert!(
            session_keepable(true, true, false),
            "a window open, a P2b worker"
        );
        assert!(!session_keepable(false, true, false), "no window open");
        assert!(
            !session_keepable(true, false, false),
            "an older worker, or none"
        );
        assert!(!session_keepable(true, true, true), "an external session");

        let host = DelegateHost::new();
        assert!(!host.worker_keeps(), "no worker");
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        async fn caps(
            cwr: &mut tokio::io::WriteHalf<tokio::io::DuplexStream>,
            lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
            features: Vec<String>,
        ) {
            let frame = DelegateFrame::WorkerCaps {
                caps: Box::new(AgentCaps::default()),
                features,
            };
            write_frame(cwr, &frame).await.unwrap();
            // The daemon reads in order: its Pong means the caps were read.
            cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
            assert!(matches!(next_frame(lines).await, DelegateFrame::Pong));
        }
        caps(&mut cwr, &mut lines, Vec::new()).await;
        assert!(!host.worker_keeps(), "an older worker says no word");
        caps(
            &mut cwr,
            &mut lines,
            vec!["keep-delegated-v2".into(), "keep".into()],
        )
        .await;
        assert!(!host.worker_keeps(), "a near miss is not the word");
        caps(&mut cwr, &mut lines, vec![KEEP_DELEGATED.to_string()]).await;
        assert!(host.worker_keeps(), "a P2b worker");
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert!(!host.worker_keeps(), "gone with its channel");
    }

    /// #3864 — a worker with no enrollment (a one-row Mac's) says
    /// `relay-consent`, and the daemon keeps the word: the road its questions
    /// take to the person's app is open only through such a worker. A worker
    /// with an enrollment (a two-row Mac's supervised half) does not say it,
    /// an older worker says nothing, a near miss is not the word, and the
    /// word goes with its channel. The account the worker was started for is
    /// kept until it is revoked.
    ///
    /// Red before #3864: no worker said the word, and the daemon dropped it
    /// as unknown.
    #[tokio::test]
    async fn a_one_row_worker_says_relay_consent_and_the_daemon_keeps_it() {
        use crate::consent_relay::RELAY_CONSENT;
        assert!(
            worker_features(true, false).contains(&RELAY_CONSENT.to_string()),
            "a worker with no enrollment says it"
        );
        assert!(
            !worker_features(false, false).contains(&RELAY_CONSENT.to_string()),
            "a worker with an enrollment does not"
        );

        let host = DelegateHost::new();
        assert!(!host.relays_consent(), "no worker");
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        for (features, relays, what) in [
            (worker_features(true, false), true, "a one-row worker"),
            (worker_features(false, false), false, "a two-row worker"),
            (Vec::new(), false, "an older worker"),
            (
                vec!["relay-consent-v2".into(), "RELAY-CONSENT".into()],
                false,
                "a near miss",
            ),
            (worker_features(true, false), true, "a one-row worker again"),
        ] {
            let frame = DelegateFrame::WorkerCaps {
                caps: Box::new(AgentCaps::default()),
                features,
            };
            write_frame(&mut cwr, &frame).await.unwrap();
            // The daemon reads in order: its Pong means the caps were read.
            cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
            assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
            assert_eq!(host.relays_consent(), relays, "{what}");
        }
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert!(!host.relays_consent(), "gone with its channel");

        assert_eq!(host.worker_uid(), None, "never started for anyone");
        *host.inner.worker_uid.lock().expect("worker uid mutex") = Some(501);
        assert_eq!(host.worker_uid(), Some(501));
        host.revoke();
        assert_eq!(host.worker_uid(), None, "gone with the worker");
    }

    /// FR-149 P1 — `consent-panel` is kept by equality, and a near miss is
    /// dropped; a worker that never said it holds no road to the panel, so
    /// the root daemon never asks it (`session_panel::ask`: `no_word`).
    #[tokio::test]
    async fn the_panel_word_is_kept_by_equality() {
        use crate::indicator::session_panel::CONSENT_PANEL;
        assert!(worker_features(true, true).contains(&CONSENT_PANEL.to_string()));
        assert!(!worker_features(true, false).contains(&CONSENT_PANEL.to_string()));
        let host = DelegateHost::new();
        assert!(!host.says_consent_panel(), "no worker");
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        for (features, says, what) in [
            (
                worker_features(true, true),
                true,
                "a worker that hosts the panel",
            ),
            (
                worker_features(true, false),
                false,
                "a worker that does not",
            ),
            (Vec::new(), false, "an older worker"),
            (
                vec![
                    "consent-panel-v2".into(),
                    "CONSENT-PANEL".into(),
                    "consent-pane".into(),
                ],
                false,
                "a near miss",
            ),
        ] {
            let frame = DelegateFrame::WorkerCaps {
                caps: Box::new(AgentCaps::default()),
                features,
            };
            write_frame(&mut cwr, &frame).await.unwrap();
            cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
            assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
            assert_eq!(host.says_consent_panel(), says, "{what}");
        }
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert!(!host.says_consent_panel(), "gone with its channel");
    }

    /// FR-149 P1 — a panel question's answer is read on the attached channel
    /// only, for its own id, within its wait: a `PanelTold` with another id
    /// is dropped, a `shown` after the wait is taken down (`PanelHide`), and
    /// the channel's end ends a wait at once.
    #[tokio::test]
    async fn a_panel_question_is_read_on_the_attached_channel_only() {
        use crate::indicator::session_panel::{Asked, PanelQuestion, PanelState};
        use std::time::Duration;
        let question = || PanelQuestion {
            title: "Remote control request".into(),
            lead: "Alice is requesting to control this device.".into(),
            detail: String::new(),
            permissions: "VIEW".into(),
            org: String::new(),
            left_ms: 30_000,
        };
        let (a, b, c, d) = (
            "414900000000000000000a01",
            "414900000000000000000a02",
            "414900000000000000000a03",
            "414900000000000000000a04",
        );
        let host = DelegateHost::new();
        // No channel: nobody to ask, at once.
        let t0 = std::time::Instant::now();
        assert_eq!(
            host.ask_panel(a, question(), Duration::from_secs(5)).await,
            Asked::NoAnswer
        );
        assert!(t0.elapsed() < Duration::from_secs(1));

        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        let h = host.clone();
        let asked =
            tokio::spawn(async move { h.ask_panel(a, question(), Duration::from_secs(5)).await });
        match next_frame(&mut lines).await {
            DelegateFrame::PanelAsk { id, question: q } => {
                assert_eq!((id.as_str(), q.left_ms), (a, 30_000));
            }
            other => panic!("expected the question, got {other:?}"),
        }
        // Another id is dropped: no wait ends on it, and its `shown` comes down.
        write_frame(
            &mut cwr,
            &DelegateFrame::PanelTold {
                id: b.into(),
                state: PanelState::Shown,
            },
        )
        .await
        .unwrap();
        match next_frame(&mut lines).await {
            DelegateFrame::PanelHide { id } => assert_eq!(id, b),
            other => panic!("expected a take-down, got {other:?}"),
        }
        write_frame(
            &mut cwr,
            &DelegateFrame::PanelTold {
                id: a.into(),
                state: PanelState::Shown,
            },
        )
        .await
        .unwrap();
        assert_eq!(asked.await.unwrap(), Asked::Told(PanelState::Shown));
        assert!(host.on_the_panel(a), "counted on the panel");
        host.hide_panel(a);
        match next_frame(&mut lines).await {
            DelegateFrame::PanelHide { id } => assert_eq!(id, a),
            other => panic!("expected a take-down, got {other:?}"),
        }
        assert!(!host.on_the_panel(a));

        // After its wait: no answer, and a late `shown` is taken down.
        assert_eq!(
            host.ask_panel(c, question(), Duration::from_millis(100))
                .await,
            Asked::NoAnswer
        );
        assert!(matches!(
            next_frame(&mut lines).await,
            DelegateFrame::PanelAsk { .. }
        ));
        write_frame(
            &mut cwr,
            &DelegateFrame::PanelTold {
                id: c.into(),
                state: PanelState::Shown,
            },
        )
        .await
        .unwrap();
        match next_frame(&mut lines).await {
            DelegateFrame::PanelHide { id } => assert_eq!(id, c),
            other => panic!("expected a take-down, got {other:?}"),
        }
        assert!(!host.on_the_panel(c));

        // The channel's end ends a wait at once.
        let h = host.clone();
        let t0 = std::time::Instant::now();
        let asked =
            tokio::spawn(async move { h.ask_panel(d, question(), Duration::from_secs(30)).await });
        assert!(matches!(
            next_frame(&mut lines).await,
            DelegateFrame::PanelAsk { .. }
        ));
        drop(cwr);
        drop(lines);
        task.await.unwrap();
        assert_eq!(asked.await.unwrap(), Asked::NoAnswer);
        assert!(t0.elapsed() < Duration::from_secs(5));
        // And with the channel gone, a `shown` can no longer arrive at all.
        assert!(host.inner.panel_asks.lock().unwrap().is_empty());
    }

    /// FR-138 P2b (review HIGH-2) — the channel ends on an I/O error, its
    /// worker gone while the daemon writes to it (EPIPE): what P2b holds for
    /// the channel ends with it all the same, as on a clean end. The attach
    /// generation moves on, each bound record hears its session end as
    /// `error` (D6), the bindings go, and the worker's word with them. Written
    /// first: before the fix only a clean end ran any of it.
    #[tokio::test]
    async fn p2b_review_a_channel_that_ends_on_a_write_error_ends_what_p2b_held() {
        let host = DelegateHost::new();
        let secret = host.mint();
        // Two pipes, one each way, so the daemon's writes can fail while its
        // reads go on: the error exit, not the clean end of a read EOF.
        let (mut to_daemon, daemon_rd) = tokio::io::duplex(4096);
        let (daemon_wr, from_daemon) = tokio::io::duplex(4096);
        let h = host.clone();
        let task = tokio::spawn(async move {
            h.serve(&secret, Box::new(daemon_rd), Box::new(daemon_wr))
                .await
        });
        let mut lines = BufReader::new(from_daemon).lines();
        assert!(matches!(
            next_frame(&mut lines).await,
            DelegateFrame::Attached { .. }
        ));
        write_frame(
            &mut to_daemon,
            &DelegateFrame::WorkerCaps {
                caps: Box::new(AgentCaps::default()),
                features: vec![KEEP_DELEGATED.to_string()],
            },
        )
        .await
        .unwrap();
        to_daemon.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
        assert!(host.worker_keeps(), "a P2b worker is attached");
        let session = bson::oid::ObjectId::new();
        let (link, mut heard) = tokio::sync::mpsc::channel(8);
        host.bind(session.to_hex(), link);
        let before = host.generation();

        // The worker is gone: the daemon's next write, the pong, is EPIPE.
        drop(lines);
        to_daemon.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        tokio::time::timeout(std::time::Duration::from_secs(5), task)
            .await
            .expect("the daemon's loop ends on the write error")
            .unwrap();

        assert_eq!(
            host.generation(),
            before + 1,
            "the attach generation moves on"
        );
        let said = heard.try_recv().ok();
        assert!(
            matches!(
                said,
                Some(ClientMsg::Terminate {
                    session_id,
                    reason: roomler_ai_remote_control::models::EndReason::Error,
                    ..
                }) if session_id == session
            ),
            "D6: the bound record's session ends as error: {said:?}"
        );
        assert!(
            !host.worker_keeps(),
            "the worker's word goes with its channel"
        );
        host.relay_upstream(ClientMsg::Ice {
            session_id: session,
            candidate: serde_json::Value::Null,
        });
        assert!(heard.try_recv().is_err(), "the binding is gone");
    }

    /// FR-138 P2b, over #3706 — one caps frame through both of the daemon's
    /// known-words filters: `keep-delegated` survives, so a P2b worker is
    /// still one (without it P2b would silently never engage), and a feature
    /// word this build does not know is dropped, a near miss of the word too,
    /// as #3706 drops a capability word it does not know.
    #[tokio::test]
    async fn p2b_the_keep_word_passes_the_workers_known_words_and_an_unknown_word_does_not() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached_worker(&host).await;
        let frame = DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps {
                record: vec!["remote".into(), "everything".into()],
                ..Default::default()
            }),
            features: vec![
                "keep-delegated-v2".into(),
                KEEP_DELEGATED.to_string(),
                "x".repeat(1 << 16),
                KEEP_DELEGATED.to_string(),
                "KEEP-DELEGATED".into(),
            ],
        };
        write_frame(&mut cwr, &frame).await.unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
        assert!(host.worker_keeps(), "the word survives the worker's words");
        assert_eq!(
            host.effective_record(),
            Some(vec!["remote".to_string()]),
            "#3706's filter acts on the same frame"
        );
        assert_eq!(
            *host
                .inner
                .worker_features
                .lock()
                .expect("worker features mutex"),
            vec![KEEP_DELEGATED.to_string()],
            "the known word, once; nothing else"
        );

        let unknown = DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps::default()),
            features: vec!["keep-delegated-v2".into(), "keep".into()],
        };
        write_frame(&mut cwr, &unknown).await.unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        assert!(matches!(next_frame(&mut lines).await, DelegateFrame::Pong));
        assert!(!host.worker_keeps(), "a near miss is not the word");
        assert!(
            host.inner
                .worker_features
                .lock()
                .expect("worker features mutex")
                .is_empty(),
            "an unknown word is dropped"
        );
        drop(cwr);
        drop(lines);
        task.await.unwrap();
    }

    /// FR-138 P2b, over #3706 — a channel #3706 closes over its line limit
    /// ends what P2b held as every other end does, because `serve` runs
    /// `records_channel_ended` after `run` however it ended: the attach
    /// generation moves on, the bound record hears its session end as
    /// `error` (D6), its binding goes, and the worker's word with it. #3706's
    /// own clear of the worker's words holds beside it.
    #[tokio::test]
    async fn p2b_a_channel_closed_over_the_line_limit_ends_what_p2b_held() {
        let host = DelegateHost::new();
        let (task, mut lines, mut cwr) = attached(&host).await;
        let caps = DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps {
                record: vec!["remote".into()],
                ..Default::default()
            }),
            features: vec![KEEP_DELEGATED.to_string()],
        };
        write_frame(&mut cwr, &caps).await.unwrap();
        cwr.write_all(b"{\"t\":\"ping\"}\n").await.unwrap();
        let pong = lines.next_line().await.unwrap().unwrap();
        assert!(pong.contains("\"pong\""), "got {pong}");
        assert!(host.worker_keeps(), "a P2b worker is attached");
        let session = bson::oid::ObjectId::new();
        let (link, mut heard) = tokio::sync::mpsc::channel(8);
        host.bind(session.to_hex(), link);
        let before = host.generation();

        let writer = tokio::spawn(async move {
            let _ = cwr.write_all(&vec![b' '; DELEGATE_LINE_MAX + 1]).await;
            cwr
        });
        assert_eq!(lines.next_line().await.unwrap(), None, "closed");
        task.await.unwrap();

        assert_eq!(
            host.generation(),
            before + 1,
            "the attach generation moves on"
        );
        let said = heard.try_recv().ok();
        assert!(
            matches!(
                said,
                Some(ClientMsg::Terminate {
                    session_id,
                    reason: roomler_ai_remote_control::models::EndReason::Error,
                    ..
                }) if session_id == session
            ),
            "D6: the bound record's session ends as error: {said:?}"
        );
        assert!(
            !host.worker_keeps(),
            "the worker's word goes with its channel"
        );
        assert_eq!(host.effective_record(), None, "#3706's clear holds");
        host.relay_upstream(ClientMsg::Ice {
            session_id: session,
            candidate: serde_json::Value::Null,
        });
        assert!(heard.try_recv().is_err(), "the binding is gone");
        drop(writer);
    }
}

#[cfg(all(test, unix))]
mod socket_tests {
    use super::*;
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    /// The socket's mode and ownership ARE an authorisation gate — the secret
    /// stops another process of the same user, and these stop every other user.
    /// A future change that widened them would look like a permissions tidy-up
    /// in review, so they are asserted.
    #[tokio::test]
    async fn the_socket_is_0600_and_the_directory_is_traversable_only() {
        let tmp = std::env::temp_dir().join(format!("roomler-deleg-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let host = DelegateHost::new();
        let uid = unsafe { libc::getuid() };
        host.listen_in(&tmp, uid).expect("listen");

        let dir_mode = std::fs::metadata(&tmp).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            dir_mode, 0o711,
            "directory must be traversable, not listable"
        );

        let sock = tmp.join(format!("{uid}.sock"));
        let md = std::fs::metadata(&sock).unwrap();
        assert_eq!(
            md.permissions().mode() & 0o777,
            0o600,
            "socket must be 0600"
        );
        assert_eq!(md.uid(), uid, "socket must belong to the worker's user");

        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// End to end over a real unix socket: the right secret is greeted, and a
    /// wrong one gets a close with no bytes — the property the whole design
    /// rests on, exercised through the actual transport rather than in-process.
    #[tokio::test]
    async fn a_real_connection_is_greeted_or_silently_closed() {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let tmp = std::env::temp_dir().join(format!("roomler-deleg-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let host = DelegateHost::new();
        let uid = unsafe { libc::getuid() };
        let secret = host.mint();
        host.listen_in(&tmp, uid).expect("listen");
        let sock = tmp.join(format!("{uid}.sock"));

        // Wrong secret: closed, no bytes.
        let mut bad = tokio::net::UnixStream::connect(&sock).await.unwrap();
        bad.write_all(
            b"not-the-secret
",
        )
        .await
        .unwrap();
        let (brd, _bwr) = tokio::io::split(bad);
        assert!(
            BufReader::new(brd)
                .lines()
                .next_line()
                .await
                .unwrap()
                .is_none(),
            "a wrong secret must get no bytes at all"
        );

        // Right secret: greeted.
        let mut good = tokio::net::UnixStream::connect(&sock).await.unwrap();
        good.write_all(
            format!(
                "{secret}
"
            )
            .as_bytes(),
        )
        .await
        .unwrap();
        let (grd, _gwr) = tokio::io::split(good);
        let greeting = BufReader::new(grd).lines().next_line().await.unwrap();
        assert!(
            greeting.is_some_and(|g| g.contains("attached")),
            "the right secret must be greeted"
        );

        host.revoke();
        assert!(!sock.exists(), "revoke must unlink the socket");
        let _ = std::fs::remove_dir_all(&tmp);
    }
}

/// The serde tag of a `ServerMsg`, for logs.
pub fn server_msg_kind(msg: &ServerMsg) -> String {
    serde_json::to_value(msg)
        .ok()
        .and_then(|v| v.get("t").and_then(|t| t.as_str()).map(String::from))
        .unwrap_or_else(|| "?".into())
}

/// The serde tag of a `ClientMsg`, for logs — a refusal that does not say WHAT
/// was refused is a refusal nobody can act on.
fn msg_kind(msg: &ClientMsg) -> String {
    serde_json::to_value(msg)
        .ok()
        .and_then(|v| v.get("t").and_then(|t| t.as_str()).map(String::from))
        .unwrap_or_else(|| "?".into())
}

/// FR-43 P2b-2 — the delegation channel, if the session was built on it. The
/// channel is the whole connection's, and a worker also serves its own sessions
/// under its own row, so `built_on` (the session's own sender, [`crate::peer`]'s
/// seam) tells them apart. With no session held, the channel, as ever.
pub fn delegation_for_session<'a>(
    delegated: Option<&'a tokio::sync::mpsc::Sender<ClientMsg>>,
    built_on: Option<&tokio::sync::mpsc::Sender<ClientMsg>>,
) -> Option<&'a tokio::sync::mpsc::Sender<ClientMsg>> {
    delegated.filter(|tx| built_on.is_none_or(|own| own.same_channel(tx)))
}

#[cfg(test)]
mod routing_tests {
    use super::*;
    use roomler_ai_remote_control::models::EndReason;

    fn oid() -> bson::oid::ObjectId {
        bson::oid::ObjectId::new()
    }

    /// #3245 — what a device end says about a session takes the road the session
    /// was built on: `delegated.unwrap_or(outbound_tx).clone()`.
    #[test]
    fn a_session_says_its_end_on_the_road_it_was_built_on() {
        let (channel, _keep_channel) = tokio::sync::mpsc::channel::<ClientMsg>(1);
        let (own_ws, _keep_own_ws) = tokio::sync::mpsc::channel::<ClientMsg>(1);
        assert!(
            delegation_for_session(None, Some(&own_ws)).is_none(),
            "every host that is not a worker"
        );
        assert!(
            delegation_for_session(Some(&channel), Some(&own_ws)).is_none(),
            "a worker's own session, on its own row"
        );
        let built_on_it = channel.clone();
        assert!(
            delegation_for_session(Some(&channel), Some(&built_on_it)).is_some(),
            "a delegated session"
        );
        assert!(
            delegation_for_session(Some(&channel), None).is_some(),
            "no session held"
        );
    }

    /// The five that make a remote-desktop session, and nothing else.
    ///
    /// This test is the guard the compiler is NOT providing: `delegable_inbound`
    /// ends in a catch-all, deliberately (see its docs), so widening the
    /// whitelist is a one-line edit that would read in review as "support the
    /// new message". Anything added here should be justified in the same breath.
    #[test]
    fn only_rc_session_messages_reach_the_worker() {
        assert!(delegable_inbound(&ServerMsg::SdpOffer {
            session_id: oid(),
            sdp: String::new(),
            ice_servers: Vec::new(),
            extauth_mac: None,
            peer_auth: None,
        }));
        assert!(delegable_inbound(&ServerMsg::Ice {
            session_id: oid(),
            candidate: serde_json::Value::Null,
        }));
        assert!(delegable_inbound(&ServerMsg::Terminate {
            session_id: oid(),
            reason: EndReason::ControllerHangup,
            limit: None,
        }));

        // The device's authority must never cross the boundary. A sample, not
        // the whole complement — the catch-all covers the rest, and each of
        // these would be a distinct escalation.
        assert!(!delegable_inbound(&ServerMsg::UpdateNow {
            pin: None,
            deadline_secs: None,
            push_id: None,
        }));
    }

    /// The daemon's WS is the DEVICE's identity: anything the worker can put on
    /// it, it says as the device. The more security-relevant direction.
    #[test]
    fn a_worker_may_only_answer_for_its_own_session() {
        assert!(delegable_outbound(&ClientMsg::SdpAnswer {
            session_id: oid(),
            sdp: String::new(),
            extauth_mac: None,
            peer_auth: None,
            peer_auth_verdict: None,
        }));
        assert!(delegable_outbound(&ClientMsg::Ice {
            session_id: oid(),
            candidate: serde_json::Value::Null,
        }));
        // FR-27 P10 — the banner's Disconnect on a supervised Mac is answered
        // by the WORKER (the session lives there), as `host_disconnect`.
        assert!(delegable_outbound(&ClientMsg::Terminate {
            session_id: oid(),
            reason: EndReason::HostDisconnect,
            limit: None,
        }));

        // Consent is the interesting refusal: FR-27 put the decision in the
        // DAEMON and the prompt on the companion surface, so a worker emitting
        // a verdict would be answering a question it was never asked.
        assert!(!delegable_outbound(&ClientMsg::Consent {
            session_id: oid(),
            granted: true,
            reason: None,
        }));
    }

    /// A refused message must be identifiable in the log — a refusal that does
    /// not say WHAT was refused is one nobody can act on.
    #[test]
    fn refusals_name_the_message() {
        let k = msg_kind(&ClientMsg::Terminate {
            session_id: oid(),
            reason: EndReason::AgentHangup,
            limit: None,
        });
        assert!(!k.is_empty() && k != "?", "got {k}");
    }

    /// FR-138 P2b (R2, A1) — while the daemon's table keeps (P4-0), a delegable
    /// message about a session the daemon's own table holds is the daemon's,
    /// and never crosses to a worker that attached since: its `Terminate` or
    /// `Ice` would go to a process that never held the peer.
    #[test]
    fn p2b_a_session_the_daemon_holds_is_served_there_with_the_switch_on() {
        assert!(
            served_by_daemon(true, true),
            "a daemon-held session's Terminate or Ice never crosses"
        );
        assert!(
            !served_by_daemon(true, false),
            "a session the daemon does not hold crosses as before"
        );
    }

    /// FR-138 P2b (a6's amendment) — with the switch off the gate is today's: a
    /// `Terminate` for a session the daemon holds still crosses, as on master.
    /// A guard, so it passes before the implementation and after it (P4-0 too).
    #[test]
    fn p2b_with_the_switch_off_the_gate_is_todays() {
        assert!(!served_by_daemon(false, true), "off, it still crosses");
        assert!(!served_by_daemon(false, false));
    }

    /// FR-138 P2b (R23, B4) — the daemon's orders go to the worker's orders
    /// lane, which is served wherever its loop waits; params and rc messages
    /// keep their one ordered inbound lane, and liveness stays in the attach
    /// loop.
    #[test]
    fn p2b_the_daemons_orders_go_to_their_own_lane_and_the_rest_as_before() {
        let id = oid().to_hex();
        let lane = worker_lane(DelegateFrame::Detached {
            sessions: vec![id.clone()],
            exit: "read_error".into(),
            netchange: false,
            keep_ms: 60_000,
        });
        assert!(
            matches!(
                lane,
                WorkerLane::Order(WorkerOrder::Detached { ref sessions, keep_ms: 60_000, .. })
                    if *sessions == vec![id.clone()]
            ),
            "Detached: {lane:?}"
        );
        let lane = worker_lane(DelegateFrame::Resumed {
            session_id: id.clone(),
        });
        assert!(
            matches!(lane, WorkerLane::Order(WorkerOrder::Resumed { ref session_id }) if *session_id == id),
            "Resumed: {lane:?}"
        );
        let lane = worker_lane(DelegateFrame::Close {
            session_id: id.clone(),
            reason: "deadline".into(),
        });
        assert!(
            matches!(lane, WorkerLane::Order(WorkerOrder::Close { ref reason, .. }) if reason == "deadline"),
            "Close: {lane:?}"
        );
        let lane = worker_lane(DelegateFrame::ToWorker {
            msg: Box::new(ServerMsg::Ice {
                session_id: oid(),
                candidate: serde_json::Value::Null,
            }),
        });
        assert!(
            matches!(lane, WorkerLane::Inbound(WorkerInbound::Msg(_))),
            "an rc message: {lane:?}"
        );
        assert!(
            matches!(
                worker_lane(DelegateFrame::Ping),
                WorkerLane::Here(DelegateFrame::Ping)
            ),
            "liveness stays in the attach loop"
        );
    }

    /// FR-138 P2b (review HIGH-1) — the server's end of a session the daemon
    /// keeps a record of travels the worker's ORDERS lane, which the worker
    /// serves wherever its loop waits, its own socket's dial, hello and every
    /// backoff included. The inbound lane, where the `Terminate` beside it
    /// waits, is read only once that socket is up. Its wire is stable, and a
    /// frame with no limit parses. Written first: before the fix it went to
    /// the attach loop, which skips it.
    #[test]
    fn p2b_review_the_daemons_end_takes_the_orders_lane() {
        use serde_json::json;
        let id = oid().to_hex();
        let frame = DelegateFrame::Ended {
            session_id: id.clone(),
            reason: EndReason::IdleTimeout,
            limit: Some("max_duration".into()),
        };
        assert_eq!(
            serde_json::to_value(&frame).ok(),
            Some(json!({"t": "ended", "d": {
                "session_id": id, "reason": "idle_timeout", "limit": "max_duration"
            }})),
            "its wire"
        );
        let bare = serde_json::from_value::<DelegateFrame>(json!({"t": "ended", "d": {
            "session_id": id, "reason": "admin_terminated"
        }}))
        .ok();
        assert!(
            matches!(
                bare,
                Some(DelegateFrame::Ended {
                    reason: EndReason::AdminTerminated,
                    limit: None,
                    ..
                })
            ),
            "no limit: {bare:?}"
        );
        let lane = worker_lane(frame);
        assert!(
            matches!(
                lane,
                WorkerLane::Order(WorkerOrder::Ended {
                    ref session_id,
                    reason: EndReason::IdleTimeout,
                    ref limit,
                }) if *session_id == id && limit.as_deref() == Some("max_duration")
            ),
            "the orders lane: {lane:?}"
        );
    }
}

#[cfg(test)]
mod role_tests {
    use super::*;

    fn worker() -> Delegation {
        let (_in_tx, in_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        Delegation::Worker(WorkerLink {
            inbound: in_rx,
            outbound: out_tx,
            orders: None,
        })
    }

    /// A process is the supervising DAEMON or the supervised WORKER, never
    /// both. The enum makes "both" unrepresentable; these assert that the
    /// accessors agree, so a future refactor cannot quietly hand a worker the
    /// daemon's channel — which would let it delegate rc messages to itself.
    #[test]
    fn a_process_is_one_role_or_neither() {
        let mut off = Delegation::Off;
        assert!(off.host().is_none());
        assert!(off.worker_mut().is_none());

        let mut daemon = Delegation::Daemon(DelegateHost::new());
        assert!(daemon.host().is_some());
        assert!(
            daemon.worker_mut().is_none(),
            "the daemon must never look like a worker"
        );

        let mut w = worker();
        assert!(
            w.host().is_none(),
            "a worker must never hold the daemon's channel"
        );
        assert!(w.worker_mut().is_some());
    }

    /// The worker's two ends are split so the receiver can be polled while the
    /// sender is lent to a session — the borrow shape `connect_once` needs.
    #[tokio::test]
    async fn the_worker_ends_carry_messages_in_both_directions() {
        let (in_tx, in_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(4);
        let mut role = Delegation::Worker(WorkerLink {
            inbound: in_rx,
            outbound: out_tx,
            orders: None,
        });
        let sid = bson::oid::ObjectId::new();
        in_tx
            .send(WorkerInbound::Msg(Box::new(ServerMsg::Ice {
                session_id: sid,
                candidate: serde_json::Value::Null,
            })))
            .await
            .unwrap();

        let (rx, tx) = role.worker_mut().expect("worker");
        let got = match rx.recv().await.expect("inbound") {
            WorkerInbound::Msg(m) => *m,
            other => panic!("expected a message, got {other:?}"),
        };
        assert!(
            delegable_inbound(&got),
            "only delegable kinds should arrive"
        );
        tx.send(ClientMsg::SdpAnswer {
            session_id: sid,
            sdp: "v=0".into(),
            extauth_mac: None,
            peer_auth: None,
            peer_auth_verdict: None,
        })
        .await
        .unwrap();
        let back = out_rx.recv().await.expect("outbound");
        assert!(
            delegable_outbound(&back),
            "a reply must be one the daemon will relay"
        );
    }
}

#[cfg(test)]
mod params_tests {
    use super::*;

    /// The bug this frame exists for, stated as a test.
    ///
    /// `Request` resolves a session's parameters; `SdpOffer` consumes them.
    /// Delegating only the latter left the worker defaulting `transport` to
    /// `None` — the legacy RTP track — while the browser read the
    /// `video-bytes` data channel it had negotiated. 13 MB encoded, nothing
    /// rendered, and input still working because it rides its own channel.
    ///
    /// So the value that must survive the crossing is `Some("data-channel-…")`
    /// staying `Some`, distinct from a session that genuinely negotiated the
    /// track path.
    #[test]
    fn the_negotiated_transport_survives_the_crossing() {
        let params = SessionParams {
            session_id: bson::oid::ObjectId::new().to_hex(),
            codec: "h264".into(),
            transport: Some("data-channel-h264".into()),
            chroma: None,
            chunk_framing: false,
            audio: true,
            permissions: roomler_ai_remote_control::permissions::Permissions::all(),
            controller_name: "someone".into(),
            input_mode: None,
            asking_org: None,
            record: None,
            rc_overlay: None,
            idle_secs: None,
            lock_on_end: None,
            media_legacy: None,
            keepable: false,
        };
        let wire = serde_json::to_string(&DelegateFrame::SessionParams(Box::new(params)))
            .expect("serialises");
        let back: DelegateFrame = serde_json::from_str(&wire).expect("round-trips");
        match back {
            DelegateFrame::SessionParams(p) => {
                assert_eq!(
                    p.transport.as_deref(),
                    Some("data-channel-h264"),
                    "a dropped transport is a black screen with a healthy log"
                );
                assert!(p.audio, "audio negotiation must not silently default off");
                assert!(
                    p.permissions
                        .contains(roomler_ai_remote_control::permissions::Permissions::FILES),
                    "permissions must not silently default: the FILES denial is                      how this bug first showed"
                );
            }
            other => panic!("expected SessionParams, got {other:?}"),
        }
    }

    /// FR-135 §7.1 — the daemon's `rc_media_legacy` entries cross with the
    /// session, absent when there are none, and a frame from a daemon older
    /// than the field still parses, as `None`.
    #[test]
    fn the_daemons_media_legacy_entries_cross_and_an_older_frame_parses() {
        let mut p = SessionParams {
            session_id: bson::oid::ObjectId::new().to_hex(),
            codec: "h264".into(),
            transport: None,
            chroma: None,
            chunk_framing: false,
            audio: false,
            permissions: roomler_ai_remote_control::permissions::Permissions::empty(),
            controller_name: "someone".into(),
            input_mode: None,
            asking_org: None,
            record: None,
            rc_overlay: None,
            idle_secs: None,
            lock_on_end: None,
            media_legacy: Some("media_plan".into()),
            keepable: false,
        };
        let wire = serde_json::to_string(&p).unwrap();
        let back: SessionParams = serde_json::from_str(&wire).unwrap();
        assert_eq!(back.media_legacy.as_deref(), Some("media_plan"));
        p.media_legacy = None;
        let wire = serde_json::to_string(&p).unwrap();
        assert!(!wire.contains("media_legacy"), "{wire}");
        let older: SessionParams = serde_json::from_str(&wire).unwrap();
        assert_eq!(older.media_legacy, None);
    }

    /// `None` is a real negotiated value (the legacy track), not "unset" — so a
    /// future refactor must not collapse it with a missing field.
    #[test]
    fn an_absent_transport_is_distinguishable_from_a_present_one() {
        let mut p = SessionParams {
            session_id: bson::oid::ObjectId::new().to_hex(),
            codec: "h264".into(),
            transport: None,
            chroma: None,
            chunk_framing: false,
            audio: false,
            permissions: roomler_ai_remote_control::permissions::Permissions::empty(),
            controller_name: String::new(),
            input_mode: None,
            asking_org: None,
            record: None,
            rc_overlay: None,
            idle_secs: None,
            lock_on_end: None,
            media_legacy: None,
            keepable: false,
        };
        let track = serde_json::to_string(&p).unwrap();
        p.transport = Some("data-channel-h264".into());
        let dc = serde_json::to_string(&p).unwrap();
        assert_ne!(track, dc, "the two transports must not serialise alike");
    }

    fn params(
        session_id: &str,
        permissions: roomler_ai_remote_control::permissions::Permissions,
    ) -> SessionParams {
        SessionParams {
            session_id: session_id.to_string(),
            codec: "h264".into(),
            transport: None,
            chroma: None,
            chunk_framing: false,
            audio: false,
            permissions,
            controller_name: String::new(),
            input_mode: None,
            asking_org: None,
            record: None,
            rc_overlay: None,
            idle_secs: None,
            lock_on_end: None,
            media_legacy: None,
            keepable: false,
        }
    }

    /// #1882 — the worker runs no overlay, so the daemon's overlay blocks must
    /// cross WITH the decision: without them a supervised Mac's worker would
    /// read its own `utunN` address as foreign and offer it again. A frame
    /// from an older daemon carries neither and reads as off.
    #[test]
    fn the_overlay_decision_and_its_blocks_cross_and_absent_reads_off() {
        let mut p = params(
            &bson::oid::ObjectId::new().to_hex(),
            roomler_ai_remote_control::permissions::Permissions::all(),
        );
        // FR-128 — `auto` and its hints cross too: the GUI worker builds the
        // peer, so it makes the session's decision at the offer.
        p.rc_overlay = Some(crate::rc_overlay::RcOverlay {
            allow: false,
            auto: true,
            viewers: vec!["100.65.4.33".parse().unwrap()],
            far_turn: Some(false),
            v4_nets: vec![(std::net::Ipv4Addr::new(100, 65, 4, 0), 22)],
            ..Default::default()
        });
        let wire = serde_json::to_string(&DelegateFrame::SessionParams(Box::new(p.clone())))
            .expect("serialises");
        match serde_json::from_str::<DelegateFrame>(&wire).expect("round-trips") {
            DelegateFrame::SessionParams(back) => assert_eq!(back.rc_overlay, p.rc_overlay),
            other => panic!("expected SessionParams, got {other:?}"),
        }
        // FR-148 P4 — in rank mode an `on` session's switch and blocks cross
        // too: the worker ranks on the daemon's blocks.
        p.rc_overlay = Some(crate::rc_overlay::RcOverlay::resolve_ranked(
            true,
            None,
            crate::rc_overlay::RankMode::Prio,
            vec![(std::net::Ipv4Addr::new(100, 65, 4, 0), 22)],
        ));
        let wire = serde_json::to_string(&DelegateFrame::SessionParams(Box::new(p.clone())))
            .expect("serialises");
        assert!(wire.contains(r#""carrier_rank":"prio""#), "{wire}");
        match serde_json::from_str::<DelegateFrame>(&wire).expect("round-trips") {
            DelegateFrame::SessionParams(back) => assert_eq!(back.rc_overlay, p.rc_overlay),
            other => panic!("expected SessionParams, got {other:?}"),
        }

        p.rc_overlay = None;
        let older = serde_json::to_string(&p).unwrap();
        assert!(!older.contains("rc_overlay"), "{older}");
        let back: SessionParams = serde_json::from_str(&older).unwrap();
        assert!(!back.rc_overlay.unwrap_or_default().allow);
    }

    /// #3359 — the worker's half. A session the daemon handed while its
    /// footprint was still empty (requested before the overlay knew its
    /// blocks) keeps the overlay address out of every filter once the daemon's
    /// push has landed in the worker: the worker records what it is told, and
    /// each filter reads the footprint as it stands, not only the copy the
    /// session carried.
    #[test]
    fn a_session_handed_an_empty_footprint_filters_once_the_push_lands() {
        // Process-global: asserts only on a block this test owns.
        let mut p = params(
            &bson::oid::ObjectId::new().to_hex(),
            roomler_ai_remote_control::permissions::Permissions::all(),
        );
        p.rc_overlay = Some(crate::rc_overlay::RcOverlay::resolve_ranked(
            false,
            None,
            crate::rc_overlay::RankMode::Off,
            Vec::new(),
        ));
        let wire = serde_json::to_string(&DelegateFrame::SessionParams(Box::new(p))).unwrap();
        let handed = match worker_lane(serde_json::from_str(&wire).unwrap()) {
            WorkerLane::Inbound(WorkerInbound::Params(p)) => {
                p.rc_overlay.expect("the decision crossed")
            }
            other => panic!("expected the params on the inbound lane, got {other:?}"),
        };
        assert!(!handed.allow && handed.v4_nets.is_empty(), "{handed:?}");

        // The daemon's push as the worker reads it off the channel, and what
        // the worker's attach loop does with it (`delegate_worker`).
        let block = (std::net::Ipv4Addr::new(100, 72, 16, 0), 22);
        let push = serde_json::to_string(&DelegateFrame::OverlayFootprint {
            v4_nets: vec![block],
        })
        .unwrap();
        match worker_lane(serde_json::from_str(&push).unwrap()) {
            WorkerLane::Here(DelegateFrame::OverlayFootprint { v4_nets }) => {
                tunnel_core::overlay_footprint::note_v4_blocks(&v4_nets);
            }
            other => panic!("expected the footprint on the attach loop's lane, got {other:?}"),
        }
        assert_eq!(
            crate::rc_overlay::four_filters(&handed, "100.72.16.7"),
            [false; 4],
            "the overlay address, in keeps_local, keeps_remote_candidate, strip_sdp and ice_servers"
        );
        assert_eq!(
            crate::rc_overlay::four_filters(&handed, "100.73.9.9"),
            [true; 4],
            "an address in no recorded block"
        );
    }

    /// FR-85 P1e-mac — the record context crosses intact, and a frame from a
    /// daemon older than it (no `record` at all) still parses, as a session
    /// with no record context: its channel refuses `unavailable`, as before.
    #[test]
    fn the_record_context_crosses_and_an_older_frame_still_parses() {
        let mut p = params(
            &bson::oid::ObjectId::new().to_hex(),
            roomler_ai_remote_control::permissions::Permissions::all(),
        );
        let old_wire = serde_json::to_string(&DelegateFrame::SessionParams(Box::new(p.clone())))
            .expect("serialises");
        assert!(
            !old_wire.contains("record\""),
            "an absent context adds nothing to the wire: {old_wire}"
        );
        match serde_json::from_str::<DelegateFrame>(&old_wire).expect("parses") {
            DelegateFrame::SessionParams(back) => assert_eq!(back.record, None),
            other => panic!("expected SessionParams, got {other:?}"),
        }

        let controller = bson::oid::ObjectId::new().to_hex();
        p.record = Some(DelegatedRecord {
            controller_user_id: controller.clone(),
            prompt_window_ms: Some(30_000),
        });
        let wire =
            serde_json::to_string(&DelegateFrame::SessionParams(Box::new(p))).expect("serialises");
        match serde_json::from_str::<DelegateFrame>(&wire).expect("parses") {
            DelegateFrame::SessionParams(back) => assert_eq!(
                back.record,
                Some(DelegatedRecord {
                    controller_user_id: controller,
                    prompt_window_ms: Some(30_000),
                }),
                "a dropped window would record a host-consented session without asking"
            ),
            other => panic!("expected SessionParams, got {other:?}"),
        }
    }

    /// FR-85 AC7 — the supervised Mac's relay is one of the ways into a remote
    /// recording, and it carries no sound choice at all: who is recording,
    /// and the prompt window. The controller's computer-audio choice reaches
    /// the worker over the `record` channel, whose start has no microphone
    /// (`recording::remote`), and the worker starts it with `start_remote`,
    /// which has no microphone parameter. A `microphone` written into this
    /// frame is dropped on the worker's side.
    #[test]
    fn the_mac_relay_carries_no_sound_choice() {
        let smuggled = serde_json::json!({
            "controller_user_id": bson::oid::ObjectId::new().to_hex(),
            "prompt_window_ms": 30_000,
            "microphone": true,
            "audio": true,
        });
        let r: DelegatedRecord = serde_json::from_value(smuggled).unwrap();
        let back = serde_json::to_value(&r).unwrap();
        let mut keys: Vec<&str> = back
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(keys, ["controller_user_id", "prompt_window_ms"], "{back}");
    }

    fn activity(session_id: bson::oid::ObjectId) -> ClientMsg {
        ClientMsg::RecordingActivity {
            session_id,
            kind: roomler_ai_remote_control::models::RecordingActivityKind::Started,
            name: None,
            bytes: None,
            duration_ms: None,
            reason: None,
        }
    }

    /// FR-85 P1e-mac — the worker may report recording activity ONLY about a
    /// session the daemon handed it with `RECORD`. Anything else is the
    /// device's own account of itself, forged by an unprivileged process.
    /// A worker "attached" the way `run` attaches one: its queue set. Deep
    /// enough for the bound test, and held so a send is never refused full.
    fn attach_worker(host: &DelegateHost) -> tokio::sync::mpsc::Receiver<DelegateFrame> {
        let (tx, rx) = tokio::sync::mpsc::channel(RECORD_SESSIONS_KEPT * 2);
        *host.inner.to_worker.lock().unwrap() = Some(tx);
        rx
    }

    fn hand_over(
        host: &DelegateHost,
        id: bson::oid::ObjectId,
        permissions: roomler_ai_remote_control::permissions::Permissions,
    ) -> bool {
        host.send_params(
            None,
            DelegateFrame::SessionParams(Box::new(params(&id.to_hex(), permissions))),
        )
    }

    #[test]
    fn only_a_session_handed_over_with_record_may_report_recording_activity() {
        use roomler_ai_remote_control::permissions::Permissions;
        let host = DelegateHost::new();
        let _worker = attach_worker(&host);
        let (recorded, watched, never) = (
            bson::oid::ObjectId::new(),
            bson::oid::ObjectId::new(),
            bson::oid::ObjectId::new(),
        );
        assert!(hand_over(
            &host,
            recorded,
            Permissions::VIEW | Permissions::RECORD
        ));
        assert!(hand_over(
            &host,
            watched,
            Permissions::VIEW | Permissions::INPUT
        ));

        assert!(host.records_session_of(&activity(recorded)));
        assert!(
            !host.records_session_of(&activity(watched)),
            "a session without RECORD has no recording to report"
        );
        assert!(
            !host.records_session_of(&activity(never)),
            "a session this daemon never handed over"
        );
        assert!(
            !host.records_session_of(&ClientMsg::Terminate {
                session_id: recorded,
                reason: roomler_ai_remote_control::models::EndReason::AgentHangup,
                limit: None,
            }),
            "only RecordingActivity rides this admission"
        );
        assert!(
            !delegable_outbound(&activity(recorded)),
            "the whitelist itself stays pure"
        );
    }

    /// The memory is bounded, oldest out first, and a session handed over
    /// twice is noted once.
    #[test]
    fn the_record_session_memory_is_bounded() {
        use roomler_ai_remote_control::permissions::Permissions;
        let host = DelegateHost::new();
        let _worker = attach_worker(&host);
        let first = bson::oid::ObjectId::new();
        for id in std::iter::once(first)
            .chain((0..RECORD_SESSIONS_KEPT).map(|_| bson::oid::ObjectId::new()))
        {
            assert!(hand_over(&host, id, Permissions::RECORD));
        }
        assert!(
            !host.records_session_of(&activity(first)),
            "the oldest fell out"
        );
        let held = host.inner.record_sessions.lock().unwrap().len();
        assert_eq!(held, RECORD_SESSIONS_KEPT);
        let last = host
            .inner
            .record_sessions
            .lock()
            .unwrap()
            .back()
            .cloned()
            .unwrap();
        host.send_params(
            None,
            DelegateFrame::SessionParams(Box::new(params(&last, Permissions::RECORD))),
        );
        assert_eq!(
            host.inner.record_sessions.lock().unwrap().len(),
            RECORD_SESSIONS_KEPT
        );
    }

    /// Review finding — "noted" means DELIVERED: with no worker attached (or
    /// a queue that refuses), no worker can have a recording of the session,
    /// so nobody may report on it.
    #[test]
    fn a_session_no_worker_received_is_not_noted() {
        use roomler_ai_remote_control::permissions::Permissions;
        let host = DelegateHost::new();
        let sid = bson::oid::ObjectId::new();
        assert!(
            !hand_over(&host, sid, Permissions::VIEW | Permissions::RECORD),
            "nobody attached: the params went nowhere"
        );
        assert!(!host.records_session_of(&activity(sid)));

        // A full queue drops them too.
        let (tx, _rx) = tokio::sync::mpsc::channel(1);
        tx.try_send(DelegateFrame::Ping).unwrap();
        *host.inner.to_worker.lock().unwrap() = Some(tx);
        assert!(!hand_over(
            &host,
            sid,
            Permissions::VIEW | Permissions::RECORD
        ));
        assert!(!host.records_session_of(&activity(sid)));
    }

    /// Review finding — a revoked worker's sessions are forgotten, so the
    /// next worker (another console user, after a switch) cannot report on
    /// them.
    #[test]
    fn revoking_the_worker_forgets_what_it_was_handed() {
        use roomler_ai_remote_control::permissions::Permissions;
        let host = DelegateHost::new();
        let _worker = attach_worker(&host);
        let sid = bson::oid::ObjectId::new();
        assert!(hand_over(&host, sid, Permissions::RECORD));
        assert!(host.records_session_of(&activity(sid)));
        assert!(host.owner_of_reply(&activity(sid)).is_some());
        host.revoke();
        assert!(
            !host.records_session_of(&activity(sid)),
            "a replaced worker's sessions must not be reportable by the next one"
        );
        // FR-43 P3b — nor is which org handed them over remembered.
        assert!(host.owner_of_reply(&activity(sid)).is_none());
    }

    /// Review finding — the relay itself, end to end: a handed-over RECORD
    /// session's activity reaches the control WS; anyone else's does not; and
    /// a whitelisted message still passes (the positive control of the relay).
    /// Without this, `relay_upstream` could stop consulting the admission and
    /// every other test here would stay green.
    #[test]
    fn the_relay_puts_only_a_handed_over_sessions_activity_on_the_ws() {
        use roomler_ai_remote_control::permissions::Permissions;
        let host = DelegateHost::new();
        let _worker = attach_worker(&host);
        let (ws_tx, mut ws_rx) = tokio::sync::mpsc::channel::<ClientMsg>(8);
        host.set_outbound(None, ws_tx);
        let (recorded, other) = (bson::oid::ObjectId::new(), bson::oid::ObjectId::new());
        assert!(hand_over(
            &host,
            recorded,
            Permissions::VIEW | Permissions::RECORD
        ));

        host.relay_upstream(activity(recorded));
        match ws_rx.try_recv() {
            Ok(ClientMsg::RecordingActivity { session_id, .. }) => assert_eq!(session_id, recorded),
            other => panic!("the handed-over session's activity must reach the WS, got {other:?}"),
        }
        host.relay_upstream(activity(other));
        assert!(
            ws_rx.try_recv().is_err(),
            "another session's activity must be dropped"
        );
        host.relay_upstream(ClientMsg::Terminate {
            session_id: recorded,
            reason: roomler_ai_remote_control::models::EndReason::AgentHangup,
            limit: None,
        });
        assert!(
            matches!(ws_rx.try_recv(), Ok(ClientMsg::Terminate { .. })),
            "the relay still carries the whitelist"
        );
    }

    /// FR-85 P1e-mac — while a worker is attached the DEVICE advertises the
    /// worker's `record` caps (it is the half that records); with none, the
    /// caller keeps its own; and an older worker's empty list advertises
    /// nothing rather than something it cannot serve.
    #[test]
    fn the_device_advertises_the_attached_workers_record_caps() {
        let host = DelegateHost::new();
        assert_eq!(
            host.effective_record(),
            None,
            "no worker: nothing to override"
        );
        let caps = AgentCaps {
            record: vec!["available".into(), "remote".into()],
            ..Default::default()
        };
        *host.inner.worker_caps.lock().unwrap() = Some(caps);
        assert_eq!(
            host.effective_record(),
            Some(vec!["available".to_string(), "remote".to_string()])
        );
        *host.inner.worker_caps.lock().unwrap() = Some(AgentCaps::default());
        assert_eq!(
            host.effective_record(),
            Some(Vec::new()),
            "an older worker says nothing, and so does the device"
        );
    }

    /// FR-97 P2c — the same for Remote Apps: the worker serves `rc:apps.*`
    /// (the session's control channel ends on its peer), so while one is
    /// attached the DEVICE advertises the worker's words; and a worker older
    /// than P2c, which sends none, makes the device advertise none.
    #[test]
    fn the_device_advertises_the_attached_workers_apps_words() {
        let host = DelegateHost::new();
        assert_eq!(
            host.effective_apps(),
            None,
            "no worker: nothing to override"
        );
        let words = vec![
            "status".to_string(),
            "list".to_string(),
            "focus".to_string(),
            "launch".to_string(),
        ];
        *host.inner.worker_caps.lock().unwrap() = Some(AgentCaps {
            apps: words.clone(),
            ..Default::default()
        });
        assert_eq!(host.effective_apps(), Some(words));
        *host.inner.worker_caps.lock().unwrap() = Some(AgentCaps::default());
        assert_eq!(
            host.effective_apps(),
            Some(Vec::new()),
            "an older worker says nothing, and so does the device"
        );
    }

    // ── FR-43 P3b — every org's session on one worker ──────────────────────

    fn offer(session_id: bson::oid::ObjectId) -> ServerMsg {
        ServerMsg::SdpOffer {
            session_id,
            sdp: String::new(),
            ice_servers: Vec::new(),
            extauth_mac: None,
            peer_auth: None,
        }
    }

    fn reply(session_id: bson::oid::ObjectId) -> ClientMsg {
        ClientMsg::Ice {
            session_id,
            candidate: serde_json::Value::Null,
        }
    }

    fn hand_over_for(host: &DelegateHost, org: Option<&str>, id: bson::oid::ObjectId) -> bool {
        host.send_params(
            org,
            DelegateFrame::SessionParams(Box::new(params(
                &id.to_hex(),
                roomler_ai_remote_control::permissions::Permissions::empty(),
            ))),
        )
    }

    fn one_row_host() -> DelegateHost {
        let host = DelegateHost::new();
        host.set_one_row();
        host
    }

    /// The switch decides who gets the host: a secondary org only on a one-row
    /// Mac's daemon, never on the worker, never with the supervisor off.
    #[test]
    fn a_secondary_org_gets_the_host_only_on_a_one_row_daemon() {
        assert!(one_row_daemon(true, true, false));
        assert!(
            !one_row_daemon(false, true, false),
            "the switch off: P2's layout"
        );
        assert!(
            !one_row_daemon(true, false, false),
            "the switch means nothing without the supervisor"
        );
        assert!(
            !one_row_daemon(true, true, true),
            "the worker is never the daemon"
        );
        let host = DelegateHost::new();
        assert!(Delegation::for_secondary(Some(&host)).host().is_some());
        assert!(
            Delegation::for_secondary(None).host().is_none(),
            "no host given: Off, as before P3b"
        );
    }

    /// The primary is a role, not a label: a secondary labelled `primary` by a
    /// hand-edited file still routes as that secondary.
    #[test]
    fn the_primary_is_named_by_its_role_not_its_label() {
        assert_eq!(org_key(true, crate::config::PRIMARY_ORG_LABEL), None);
        assert_eq!(org_key(false, "acme"), Some("acme"));
        assert_eq!(
            org_key(false, crate::config::PRIMARY_ORG_LABEL),
            Some(crate::config::PRIMARY_ORG_LABEL)
        );
    }

    /// AC15's routing half: two orgs' sessions on one worker, and each reply
    /// goes back on the WS of the org that handed its session over.
    #[test]
    fn each_reply_goes_back_to_the_org_that_handed_its_session_over() {
        let host = one_row_host();
        let mut worker = attach_worker(&host);
        let (primary_tx, mut primary_ws) = tokio::sync::mpsc::channel::<ClientMsg>(8);
        let (acme_tx, mut acme_ws) = tokio::sync::mpsc::channel::<ClientMsg>(8);
        host.set_outbound(None, primary_tx);
        host.set_outbound(Some("acme"), acme_tx);
        let (ours, theirs) = (bson::oid::ObjectId::new(), bson::oid::ObjectId::new());
        assert!(hand_over_for(&host, None, ours));
        assert!(hand_over_for(&host, Some("acme"), theirs));
        assert!(host.send_to_worker(None, &offer(ours)));
        assert!(host.send_to_worker(Some("acme"), &offer(theirs)));
        let mut crossed = 0;
        while worker.try_recv().is_ok() {
            crossed += 1;
        }
        assert_eq!(
            crossed, 4,
            "both orgs' params and offers reached the worker"
        );

        host.relay_upstream(reply(theirs));
        match acme_ws.try_recv() {
            Ok(ClientMsg::Ice { session_id, .. }) => assert_eq!(session_id, theirs),
            other => panic!("acme's reply belongs on acme's WS, got {other:?}"),
        }
        assert!(primary_ws.try_recv().is_err(), "and not on the primary's");

        host.relay_upstream(reply(ours));
        match primary_ws.try_recv() {
            Ok(ClientMsg::Ice { session_id, .. }) => assert_eq!(session_id, ours),
            other => panic!("the primary's reply belongs on its WS, got {other:?}"),
        }
        assert!(acme_ws.try_recv().is_err(), "and not on acme's");

        // A session no org handed over: the primary, as every reply before P3b.
        host.relay_upstream(reply(bson::oid::ObjectId::new()));
        assert!(primary_ws.try_recv().is_ok());
        assert!(acme_ws.try_recv().is_err());

        // `rc:session.stats` names its session as a string; same routing.
        let stats: ClientMsg = serde_json::from_value(serde_json::json!({
            "t": "rc:session.stats",
            "session_id": theirs.to_hex(),
            "bytes_sent": 0, "bytes_recv": 0, "fps": 0.0, "rtt_ms": 0.0,
            "keyframe_requests": 0, "input_events": 0,
        }))
        .unwrap();
        host.relay_upstream(stats);
        assert!(matches!(
            acme_ws.try_recv(),
            Ok(ClientMsg::SessionStats { .. })
        ));
        assert!(primary_ws.try_recv().is_err());
    }

    /// A secondary's reply with its WS down is dropped. Sending it to the
    /// primary would hand one org's session to another org's server.
    #[test]
    fn a_secondarys_reply_with_its_ws_down_never_reaches_the_primary() {
        let host = one_row_host();
        let _worker = attach_worker(&host);
        let (primary_tx, mut primary_ws) = tokio::sync::mpsc::channel::<ClientMsg>(8);
        host.set_outbound(None, primary_tx);
        let theirs = bson::oid::ObjectId::new();
        assert!(hand_over_for(&host, Some("acme"), theirs));
        host.relay_upstream(reply(theirs));
        assert!(primary_ws.try_recv().is_err());
    }

    /// A session one org handed over never crosses for another, whichever way
    /// round: one org's server cannot reach into, or take the replies of, a
    /// session another org's consent admitted.
    #[test]
    fn a_session_another_org_handed_over_never_crosses_for_this_one() {
        let host = one_row_host();
        let mut worker = attach_worker(&host);
        let (theirs, ours) = (bson::oid::ObjectId::new(), bson::oid::ObjectId::new());
        assert!(hand_over_for(&host, Some("acme"), theirs));
        assert!(hand_over_for(&host, None, ours));
        while worker.try_recv().is_ok() {}

        assert!(
            !hand_over_for(&host, None, theirs),
            "params for acme's session"
        );
        assert!(
            !host.send_to_worker(None, &offer(theirs)),
            "an offer for acme's session"
        );
        assert!(!hand_over_for(&host, Some("other"), theirs));
        assert!(!hand_over_for(&host, Some("acme"), ours), "and the reverse");
        assert!(!host.send_to_worker(Some("acme"), &offer(ours)));
        assert!(worker.try_recv().is_err(), "nothing crossed");

        // The org that owns it still reaches it.
        assert!(host.send_to_worker(Some("acme"), &offer(theirs)));
        assert!(host.send_to_worker(None, &offer(ours)));
    }

    /// On one row a session crosses only once its params did, so every org's
    /// session went through that org's consent first. Off one row the primary
    /// keeps P2's rule (the control): byte-for-byte today's behaviour.
    #[test]
    fn on_one_row_a_session_crosses_only_once_its_params_did() {
        let host = one_row_host();
        let _worker = attach_worker(&host);
        let id = bson::oid::ObjectId::new();
        assert!(
            !host.send_to_worker(None, &offer(id)),
            "no params: served here"
        );
        assert!(!host.send_to_worker(Some("acme"), &offer(id)));
        assert!(hand_over_for(&host, None, id));
        assert!(host.send_to_worker(None, &offer(id)));

        let p2 = DelegateHost::new();
        let _w = attach_worker(&p2);
        let id = bson::oid::ObjectId::new();
        assert!(
            p2.send_to_worker(None, &offer(id)),
            "off one row the primary's session crosses as before"
        );
        assert!(
            !p2.send_to_worker(Some("acme"), &offer(id)),
            "a secondary's crosses only with its params, on any daemon"
        );
        // A message about no session (keep busy) crosses for anyone.
        assert!(host.send_to_worker(Some("acme"), &ServerMsg::KeepBusyPolicy { denied: true }));
    }

    /// The memory of who handed what over is bounded: oldest out.
    #[test]
    fn the_session_org_memory_is_bounded() {
        let host = one_row_host();
        let _worker = attach_worker(&host);
        let first = bson::oid::ObjectId::new();
        assert!(hand_over_for(&host, Some("acme"), first));
        for _ in 0..SESSION_ORGS_KEPT {
            assert!(hand_over_for(&host, None, bson::oid::ObjectId::new()));
        }
        let held = host.inner.sessions.lock().unwrap();
        assert_eq!(held.len(), SESSION_ORGS_KEPT);
        assert!(
            owner_of(&held, &first.to_hex()).is_none(),
            "the oldest went first"
        );
    }

    /// AC16's daemon half: the person's floor counts on a one-row daemon only,
    /// and it only ever tightens.
    #[test]
    fn the_persons_floor_counts_only_on_one_row_and_only_tightens() {
        use crate::consent::Mode;
        use roomler_ai_remote_control::models::{FeaturePolicy, SessionPolicy};
        let ask_me = PersonFloor {
            auto_grant_session: false,
            session_policy: SessionPolicy {
                clipboard: FeaturePolicy::Off,
                files: FeaturePolicy::Ask,
                audio: FeaturePolicy::On,
            },
        };

        let p2 = DelegateHost::new();
        p2.note_person_floor(ask_me);
        assert_eq!(
            p2.person_floor(),
            None,
            "off one row: the root's values stand"
        );
        let host = one_row_host();
        assert_eq!(host.person_floor(), None, "no worker has said it yet");
        host.note_person_floor(ask_me);
        assert_eq!(host.person_floor(), Some(ask_me));

        assert!(matches!(
            PersonFloor::consent(Some(ask_me), Mode::AutoGrant),
            Mode::Prompt { .. }
        ));
        assert!(matches!(
            PersonFloor::consent(None, Mode::AutoGrant),
            Mode::AutoGrant
        ));
        let lets_it_through = PersonFloor {
            auto_grant_session: true,
            ..ask_me
        };
        assert!(
            matches!(
                PersonFloor::consent(Some(lets_it_through), Mode::from_config(false)),
                Mode::Prompt { .. }
            ),
            "a root `false` holds whatever the person's file says"
        );

        let device = SessionPolicy {
            clipboard: FeaturePolicy::On,
            files: FeaturePolicy::On,
            audio: FeaturePolicy::Off,
        };
        assert_eq!(
            PersonFloor::session_policy(Some(ask_me), device),
            SessionPolicy {
                clipboard: FeaturePolicy::Off,
                files: FeaturePolicy::Ask,
                audio: FeaturePolicy::Off,
            },
            "feature by feature, the stricter: the person's `on` lifts nothing"
        );
        assert_eq!(PersonFloor::session_policy(None, device), device);
    }

    /// The frame's wire, and a frame that says nothing reads as the strictest.
    #[test]
    fn the_person_floor_frame_has_a_stable_wire_and_reads_strict_when_silent() {
        use roomler_ai_remote_control::models::{FeaturePolicy, SessionPolicy};
        let frame = DelegateFrame::PersonFloor(PersonFloor {
            auto_grant_session: true,
            session_policy: SessionPolicy::default(),
        });
        assert_eq!(
            serde_json::to_value(&frame).unwrap(),
            serde_json::json!({
                "t": "person_floor",
                "d": {
                    "auto_grant_session": true,
                    "session_policy": { "clipboard": "on", "files": "on", "audio": "on" },
                },
            })
        );
        let silent: DelegateFrame = serde_json::from_str(r#"{"t":"person_floor","d":{}}"#).unwrap();
        let DelegateFrame::PersonFloor(f) = silent else {
            panic!("not a person floor");
        };
        assert!(!f.auto_grant_session);
        assert_eq!(
            f.session_policy,
            SessionPolicy {
                clipboard: FeaturePolicy::Off,
                files: FeaturePolicy::Off,
                audio: FeaturePolicy::Off,
            }
        );
    }

    // ─── FR-138 P2b ─────────────────────────────────────────────────────────

    /// FR-138 P2b (R13) — the three orders and both fields keep a stable wire,
    /// and a frame from an older peer, without them, still parses. Written
    /// first: at the seam the orders and the fields are off the wire.
    #[test]
    fn p2b_the_orders_and_both_fields_keep_a_stable_wire_and_older_frames_parse() {
        use serde_json::json;
        let id = bson::oid::ObjectId::new().to_hex();
        let detached = DelegateFrame::Detached {
            sessions: vec![id.clone()],
            exit: "read_error".into(),
            netchange: false,
            keep_ms: 60_000,
        };
        assert_eq!(
            serde_json::to_value(&detached).ok(),
            Some(json!({"t": "detached", "d": {
                "sessions": [id], "exit": "read_error", "netchange": false, "keep_ms": 60000
            }})),
            "Detached"
        );
        assert_eq!(
            serde_json::to_value(DelegateFrame::Resumed {
                session_id: id.clone()
            })
            .ok(),
            Some(json!({"t": "resumed", "d": {"session_id": id}})),
            "Resumed"
        );
        assert_eq!(
            serde_json::to_value(DelegateFrame::Close {
                session_id: id.clone(),
                reason: "deadline".into()
            })
            .ok(),
            Some(json!({"t": "close", "d": {"session_id": id, "reason": "deadline"}})),
            "Close"
        );
        let back = serde_json::from_value::<DelegateFrame>(json!({"t": "detached", "d": {
            "sessions": [id], "exit": "netchange_probe", "netchange": true, "keep_ms": 120000
        }}))
        .ok();
        assert!(
            matches!(
                back,
                Some(DelegateFrame::Detached { ref sessions, netchange: true, keep_ms: 120_000, .. })
                    if *sessions == vec![id.clone()]
            ),
            "a Detached reads back: {back:?}"
        );

        let caps = serde_json::to_value(DelegateFrame::WorkerCaps {
            caps: Box::new(AgentCaps::default()),
            features: vec![KEEP_DELEGATED.to_string()],
        })
        .unwrap();
        assert_eq!(
            caps["d"]["features"],
            json!(["keep-delegated"]),
            "the word is on the wire"
        );
        let older = serde_json::from_value::<DelegateFrame>(json!({
            "t": "worker_caps",
            "d": {"caps": serde_json::to_value(AgentCaps::default()).unwrap()}
        }))
        .unwrap();
        assert!(
            matches!(older, DelegateFrame::WorkerCaps { ref features, .. } if features.is_empty()),
            "an older worker's caps parse, with no word"
        );

        let mut p = params(
            &id,
            roomler_ai_remote_control::permissions::Permissions::empty(),
        );
        p.keepable = true;
        let wire = serde_json::to_value(&p).unwrap();
        assert_eq!(wire["keepable"], json!(true), "keepable is on the wire");
        let back: SessionParams = serde_json::from_value(wire).unwrap();
        assert!(back.keepable);
        p.keepable = false;
        let wire = serde_json::to_value(&p).unwrap();
        assert!(wire.get("keepable").is_none(), "false stays off it: {wire}");
        let older: SessionParams = serde_json::from_value(wire).unwrap();
        assert!(
            !older.keepable,
            "an older daemon's params read not keepable"
        );
    }
}

/// FR-43 P3b, end to end on the daemon's side: a SECONDARY org's real loop
/// against a control plane that asks for a session and then offers it. The
/// gates read whether the loop holds the host, so the switch, composed as
/// `run_cmd` composes it, is what decides.
#[cfg(test)]
mod secondary_org_tests {
    use super::*;
    use crate::signaling::{self, OrgCtx};
    use futures::{SinkExt, StreamExt};
    use std::sync::atomic::AtomicBool;
    use std::time::Duration;
    use tokio_tungstenite::tungstenite::Message;

    const PATIENCE: Duration = Duration::from_secs(20);

    /// Asks for `session` (naming the org `Acme`) and offers it once the device
    /// has answered the ask. Returns the URLs and what the device says.
    async fn asking_server(
        session: bson::oid::ObjectId,
    ) -> (String, String, tokio::sync::mpsc::Receiver<String>) {
        let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
            .await
            .unwrap();
        let port = listener.local_addr().unwrap().port();
        let (said_tx, said_rx) = tokio::sync::mpsc::channel(256);
        tokio::spawn(async move {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut ws) = tokio_tungstenite::accept_async(stream).await else {
                return;
            };
            let request = serde_json::json!({
                "t": "rc:request",
                "session_id": session.to_hex(),
                "controller_user_id": bson::oid::ObjectId::new().to_hex(),
                "controller_name": "a controller",
                "permissions": serde_json::to_value(
                    roomler_ai_remote_control::permissions::Permissions::empty()
                ).unwrap(),
                "consent_timeout_secs": 30,
                "tenant_name": "Acme",
            });
            if ws
                .send(Message::Text(request.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
            let mut offered = false;
            while let Some(Ok(frame)) = ws.next().await {
                let Message::Text(text) = frame else { continue };
                if !offered && text.contains("rc:consent") {
                    offered = true;
                    let offer = ServerMsg::SdpOffer {
                        session_id: session,
                        sdp: String::new(),
                        ice_servers: Vec::new(),
                        extauth_mac: None,
                        peer_auth: None,
                    };
                    let _ = ws
                        .send(Message::Text(serde_json::to_string(&offer).unwrap().into()))
                        .await;
                }
                let _ = said_tx.send(text.to_string()).await;
            }
        });
        (
            format!("http://127.0.0.1:{port}"),
            format!("ws://127.0.0.1:{port}/ws"),
            said_rx,
        )
    }

    /// Waits until the device has said something containing `needle`.
    async fn says(said: &mut tokio::sync::mpsc::Receiver<String>, needle: &str) -> bool {
        tokio::time::timeout(PATIENCE, async {
            while let Some(line) = said.recv().await {
                if line.contains(needle) {
                    return true;
                }
            }
            false
        })
        .await
        .unwrap_or(false)
    }

    #[test]
    fn a_secondary_orgs_session_reaches_the_worker_only_on_one_row() {
        // #3548 — the loop runs inside the probe's fixture, which puts its first
        // answer in: no lib test runs the real probe, and no probe test runs
        // beside a loop.
        let probe = crate::encode::caps::loop_fixture();
        probe.block_on(a_secondary_orgs_session_reaches_one_row());
    }

    async fn a_secondary_orgs_session_reaches_one_row() {
        for one_row in [true, false] {
            let dir = tempfile::tempdir().unwrap();
            let host = DelegateHost::new();
            // A worker is attached either way: what changes is whether the
            // secondary's loop is given the host.
            let (to_worker, mut worker) = tokio::sync::mpsc::channel(64);
            *host.inner.to_worker.lock().unwrap() = Some(to_worker);
            let given = one_row_daemon(one_row, true, false).then(|| {
                host.set_one_row();
                host.clone()
            });

            let session = bson::oid::ObjectId::new();
            let (server, ws, mut said) = asking_server(session).await;
            let mut cfg = crate::config::test_fixture();
            cfg.server_url = server;
            cfg.ws_url = Some(ws);
            cfg.agent_token = "tok".into();
            let (stop, stop_rx) = tokio::sync::watch::channel(false);
            let (view_tx, _view_rx) =
                tokio::sync::watch::channel(tunnel_core::localapi::OverlayView::default());
            let broker = crate::consent::ConsentBroker::new(
                crate::consent::Mode::AutoGrant,
                dir.path().join("consent"),
            )
            .unwrap();
            let remote_cfg = crate::remote_config::RemoteConfigServices::new(
                dir.path().join("config.toml"),
                Arc::new(tokio::sync::Mutex::new(())),
                false,
                false,
            );
            let task = tokio::spawn(signaling::run(
                OrgCtx::secondary("acme", crate::token_slot::TokenSlot::new("tok")),
                Delegation::for_secondary(given.as_ref()),
                cfg,
                crate::encode::EncoderPreference::Software,
                stop_rx,
                Arc::new(AtomicBool::new(false)),
                view_tx,
                Default::default(),
                broker,
                crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                remote_cfg,
                crate::rc_sessions::RcSessionRegistry::new(),
            ));

            // The device answers the ask either way: the silence below, with
            // the switch off, is the gate's and not a dead loop's.
            assert!(
                says(&mut said, "rc:consent").await,
                "one_row={one_row}: the device answered the ask"
            );
            if one_row {
                let frame = tokio::time::timeout(PATIENCE, worker.recv())
                    .await
                    .expect("the params within PATIENCE")
                    .expect("a frame");
                let DelegateFrame::SessionParams(p) = frame else {
                    panic!("the params first, got {frame:?}");
                };
                assert_eq!(p.session_id, session.to_hex());
                assert_eq!(
                    p.asking_org.as_deref(),
                    Some("Acme"),
                    "the worker's banner names the org that asked"
                );
                let frame = tokio::time::timeout(PATIENCE, worker.recv())
                    .await
                    .expect("the offer within PATIENCE")
                    .expect("a frame");
                let DelegateFrame::ToWorker { msg } = frame else {
                    panic!("then the offer, got {frame:?}");
                };
                assert!(
                    matches!(*msg, ServerMsg::SdpOffer { session_id, .. } if session_id == session)
                );
            } else {
                assert!(
                    tokio::time::timeout(Duration::from_secs(3), worker.recv())
                        .await
                        .is_err(),
                    "the switch off: a secondary's session never reaches the worker"
                );
            }
            let _ = stop.send(true);
            let _ = tokio::time::timeout(PATIENCE, task).await;
        }
        assert_eq!(
            crate::encode::caps::caps_probe_spawns(),
            0,
            "a lib test started a caps-probe child (#3548)"
        );
    }
}

/// #4543 — a one-row Mac's session asked while no screen worker was attached,
/// and offered once one is. The root daemon keeps the request and its
/// consent. The params it resolved cross at the offer, first, on the same
/// ordered channel, then the offer and what follows it: for the org that
/// asked and no other (FR-43 P3b), to a worker of the account it was asked
/// under, and never for a session whose offer the root took.
#[cfg(test)]
mod one_row_attach_tests {
    use super::*;
    use bson::oid::ObjectId;
    use roomler_ai_remote_control::permissions::Permissions;

    /// The person signed in at the Mac, and another account on it.
    const PERSON: u32 = 501;
    const OTHER_PERSON: u32 = 502;

    fn one_row_host() -> DelegateHost {
        let host = DelegateHost::new();
        host.set_one_row();
        host
    }

    /// What `Request` resolves, on the data-channel transport (a worker that
    /// defaults it shows a black screen with a healthy log), and keepable, as
    /// a worker that keeps would have it.
    fn params(session: ObjectId, permissions: Permissions) -> DelegateFrame {
        DelegateFrame::SessionParams(Box::new(SessionParams {
            session_id: session.to_hex(),
            codec: "h264".into(),
            transport: Some("data-channel-h264".into()),
            chroma: None,
            chunk_framing: true,
            audio: false,
            permissions,
            controller_name: "a controller".into(),
            input_mode: None,
            asking_org: None,
            record: None,
            rc_overlay: None,
            idle_secs: None,
            lock_on_end: None,
            media_legacy: None,
            keepable: true,
        }))
    }

    fn offer(session: ObjectId) -> ServerMsg {
        ServerMsg::SdpOffer {
            session_id: session,
            sdp: String::new(),
            ice_servers: Vec::new(),
            extauth_mac: None,
            peer_auth: None,
        }
    }

    fn ice(session: ObjectId) -> ServerMsg {
        ServerMsg::Ice {
            session_id: session,
            candidate: serde_json::Value::Null,
        }
    }

    fn reply(session: ObjectId) -> ClientMsg {
        ClientMsg::Ice {
            session_id: session,
            candidate: serde_json::Value::Null,
        }
    }

    fn activity(session: ObjectId) -> ClientMsg {
        ClientMsg::RecordingActivity {
            session_id: session,
            kind: roomler_ai_remote_control::models::RecordingActivityKind::Started,
            name: None,
            bytes: None,
            duration_ms: None,
            reason: None,
        }
    }

    /// A worker attached the way `run` attaches one: its queue set, as deep
    /// as `run`'s.
    fn attach(host: &DelegateHost) -> tokio::sync::mpsc::Receiver<DelegateFrame> {
        let (tx, rx) = tokio::sync::mpsc::channel(64);
        *host.inner.to_worker.lock().unwrap() = Some(tx);
        rx
    }

    fn drained(worker: &mut tokio::sync::mpsc::Receiver<DelegateFrame>) -> Vec<DelegateFrame> {
        std::iter::from_fn(|| worker.try_recv().ok()).collect()
    }

    fn is_params_of(frame: &DelegateFrame, session: ObjectId) -> bool {
        matches!(frame, DelegateFrame::SessionParams(p) if p.session_id == session.to_hex())
    }

    fn is_offer_of(frame: &DelegateFrame, session: ObjectId) -> bool {
        matches!(
            frame,
            DelegateFrame::ToWorker { msg }
                if matches!(**msg, ServerMsg::SdpOffer { session_id, .. } if session_id == session)
        )
    }

    fn is_ice_of(frame: &DelegateFrame, session: ObjectId) -> bool {
        matches!(
            frame,
            DelegateFrame::ToWorker { msg }
                if matches!(**msg, ServerMsg::Ice { session_id, .. } if session_id == session)
        )
    }

    /// (a) #4543, FR-149's C9 first question, at the host: the request is
    /// handled while no worker is attached, a worker attaches, and the
    /// session's offer crosses to it, its params first, then what follows,
    /// for the org that asked. The params keep what `Request` resolved (the
    /// transport), but never `keepable`: such a session is not kept for the
    /// daemon's claim (FR-138 P2b), whatever the worker says.
    #[test]
    fn a_one_row_session_asked_with_no_worker_crosses_at_its_offer_params_first() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(
            !host.send_params(
                None,
                params(session, Permissions::VIEW | Permissions::RECORD)
            ),
            "no worker at the request: nothing crossed then"
        );
        assert!(
            host.owner_of_reply(&reply(session)).is_none(),
            "nor was the session noted"
        );
        assert!(!host.records_session_of(&activity(session)));

        let mut worker = attach(&host);
        *host.inner.worker_features.lock().unwrap() = vec![KEEP_DELEGATED.to_string()];
        assert!(
            host.send_to_worker(None, &offer(session)),
            "the worker attached before the offer serves the session (#4543)"
        );
        let crossed = drained(&mut worker);
        assert_eq!(crossed.len(), 2, "its params, then its offer: {crossed:?}");
        let DelegateFrame::SessionParams(p) = &crossed[0] else {
            panic!("the params first: {crossed:?}");
        };
        assert_eq!(p.session_id, session.to_hex());
        assert_eq!(
            p.transport.as_deref(),
            Some("data-channel-h264"),
            "as the request resolved it"
        );
        assert!(!p.keepable, "never kept for the daemon's claim");
        assert!(
            is_offer_of(&crossed[1], session),
            "then the offer: {crossed:?}"
        );
        assert!(!host.is_keepable(&session.to_hex()));

        assert!(
            host.send_to_worker(None, &ice(session)),
            "and what follows the offer"
        );
        let after = drained(&mut worker);
        assert!(
            matches!(after.as_slice(), [f] if is_ice_of(f, session)),
            "{after:?}"
        );
        assert_eq!(
            host.owner_of_reply(&reply(session)),
            Some(None),
            "noted for the org that asked"
        );
        assert!(
            host.records_session_of(&activity(session)),
            "with its RECORD grant"
        );
    }

    /// (a) Each org's session, asked before any worker was started: bound to
    /// the first account started after it, and crossing at its offer for the
    /// org that asked and no other.
    #[test]
    fn a_session_asked_before_any_worker_started_crosses_for_its_own_org() {
        let host = one_row_host();
        let (ours, theirs) = (ObjectId::new(), ObjectId::new());
        assert!(!host.send_params(None, params(ours, Permissions::empty())));
        assert!(!host.send_params(Some("acme"), params(theirs, Permissions::empty())));
        host.started_for_test(PERSON);
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(theirs)),
            "acme's session, offered by the primary"
        );
        assert!(!host.send_to_worker(Some("other"), &offer(theirs)));
        assert!(
            !host.send_to_worker(Some("acme"), &offer(ours)),
            "the primary's session, offered by acme"
        );
        assert!(drained(&mut worker).is_empty(), "nothing crossed");

        assert!(
            host.send_to_worker(Some("acme"), &offer(theirs)),
            "acme's own offer crosses (#4543)"
        );
        assert!(host.send_to_worker(None, &offer(ours)));
        let crossed = drained(&mut worker);
        assert!(
            crossed.len() == 4
                && is_params_of(&crossed[0], theirs)
                && is_offer_of(&crossed[1], theirs)
                && is_params_of(&crossed[2], ours)
                && is_offer_of(&crossed[3], ours),
            "each session's params, then its offer: {crossed:?}"
        );
        assert_eq!(
            host.owner_of_reply(&reply(theirs)),
            Some(Some("acme".to_string()))
        );
        assert_eq!(host.owner_of_reply(&reply(ours)), Some(None));
    }

    /// (c) FR-43 P3b: a session held for one org never crosses for another,
    /// by its params, its offer or what follows, and no other org's params
    /// take its place. Each way round.
    #[test]
    fn a_session_held_for_one_org_never_crosses_for_another() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let (theirs, ours) = (ObjectId::new(), ObjectId::new());
        assert!(!host.send_params(Some("acme"), params(theirs, Permissions::empty())));
        assert!(
            !host.send_params(None, params(theirs, Permissions::all())),
            "the primary's params for acme's session"
        );
        assert!(!host.send_params(None, params(ours, Permissions::empty())));
        assert!(
            !host.send_params(Some("acme"), params(ours, Permissions::all())),
            "and the reverse"
        );
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(theirs)),
            "the primary's offer of acme's session"
        );
        assert!(!host.send_to_worker(Some("other"), &offer(theirs)));
        assert!(!host.send_to_worker(None, &ice(theirs)));
        assert!(!host.send_to_worker(Some("acme"), &offer(ours)));
        assert!(!host.send_to_worker(Some("acme"), &ice(ours)));
        assert!(drained(&mut worker).is_empty(), "nothing crossed");
        assert!(host.owner_of_reply(&reply(theirs)).is_none());
        assert!(host.owner_of_reply(&reply(ours)).is_none());
    }

    /// (e) The account-change edge, decided conservatively: a held session
    /// crosses only to a worker of the account it was asked under, the one
    /// the supervisor had started a worker for, else the first started after
    /// it. A console-user change revokes; a worker that ended by itself is
    /// followed by the next account's with no revoke; and a revoke after the
    /// attach (a hand-back, no GUI session) forgets it too. None of them hands
    /// the session to a worker.
    #[test]
    fn a_session_held_for_one_account_never_crosses_to_another_accounts_worker() {
        // A console-user change: `stop_worker` revokes, then the next starts.
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        host.revoke();
        host.started_for_test(OTHER_PERSON);
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(session)),
            "after a revoke"
        );
        assert!(drained(&mut worker).is_empty());

        // The worker ended by itself; the next account's started, no revoke.
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        host.started_for_test(OTHER_PERSON);
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(session)),
            "another account's worker, with no revoke between"
        );
        assert!(drained(&mut worker).is_empty());

        // Asked before any worker started: the first account started is its.
        let host = one_row_host();
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        host.started_for_test(PERSON);
        host.started_for_test(OTHER_PERSON);
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(session)),
            "bound to the first account started after the request"
        );
        assert!(drained(&mut worker).is_empty());

        // A revoke after the attach, then the same account again.
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        let mut worker = attach(&host);
        host.revoke();
        host.started_for_test(PERSON);
        assert!(
            !host.send_to_worker(None, &offer(session)),
            "a revoke forgets what was held"
        );
        assert!(drained(&mut worker).is_empty());
    }

    /// The edge of a worker that attached and ended before the offer,
    /// decided: the session stays held, and the same account's next worker,
    /// attached at the offer, serves it. Neither worker is handed anything
    /// before the offer.
    #[test]
    fn a_worker_that_ended_before_the_offer_leaves_the_session_to_the_next() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        let mut first = attach(&host);
        host.end_channel_for_test();
        assert!(
            drained(&mut first).is_empty(),
            "the first worker was handed nothing"
        );
        host.started_for_test(PERSON);
        let mut next = attach(&host);
        assert!(
            drained(&mut next).is_empty(),
            "nor the next, before the offer"
        );
        assert!(
            host.send_to_worker(None, &offer(session)),
            "the same person's next worker serves it (#4543)"
        );
        let crossed = drained(&mut next);
        assert!(
            crossed.len() == 2
                && is_params_of(&crossed[0], session)
                && is_offer_of(&crossed[1], session),
            "{crossed:?}"
        );
    }

    /// The store is bounded, oldest out: a session pushed out is served by the
    /// root, as before #4543, and the rest still cross.
    #[test]
    fn the_sessions_held_for_their_offers_are_bounded_oldest_out() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let sessions: Vec<ObjectId> = (0..=HELD_PARAMS_KEPT).map(|_| ObjectId::new()).collect();
        for session in &sessions {
            assert!(!host.send_params(None, params(*session, Permissions::empty())));
        }
        assert_eq!(
            host.inner.held_params.lock().unwrap().len(),
            HELD_PARAMS_KEPT
        );
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(sessions[0])),
            "the oldest went first"
        );
        let newest = sessions[HELD_PARAMS_KEPT];
        assert!(host.send_to_worker(None, &offer(newest)));
        let crossed = drained(&mut worker);
        assert!(
            crossed.len() == 2 && is_params_of(&crossed[0], newest),
            "{crossed:?}"
        );
    }

    /// The root serving a held session's offer, or the session's end, lets its
    /// params go, for that org only: a session whose offer the root took never
    /// crosses later, and another org's word, or an ICE, changes nothing.
    #[test]
    fn a_held_session_the_root_served_or_that_ended_is_let_go() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let (served, ended, kept) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        for session in [served, ended, kept] {
            assert!(!host.send_params(None, params(session, Permissions::empty())));
        }
        host.served_here(None, &offer(served));
        host.served_here(
            None,
            &ServerMsg::Terminate {
                session_id: ended,
                reason: roomler_ai_remote_control::models::EndReason::AgentHangup,
                limit: None,
            },
        );
        host.served_here(Some("acme"), &offer(kept));
        host.served_here(None, &ice(kept));
        let mut worker = attach(&host);
        assert!(
            !host.send_to_worker(None, &offer(served)),
            "the root took its offer"
        );
        assert!(!host.send_to_worker(None, &offer(ended)), "it ended");
        assert!(
            host.send_to_worker(None, &offer(kept)),
            "another org's offer of it, and an ICE, let nothing go"
        );
        let crossed = drained(&mut worker);
        assert!(
            crossed.len() == 2 && is_params_of(&crossed[0], kept) && is_offer_of(&crossed[1], kept),
            "{crossed:?}"
        );
    }

    /// Off one row nothing is held: the primary keeps P2's rule, where an offer
    /// crosses with no params, as before #4543.
    #[test]
    fn off_one_row_nothing_is_held() {
        let host = DelegateHost::new();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        assert!(host.inner.held_params.lock().unwrap().is_empty());
        let mut worker = attach(&host);
        assert!(host.send_to_worker(None, &offer(session)));
        let crossed = drained(&mut worker);
        assert!(
            matches!(crossed.as_slice(), [f] if is_offer_of(f, session)),
            "the offer alone: {crossed:?}"
        );
    }

    /// The params and the offer cross both or neither: a queue with room for
    /// one leaves the offer to the root, and nothing of it on the queue.
    #[test]
    fn a_held_session_crosses_with_its_offer_or_not_at_all() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        let (tx, mut worker) = tokio::sync::mpsc::channel(2);
        tx.try_send(DelegateFrame::Ping).unwrap();
        *host.inner.to_worker.lock().unwrap() = Some(tx);
        assert!(
            !host.send_to_worker(None, &offer(session)),
            "no room for both: served here"
        );
        let left = drained(&mut worker);
        assert!(
            matches!(left.as_slice(), [DelegateFrame::Ping]),
            "nothing of it crossed: {left:?}"
        );
        assert!(host.owner_of_reply(&reply(session)).is_none());
    }

    /// A session whose params crossed at a later request, a worker attached
    /// then, is held no more: the store keeps only sessions not handed over.
    #[test]
    fn a_session_handed_over_at_a_later_request_is_held_no_more() {
        let host = one_row_host();
        host.started_for_test(PERSON);
        let session = ObjectId::new();
        assert!(!host.send_params(None, params(session, Permissions::empty())));
        let _worker = attach(&host);
        assert!(host.send_params(None, params(session, Permissions::empty())));
        assert!(host.inner.held_params.lock().unwrap().is_empty());
    }

    /// #4543, end to end on the daemon's side: a one-row Mac's real org loop
    /// against a control plane the test drives. The request lands while no
    /// worker is attached, and the test attaches one, or not, before the
    /// offer. The offer has a video section and no codec the RTP track can
    /// send, which the root refuses `no_common_codec` before it builds any
    /// peer: the root serving a session reads as that refusal, with no
    /// capture and no encoder. The loop is a secondary org's, as `run_cmd`
    /// gives one the host on a one-row Mac; the primary's rule is the same
    /// call, read at the host above.
    mod real_loop {
        use super::*;
        use crate::signaling::{self, OrgCtx};
        use futures::{SinkExt, StreamExt};
        use roomler_ai_remote_control::signaling::{LIMIT_NO_COMMON_CODEC, LIMIT_NO_REQUEST};
        use std::sync::atomic::AtomicBool;
        use std::time::Duration;
        use tokio::sync::mpsc;
        use tokio_tungstenite::tungstenite::Message;

        const PATIENCE: Duration = Duration::from_secs(20);
        /// Long enough for a loop that read a frame to have answered it.
        const QUIET: Duration = Duration::from_secs(2);

        /// A video section with no codec the RTP track can send.
        const NO_CODEC_OFFER: &str = "v=0\r\no=- 0 0 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\n\
                                      m=video 9 UDP/TLS/RTP/SAVPF 96\r\nc=IN IP4 0.0.0.0\r\n\
                                      a=rtpmap:96 X-NONE/90000\r\n";

        fn request_line(session: ObjectId) -> String {
            serde_json::json!({
                "t": "rc:request",
                "session_id": session.to_hex(),
                "controller_user_id": ObjectId::new().to_hex(),
                "controller_name": "a controller",
                "permissions": serde_json::to_value(Permissions::empty()).unwrap(),
                "consent_timeout_secs": 30,
                "tenant_name": "Acme",
            })
            .to_string()
        }

        fn offer_line(session: ObjectId) -> String {
            serde_json::to_string(&ServerMsg::SdpOffer {
                session_id: session,
                sdp: NO_CODEC_OFFER.to_string(),
                ice_servers: Vec::new(),
                extauth_mac: None,
                peer_auth: None,
            })
            .unwrap()
        }

        fn ice_line(session: ObjectId) -> String {
            serde_json::to_string(&ice(session)).unwrap()
        }

        /// The control plane: each line put on `to_device` goes to the
        /// device, and each text frame the device sends comes back on `said`.
        struct Plane {
            to_device: mpsc::Sender<String>,
            said: mpsc::Receiver<String>,
        }

        impl Plane {
            async fn send(&self, line: String) {
                self.to_device.send(line).await.expect("the plane is up");
            }

            /// Whether the device says, within `patience`, a line holding
            /// every one of `needles`.
            async fn says(&mut self, needles: &[&str], patience: Duration) -> bool {
                tokio::time::timeout(patience, async {
                    while let Some(line) = self.said.recv().await {
                        if needles.iter().all(|n| line.contains(n)) {
                            return true;
                        }
                    }
                    false
                })
                .await
                .unwrap_or(false)
            }

            /// The root's own answer to an offer of `session`: its refusal.
            async fn root_served(&mut self, session: ObjectId, patience: Duration) -> bool {
                let hex = session.to_hex();
                self.says(
                    &["rc:terminate", hex.as_str(), LIMIT_NO_COMMON_CODEC],
                    patience,
                )
                .await
            }

            /// #4690 — the root's refusal of an offer for a session it holds no
            /// setup for.
            async fn root_refused_unrequested(
                &mut self,
                session: ObjectId,
                patience: Duration,
            ) -> bool {
                let hex = session.to_hex();
                self.says(&["rc:terminate", hex.as_str(), LIMIT_NO_REQUEST], patience)
                    .await
            }
        }

        async fn driven_plane() -> (String, String, Plane) {
            let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
                .await
                .unwrap();
            let port = listener.local_addr().unwrap().port();
            let (to_device, mut outgoing) = mpsc::channel::<String>(16);
            let (said_tx, said) = mpsc::channel(256);
            tokio::spawn(async move {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                let Ok(ws) = tokio_tungstenite::accept_async(stream).await else {
                    return;
                };
                let (mut sink, mut frames) = ws.split();
                loop {
                    tokio::select! {
                        line = outgoing.recv() => {
                            let Some(line) = line else { return };
                            if sink.send(Message::Text(line.into())).await.is_err() {
                                return;
                            }
                        }
                        frame = frames.next() => {
                            let Some(Ok(frame)) = frame else { return };
                            if let Message::Text(text) = frame {
                                let _ = said_tx.send(text.to_string()).await;
                            }
                        }
                    }
                }
            });
            (
                format!("http://127.0.0.1:{port}"),
                format!("ws://127.0.0.1:{port}/ws"),
                Plane { to_device, said },
            )
        }

        /// The org `acme`'s real loop with `host`, as `run_cmd` gives it on a
        /// one-row Mac's daemon.
        struct AcmeLoop {
            stopping: tokio::sync::watch::Sender<bool>,
            task: tokio::task::JoinHandle<anyhow::Result<()>>,
            _view: tokio::sync::watch::Receiver<tunnel_core::localapi::OverlayView>,
            _dir: tempfile::TempDir,
        }

        impl AcmeLoop {
            async fn start(host: &DelegateHost) -> (Self, Plane) {
                let dir = tempfile::tempdir().unwrap();
                let (server, ws, plane) = driven_plane().await;
                let mut cfg = crate::config::test_fixture();
                cfg.server_url = server;
                cfg.ws_url = Some(ws);
                cfg.agent_token = "tok".into();
                let (stopping, stop_rx) = tokio::sync::watch::channel(false);
                let (view_tx, view) =
                    tokio::sync::watch::channel(tunnel_core::localapi::OverlayView::default());
                let broker = crate::consent::ConsentBroker::new(
                    crate::consent::Mode::AutoGrant,
                    dir.path().join("consent"),
                )
                .unwrap();
                let remote_cfg = crate::remote_config::RemoteConfigServices::new(
                    dir.path().join("config.toml"),
                    Arc::new(tokio::sync::Mutex::new(())),
                    false,
                    false,
                );
                let task = tokio::spawn(signaling::run(
                    OrgCtx::secondary("acme", crate::token_slot::TokenSlot::new("tok")),
                    Delegation::for_secondary(Some(host)),
                    cfg,
                    crate::encode::EncoderPreference::Software,
                    stop_rx,
                    Arc::new(AtomicBool::new(false)),
                    view_tx,
                    Default::default(),
                    broker,
                    crate::tunnel::client_mgr::TunnelClientHub::new("test".into()),
                    remote_cfg,
                    crate::rc_sessions::RcSessionRegistry::new(),
                ));
                let started = Self {
                    stopping,
                    task,
                    _view: view,
                    _dir: dir,
                };
                (started, plane)
            }

            async fn end(self) {
                let _ = self.stopping.send(true);
                let _ = tokio::time::timeout(PATIENCE, self.task).await;
            }
        }

        /// The request, and the device's answer to it, with no worker
        /// attached.
        async fn asked_with_no_worker(host: &DelegateHost) -> (AcmeLoop, Plane, ObjectId) {
            let (acme, mut plane) = AcmeLoop::start(host).await;
            let session = ObjectId::new();
            plane.send(request_line(session)).await;
            assert!(
                plane.says(&["rc:consent"], PATIENCE).await,
                "the device answered the ask"
            );
            (acme, plane, session)
        }

        fn no_probe_child() {
            assert_eq!(
                crate::encode::caps::caps_probe_spawns(),
                0,
                "a lib test started a caps-probe child (#3548)"
            );
        }

        /// (a) #4543 in the real loop: the request is handled while no worker
        /// is attached, a worker attaches, and the offer crosses to it, its
        /// params first. Before the fix the root served it: a connected
        /// session with no picture.
        #[test]
        fn a_one_row_session_asked_with_no_worker_is_served_by_the_worker_at_its_offer() {
            let probe = crate::encode::caps::loop_fixture();
            probe.block_on(async {
                let host = one_row_host();
                host.started_for_test(PERSON);
                let (acme, mut plane, session) = asked_with_no_worker(&host).await;
                let mut worker = attach(&host);
                plane.send(offer_line(session)).await;
                let first = tokio::select! {
                    frame = tokio::time::timeout(PATIENCE, worker.recv()) => {
                        frame.expect("a frame within PATIENCE").expect("a frame")
                    }
                    true = plane.root_served(session, PATIENCE) => {
                        panic!(
                            "the root served the offer: a connected session with no picture \
                             (#4543)"
                        )
                    }
                };
                let DelegateFrame::SessionParams(p) = &first else {
                    panic!("the params first, got {first:?}");
                };
                assert_eq!(p.session_id, session.to_hex());
                assert_eq!(
                    p.asking_org.as_deref(),
                    Some("Acme"),
                    "what the request resolved"
                );
                assert!(!p.keepable);
                let next = tokio::time::timeout(PATIENCE, worker.recv())
                    .await
                    .expect("the offer within PATIENCE")
                    .expect("a frame");
                assert!(is_offer_of(&next, session), "then the offer: {next:?}");
                assert!(
                    !plane.root_served(session, QUIET).await,
                    "and the root did not serve it too"
                );
                acme.end().await;
            });
            no_probe_child();
        }

        /// (b) An offer that comes while no worker is attached is served by
        /// the root, as it always was.
        #[test]
        fn a_one_row_offer_with_no_worker_attached_is_served_by_the_root() {
            let probe = crate::encode::caps::loop_fixture();
            probe.block_on(async {
                let host = one_row_host();
                host.started_for_test(PERSON);
                let (acme, mut plane, session) = asked_with_no_worker(&host).await;
                plane.send(offer_line(session)).await;
                assert!(
                    plane.root_served(session, PATIENCE).await,
                    "no worker at the offer: the root serves it"
                );
                acme.end().await;
            });
            no_probe_child();
        }

        /// (d) A session whose offer the root took stays there: a worker that
        /// attaches after it is handed nothing of it, neither what follows
        /// nor a second offer, which the root answers again: its refusal, the
        /// first one's having ended the session (#4690). Moving a live peer is
        /// out of scope.
        #[test]
        fn a_one_row_session_whose_offer_the_root_took_never_crosses_after() {
            let probe = crate::encode::caps::loop_fixture();
            probe.block_on(async {
                let host = one_row_host();
                host.started_for_test(PERSON);
                let (acme, mut plane, session) = asked_with_no_worker(&host).await;
                plane.send(offer_line(session)).await;
                assert!(
                    plane.root_served(session, PATIENCE).await,
                    "the first offer: the root's"
                );
                let mut worker = attach(&host);
                // In the loop's order: the ICE is handled before the second
                // offer's refusal is said.
                plane.send(ice_line(session)).await;
                plane.send(offer_line(session)).await;
                assert!(
                    plane.root_refused_unrequested(session, PATIENCE).await,
                    "the second offer: the root's too"
                );
                let crossed = drained(&mut worker);
                assert!(crossed.is_empty(), "nothing of it crossed: {crossed:?}");
                acme.end().await;
            });
            no_probe_child();
        }
    }
}
