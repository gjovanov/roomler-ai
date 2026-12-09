// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-22 Part 5 — the control socket's hand-over.
//!
//! When the network changes under a control socket, the loop pings it and
//! gives a silent one two windows of ten seconds before it lets it go
//! (`WS_NETCHANGE_PROBE_DEADLINE`). Part 5 opens a replacement beside it at
//! once and lets the two race: the old socket's first frame, against a wait of
//! at least two seconds and at least twice the replacement's dial.
//!
//! At `shadow` (P5a) the race acts on none of it. The replacement is closed
//! unused as soon as its upgrade answers, and one log line per network change
//! says what the race saw and what the rule would have done ([`Record`]).
//!
//! At `act` (P5b) a replacement that is ready while the old socket is still
//! silent at the rule's moment is offered to the loop ([`Handover::offered`]).
//! The loop looks at its own socket once more, and then either says hello on
//! the replacement ([`Handover::took`]) or sends it away
//! ([`Handover::declined`]). After a hand-over the old socket is read for
//! [`Rule::wrong_within`]: a frame from it says the hand-over was wrong, and
//! [`Rule::wrong_limit`] of those inside [`Rule::wrong_span`] hold the loop's
//! hand-overs for [`Rule::hold`]. A loop that is held races as at `shadow`.
//!
//! Four parts:
//! - [`Rule`] and [`Facts`]: the rule, and what one race saw. No clock and no
//!   socket.
//! - [`race`]: one race on the clock. The dial, the old socket's frames and
//!   its end go in, the facts come out, and a replacement the rule decides on
//!   is offered at that moment.
//! - [`Handover`]: one loop's handle. The loop tells it what it sees and never
//!   waits on it, but for the offer of a race that may act.
//! - [`Replacement`]: the second socket, upgraded and silent, on its way to
//!   being the loop's next connection or to its goodbye.
//!
//! A race runs only where both sides said so: the device's own
//! `control_ws_handover` key ([`device_level`]) and the word this connection's
//! server sent after the hello (`rc:agent.handover`). Silence from the server
//! is `off`, so a server that has never heard of the hand-over sees no second
//! socket.
//!
//! ⚠️ Nothing here logs a dial's error or its URL. A dial that was refused in
//! the query form holds the device's credential in its URL (`ws_connect`), so
//! a record says one word for the error and no more.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures::{Stream, StreamExt};
use roomler_ai_remote_control::handover::Level;
use roomler_ai_remote_control::models::RpcCap;
use roomler_ai_remote_control::signaling::{AgentCloseReason, ServerMsg};
use roomler_ai_remote_control::ws_close::UNUSED_HANDOVER_PROBE;
use tokio::sync::{Notify, mpsc};
use tokio::time::Instant;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info, warn};

use crate::ws_connect::{Dial, Ws};

/// The log line of one race, whole: what a fleet read of `agent_logs` matches.
///
/// Every race writes it, one that handed over included (`acted=true`): it is
/// the one line a read of a fleet of mixed versions matches, so its words stay
/// as P5a wrote them.
pub(crate) const RECORD_MSG: &str =
    "control socket hand-over, shadow: what the race at this network change saw (FR-22 P5a)";

/// The log line of a hold, whole: [`Rule::wrong_limit`] hand-overs whose old
/// socket answered after all, inside [`Rule::wrong_span`].
pub(crate) const HOLD_MSG: &str = "control socket hand-over, held: old sockets answered after \
     this loop's hand-overs, so it hands over no more for a while and today's rule decides \
     (FR-22 P5b)";

/// The most this build does with the device's key: since P5b, `act`.
pub(crate) const DEVICE_CEILING: Level = Level::Act;

/// The device's own say: its `control_ws_handover` key, as this build reads it.
/// Unset is `shadow`: a device hands over only where its own key says `act`.
/// A word that names no level is `off`, so a typo never turns a device on.
pub(crate) fn device_level(key: Option<&str>) -> Level {
    match key.map(str::trim) {
        None | Some("") => Level::Shadow,
        Some(word) => Level::from_wire(&word.to_ascii_lowercase())
            .map_or(Level::Off, |level| level.min(DEVICE_CEILING)),
    }
}

/// `ws-handover` in the hello's `AgentCaps.rpc`, and in every heartbeat that
/// re-announces the caps, exactly while this connection says it. Matched by
/// equality on both sides ([`RpcCap`]).
pub(crate) fn apply_word(rpc: &mut Vec<String>, on: bool) {
    let word = RpcCap::WsHandover.wire();
    if !on {
        rpc.retain(|w| w != word);
    } else if !rpc.iter().any(|w| w == word) {
        rpc.push(word.to_string());
    }
}

/// The rule's numbers. They are first values, and a record keeps the raw
/// times beside the verdict so that they can be set from the fleet's records:
/// read P5a's against them before a device's key says `act`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Rule {
    /// The old socket's silence is never read before this.
    pub floor: Duration,
    /// Nor before this many times the replacement's dial. The dial took about
    /// three round trips of this path and a pong takes one, so twice the dial
    /// gives the old socket about six, at whatever speed the path has now.
    /// The dial's time also holds the server's check of the token before it
    /// answers the upgrade (one database read), so a loaded server moves the
    /// look later and never earlier.
    pub dial_factor: u32,
    /// Today's first window. A decision that would fall later than this is
    /// today's rule's to make, so nothing is handed over.
    pub window: Duration,
    /// After a hand-over, a frame from the old socket inside this says the
    /// hand-over was wrong.
    pub wrong_within: Duration,
    /// The replacement's dial, bounded. Past [`Self::window`] it could decide
    /// nothing, so it is cut there.
    pub dial_budget: Duration,
    /// How long one race watches an old socket that neither speaks nor ends.
    /// Longer than today's two windows, so their end is in the record.
    pub watch: Duration,
    /// After a first frame that is no pong, how long the pong is waited for.
    /// A frame can have been on its way before the change. The pong cannot.
    pub pong_grace: Duration,
    /// The least time between two races of one loop. The network monitor
    /// already damps its MAJORs (two in 120 s at most), and this does not rest on that.
    pub min_gap: Duration,
    /// This many wrong hand-overs inside [`Self::wrong_span`] hold the loop's
    /// hand-overs for [`Self::hold`]: today's rule decides meanwhile, as
    /// `slowness_treadmill_holds` does for a socket that cycling did not help.
    pub wrong_limit: usize,
    pub wrong_span: Duration,
    pub hold: Duration,
}

impl Rule {
    pub(crate) const FIRST: Rule = Rule {
        floor: Duration::from_secs(2),
        dial_factor: 2,
        window: crate::signaling::WS_NETCHANGE_PROBE_DEADLINE,
        wrong_within: Duration::from_secs(15),
        dial_budget: crate::signaling::WS_NETCHANGE_PROBE_DEADLINE,
        watch: Duration::from_secs(30),
        pong_grace: Duration::from_secs(5),
        min_gap: Duration::from_secs(60),
        wrong_limit: 3,
        wrong_span: Duration::from_secs(600),
        hold: Duration::from_secs(3600),
    };

    /// When the rule decides, for a replacement whose dial took `dial`.
    pub(crate) fn decides_at(&self, dial: Duration) -> Duration {
        self.floor.max(dial.saturating_mul(self.dial_factor))
    }
}

/// How the replacement's dial ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Dialled {
    /// The upgrade answered: the replacement was ready.
    Ready,
    /// It was refused, or it failed. `word` says which way. `http` is the
    /// status of an answer that was no upgrade: a front's 502, a refused
    /// token, a proxy's page. `io` is the kind of a connect or handshake that
    /// failed.
    Failed {
        word: &'static str,
        http: Option<u16>,
        io: Option<std::io::ErrorKind>,
    },
    /// No answer inside the dial's budget.
    TimedOut,
}

impl Dialled {
    /// A dial's error, as a record may say it: its kind, never its text.
    pub(crate) fn failed(e: &tungstenite::Error) -> Self {
        let (word, http, io) = match e {
            tungstenite::Error::Http(answer) => ("http", Some(answer.status().as_u16()), None),
            tungstenite::Error::Io(e) => ("io", None, Some(e.kind())),
            tungstenite::Error::Tls(_) => ("tls", None, None),
            tungstenite::Error::Protocol(_) => ("protocol", None, None),
            tungstenite::Error::Url(_) => ("url", None, None),
            _ => ("other", None, None),
        };
        Dialled::Failed { word, http, io }
    }

    fn word(self) -> &'static str {
        match self {
            Dialled::Ready => "ready",
            Dialled::Failed { .. } => "failed",
            Dialled::TimedOut => "timeout",
        }
    }
}

/// What one race saw. Every time is counted from the probe.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Facts {
    /// When the replacement's dial ended, and how.
    pub dial: Option<(Duration, Dialled)>,
    /// The old socket's first frame since the probe, of any kind. This is
    /// what today's rule reads as life.
    pub frame: Option<Duration>,
    /// Its first pong that answers the ping sent at the probe, or a later one:
    /// the one frame that cannot have been on its way before the change. The
    /// pong of a keepalive sent before it can, and is a frame like any other.
    pub pong: Option<Duration>,
    /// The old connection's end, and the exit that ended it.
    pub ended: Option<(Duration, &'static str)>,
    /// The loop took the replacement: the hand-over, and when. From here on
    /// `frame` and `pong` are what the old socket said after it.
    pub took: Option<Duration>,
    /// The loop sent the offered replacement away, and its word for why.
    pub declined: Option<&'static str>,
    /// After a hand-over: the server's goodbye to the replaced connection, or
    /// its close, reached the old socket. No frame of the old connection's,
    /// so `frame` does not hold it.
    pub bye: Option<Duration>,
}

impl Facts {
    fn saw_frame(&mut self, at: Duration, pong: bool) {
        self.frame = Some(self.frame.map_or(at, |first| first.min(at)));
        if pong {
            self.pong = Some(self.pong.map_or(at, |first| first.min(at)));
        }
    }

    fn saw_end(&mut self, at: Duration, how: &'static str) {
        self.ended.get_or_insert((at, how));
    }

    /// When there is nothing more for this race to learn. `None` while the
    /// dial is out: its own budget ends that wait. After it, the old
    /// connection's end settles the race at once, a frame settles it with its
    /// pong or [`Rule::pong_grace`] later, and silence settles it at
    /// [`Rule::watch`].
    ///
    /// After a hand-over the old socket is read to the end of the look a
    /// record takes, [`Rule::wrong_within`] past the rule's moment, and its
    /// pong ends that look early. The connection's end does not: the
    /// hand-over is what ended it.
    fn settles_at(&self, rule: &Rule) -> Option<Duration> {
        let (dialled, _) = self.dial?;
        if self.took.is_some() {
            return Some(match self.pong {
                Some(_) => dialled,
                None => rule.decides_at(dialled) + rule.wrong_within,
            });
        }
        Some(match (self.ended, self.frame, self.pong) {
            (Some(_), _, _) | (None, Some(_), Some(_)) => dialled,
            (None, Some(frame), None) => frame + rule.pong_grace,
            (None, None, _) => rule.watch,
        })
    }

    /// What the rule would have done with these facts.
    pub(crate) fn record(&self, rule: &Rule) -> Record {
        let (dial_ms, dialled) = match self.dial {
            Some((at, how)) => (Some(at), how),
            None => (None, Dialled::TimedOut),
        };
        let decides = match dialled {
            Dialled::Ready => dial_ms.map(|dial| rule.decides_at(dial)),
            _ => None,
        };
        // By `at`, the old socket had shown life, or its connection was over.
        let spoke_by = |at: Duration| self.frame.is_some_and(|frame| frame <= at);
        let over_by = |at: Duration| self.ended.is_some_and(|(end, _)| end <= at);
        let decided = decides.filter(|at| *at <= rule.window);
        let handover = match self.took {
            // A hand-over that was done was decided. The frame and the end
            // these facts hold are what came of it.
            Some(_) => decided,
            None => decided.filter(|at| !spoke_by(*at) && !over_by(*at)),
        };
        let wrong = handover.map(|at| {
            self.frame
                .is_some_and(|frame| frame.saturating_sub(at) <= rule.wrong_within)
        });
        let (err, http, io) = match dialled {
            Dialled::Failed { word, http, io } => (Some(word), http, io),
            _ => (None, None, None),
        };
        Record {
            dial: dialled.word(),
            dial_ms: dial_ms.map(millis),
            err,
            http,
            io,
            old: match (self.frame, self.ended) {
                (Some(_), _) => "answered",
                (None, Some(_)) => "ended",
                (None, None) => "silent",
            },
            answer_ms: self.frame.map(millis),
            pong_ms: self.pong.map(millis),
            exit: self.ended.map(|(_, how)| how),
            end_ms: self.ended.map(|(at, _)| millis(at)),
            handover: handover.is_some(),
            at_ms: decides.map(millis),
            wrong,
            acted: self.took.is_some(),
            why: None,
            bye_ms: self.bye.map(millis),
        }
    }
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// One race, as its log line says it. A field that does not apply is left off
/// the line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Record {
    /// `ready`, `failed` or `timeout`.
    pub dial: &'static str,
    /// `T`: how long the dial took, to its answer or its failure.
    pub dial_ms: Option<u64>,
    /// A failed dial's kind: `http`, `io`, `tls`, `protocol`, `url`, `other`.
    pub err: Option<&'static str>,
    pub http: Option<u16>,
    pub io: Option<std::io::ErrorKind>,
    /// `answered`, `ended` or `silent`: what the old socket did first.
    pub old: &'static str,
    pub answer_ms: Option<u64>,
    pub pong_ms: Option<u64>,
    /// The exit that ended the old connection ([`crate::session_table::ConnExit`]).
    pub exit: Option<&'static str>,
    pub end_ms: Option<u64>,
    /// The rule would have handed over.
    pub handover: bool,
    /// When the rule looked: the later of two seconds and twice `T`.
    pub at_ms: Option<u64>,
    /// A hand-over the old socket answered after: it worked after all. The
    /// same look for a hand-over that was done and for one that was not: a
    /// frame inside [`Rule::wrong_within`] of the rule's moment.
    pub wrong: Option<bool>,
    /// The replacement took over (P5b). Then `old`, `answer_ms` and `pong_ms`
    /// are what the old socket said after it, and `exit` is `handover`.
    pub acted: bool,
    /// Why a race at `act` whose rule decided for a hand-over did none:
    /// `held` (the loop's hand-overs are held), `no_window` (the connection
    /// keeps no session through its loss), `answered` (the old socket spoke
    /// between the rule's look and the loop's), `token` (the device's token
    /// changed after the dial), `ended` (the connection ended first) or
    /// `untaken` (the loop never came for the replacement).
    pub why: Option<&'static str>,
    /// After a hand-over that was done: when the server's goodbye to the
    /// replaced connection reached the old socket, counted from the probe.
    /// It is told apart from an answer and not counted as one: the path
    /// still delivers to this device, which says nothing about the way up.
    pub bye_ms: Option<u64>,
}

impl Record {
    fn log(&self, org: &str, does: Level, keeps: bool) {
        info!(
            org,
            does = does.wire(),
            keeps,
            dial = self.dial,
            dial_ms = self.dial_ms,
            err = self.err,
            http = self.http,
            io = self.io.map(tracing::field::debug),
            old = self.old,
            answer_ms = self.answer_ms,
            pong_ms = self.pong_ms,
            exit = self.exit,
            end_ms = self.end_ms,
            handover = self.handover,
            at_ms = self.at_ms,
            wrong = self.wrong,
            acted = self.acted,
            why = self.why,
            bye_ms = self.bye_ms,
            "{}",
            RECORD_MSG
        );
    }
}

/// What the loop tells a race, stamped where the loop saw it.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Seen {
    /// A frame arrived on the old socket.
    Frame { at: Instant, pong: bool },
    /// The old connection ended, by this exit.
    Ended { at: Instant, how: &'static str },
    /// The loop took the replacement the race offered: the hand-over.
    Took { at: Instant },
    /// The loop sent the offered replacement away, and why.
    Declined { why: &'static str },
    /// After a hand-over: the server's goodbye to the replaced connection, or
    /// its close, reached the old socket.
    Bye { at: Instant },
}

/// The exit of a connection whose loop is gone: its process is stopping.
const LOOP_GONE: &str = "loop_gone";

/// The exit of a connection that ended without naming one (a `?` way out).
const UNNAMED: &str = "unnamed";

/// A second socket that may end up not being used. Sending it away says the
/// goodbye the server reads as exactly that ([`UNUSED_HANDOVER_PROBE`]).
pub(crate) trait Spare: Send + 'static {
    fn unused(self);
}

/// One race on the clock, from the probe at `started` until there is nothing
/// more to learn ([`Facts::settles_at`]). `dial` is the replacement's dial
/// and is cut at [`Rule::dial_budget`]. `seen` is what the loop tells of the
/// old socket.
///
/// A dial that keeps its socket (`Some`) is one that may hand over. The socket
/// waits here for the rule's moment ([`Rule::decides_at`]) and is given to
/// `offer` then, with that moment, if the old socket has said nothing and its
/// connection has not ended. A frame or an end before the moment, or a moment
/// past [`Rule::window`], sends it away unused at once: the old socket kept
/// its place, or today's rule decides.
///
/// What the loop has told is read before the clock, so a frame the loop saw
/// at the rule's moment is a frame.
pub(crate) async fn race<D, S>(
    rule: Rule,
    started: Instant,
    dial: D,
    mut seen: mpsc::Receiver<Seen>,
    mut offer: impl FnMut(S, Duration),
) -> Facts
where
    D: Future<Output = (Dialled, Option<S>)>,
    S: Spare,
{
    let since = |at: Instant| at.saturating_duration_since(started);
    let mut facts = Facts::default();
    let dial = tokio::time::timeout_at(started + rule.dial_budget, dial);
    tokio::pin!(dial);
    let mut listening = true;
    // A kept replacement, and the rule's moment for it.
    let mut spare: Option<(S, Duration)> = None;
    loop {
        let settles = facts.settles_at(&rule).map(|at| started + at);
        if settles.is_some_and(|at| Instant::now() >= at) {
            if let Some((socket, _)) = spare.take() {
                socket.unused();
            }
            return facts;
        }
        let decides = spare.as_ref().map(|(_, at)| started + *at);
        tokio::select! {
            biased;
            told = seen.recv(), if listening => {
                match told {
                    Some(Seen::Frame { at, pong }) => facts.saw_frame(since(at), pong),
                    Some(Seen::Ended { at, how }) => facts.saw_end(since(at), how),
                    Some(Seen::Took { at }) => {
                        facts.took.get_or_insert(since(at));
                    }
                    Some(Seen::Declined { why }) => {
                        facts.declined.get_or_insert(why);
                    }
                    Some(Seen::Bye { at }) => {
                        facts.bye.get_or_insert(since(at));
                    }
                    None => {
                        listening = false;
                        facts.saw_end(since(Instant::now()), LOOP_GONE);
                    }
                }
                // The old socket spoke, or its connection is over, before the
                // rule's moment: the replacement goes unused. (A take, a no
                // and a goodbye are told only once it was offered.)
                if let Some((socket, _)) = spare.take() {
                    socket.unused();
                }
            }
            dialled = &mut dial, if facts.dial.is_none() => {
                let (how, socket) = dialled.unwrap_or((Dialled::TimedOut, None));
                let at = since(Instant::now());
                facts.dial = Some((at, how));
                if let Some(socket) = socket {
                    let decides = rule.decides_at(at);
                    let quiet = facts.frame.is_none() && facts.ended.is_none();
                    if how == Dialled::Ready && decides <= rule.window && quiet {
                        spare = Some((socket, decides));
                    } else {
                        socket.unused();
                    }
                }
            }
            _ = until(decides), if spare.is_some() => {
                if let Some((socket, at)) = spare.take() {
                    offer(socket, at);
                }
            }
            _ = until(settles) => {}
        }
    }
}

/// A race that may not act: its dial keeps no socket. What P5a ran, and what
/// the tests of the facts run.
#[cfg(test)]
pub(crate) async fn watch<D>(
    rule: Rule,
    started: Instant,
    dial: D,
    seen: mpsc::Receiver<Seen>,
) -> Facts
where
    D: Future<Output = Dialled>,
{
    let dial = async { (dial.await, None::<Replacement>) };
    race(rule, started, dial, seen, |_, _| {}).await
}

async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The second socket of a race that may hand over: its upgrade has answered
/// and nothing was said on it. It becomes the loop's next connection
/// ([`Self::into_parts`]), or it is sent away with the goodbye an unused one
/// says ([`Spare::unused`]).
pub(crate) struct Replacement {
    ws: Ws,
    /// The token its upgrade carried, and the server accepted.
    token: String,
}

impl Replacement {
    /// The token this socket's upgrade carried. A loop whose token has
    /// changed since does not take it.
    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// The socket, for the connection that starts on it, and its token.
    pub(crate) fn into_parts(self) -> (Ws, String) {
        (self.ws, self.token)
    }
}

impl Spare for Replacement {
    fn unused(self) {
        tokio::spawn(close_unused(self.ws));
    }
}

/// Never the token.
impl std::fmt::Debug for Replacement {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Replacement")
    }
}

/// The replacement's dial, through the loop's own dial path and up to the
/// upgrade's answer. No hello is said on it, so the server registers nothing.
///
/// `keep` is whether its race may hand over. A dial that may not closes its
/// socket at once, with the reason the server reads as exactly this
/// ([`UNUSED_HANDOVER_PROBE`]). The goodbye runs on a task of its own, so the
/// time this takes is the upgrade's and not the goodbye's. A dial that may
/// keeps the socket for its race, with `token`, the one the dial carried.
///
/// ⚠️ It touches no credential state. A refusal here is a fact for the record,
/// and only the loop's own dial marks a token refused or accepted. It carries
/// the token the way this endpoint's dials carry it now and in no other
/// ([`crate::ws_connect::dial_as_noted`]): a dial nothing depends on never
/// moves a token into a URL, and never notes that an endpoint needs it there.
/// So a path that now drops the header fails this dial, nothing is handed
/// over, and the loop's own dial finds the query form as it always did.
/// A failed dial asks the address cache to look again, as every failed dial
/// does, and the remembered address stays until a lookup finds another.
pub(crate) async fn dial_replacement(
    dial: Dial,
    token: String,
    budget: Duration,
    keep: bool,
) -> (Dialled, Option<Replacement>) {
    match crate::ws_connect::dial_as_noted(&dial, budget).await {
        Ok(Ok((ws, _answer))) => {
            let socket = Replacement { ws, token };
            if keep {
                (Dialled::Ready, Some(socket))
            } else {
                socket.unused();
                (Dialled::Ready, None)
            }
        }
        Ok(Err(e)) => (Dialled::failed(&e), None),
        Err(_) => (Dialled::TimedOut, None),
    }
}

/// A dial that keeps nothing: what a race at `shadow` runs.
#[cfg(test)]
pub(crate) async fn dial_unused(dial: Dial, budget: Duration) -> Dialled {
    dial_replacement(dial, String::new(), budget, false).await.0
}

/// How long an unused replacement's goodbye may take.
const GOODBYE_BUDGET: Duration = Duration::from_secs(3);

/// Say the close frame and read to the server's own, which ends the stream.
/// A goodbye that does not complete drops the socket, which closes it.
async fn close_unused(mut ws: Ws) {
    let goodbye = CloseFrame {
        code: CloseCode::Normal,
        reason: UNUSED_HANDOVER_PROBE.into(),
    };
    let said = tokio::time::timeout(GOODBYE_BUDGET, async {
        ws.close(Some(goodbye)).await?;
        while let Some(frame) = ws.next().await {
            frame?;
        }
        Ok::<(), tungstenite::Error>(())
    })
    .await;
    if !matches!(said, Ok(Ok(()))) {
        debug!("an unused hand-over probe's goodbye did not complete; its socket is dropped");
    }
}

/// What a frame on the old socket says, after a hand-over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum After {
    /// A pong that answers the probe's ping, or a later one: the old socket
    /// carried our ping up and its answer down.
    Pong,
    /// The server's goodbye to the connection the replacement's hello
    /// replaced, or the close that follows it. The hand-over itself caused
    /// it, so it is no answer of the old connection's, and no race at
    /// `shadow` ever sees one. It says that the path still delivers to this
    /// device and nothing about the way up, and a route that moved under a
    /// socket can leave it exactly so. It is told apart and not counted.
    Bye,
    /// Any other frame: what the rule reads as life.
    Frame,
}

fn after(frame: &tungstenite::Message, ping: u64) -> After {
    use tungstenite::Message;
    match frame {
        Message::Pong(payload)
            if crate::signaling::pong_stamp(payload).is_some_and(|stamp| stamp >= ping) =>
        {
            After::Pong
        }
        Message::Close(_) => After::Bye,
        Message::Text(text) if is_replaced_goodbye(text.as_str()) => After::Bye,
        _ => After::Frame,
    }
}

/// `rc:goodbye` with the reason a server gives the connection a newer hello
/// of the same device replaced.
fn is_replaced_goodbye(text: &str) -> bool {
    matches!(
        serde_json::from_str::<ServerMsg>(text),
        Ok(ServerMsg::Goodbye {
            reason: AgentCloseReason::ReplacedByNewerConnection,
            ..
        })
    )
}

/// After a hand-over: read the old socket until `until`, and tell the race
/// what it says. Its first frame, its pong and the server's goodbye are each
/// told once. A pong ends the look, since there is nothing more to learn, and
/// so does the socket's end or its error, which are no frame. The socket is
/// dropped here, which closes it. The server closed its own end when the
/// replacement's hello replaced the connection.
///
/// ⚠️ Nothing read here is acted on. The loop gave this connection up, and
/// the server registered the device again on the replacement.
async fn look_after<St>(mut old: St, ping: u64, until: Instant, seen: mpsc::Sender<Seen>)
where
    St: Stream<Item = Result<tungstenite::Message, tungstenite::Error>> + Unpin,
{
    let (mut frame, mut bye) = (false, false);
    while let Ok(Some(Ok(message))) = tokio::time::timeout_at(until, old.next()).await {
        let at = Instant::now();
        let kind = after(&message, ping);
        let told = match kind {
            After::Pong => Some(Seen::Frame { at, pong: true }),
            After::Frame if !frame => {
                frame = true;
                Some(Seen::Frame { at, pong: false })
            }
            After::Bye if !bye => {
                bye = true;
                Some(Seen::Bye { at })
            }
            After::Frame | After::Bye => None,
        };
        if let Some(told) = told
            && seen.send(told).await.is_err()
        {
            return;
        }
        if kind == After::Pong {
            return;
        }
    }
}

/// What a race is ever told: its first frame and its first pong, its end, the
/// loop's take of what it offered or its no, and after a hand-over the old
/// socket's first frame, its pong and the server's goodbye. Places to spare.
const SEEN_CAP: usize = 8;

/// A replacement its race offers the loop, at the rule's moment: its upgrade
/// answered, and the old socket has said nothing since the probe. The loop
/// looks at its own socket once more, and then takes the replacement
/// ([`Handover::took`]) or sends it away ([`Handover::declined`]).
pub(crate) struct Offer<S> {
    race: u64,
    socket: S,
    /// The ear of the race that offers it.
    seen: mpsc::Sender<Seen>,
    /// The stamp of the ping the loop sent at that race's probe.
    ping: u64,
    /// After a hand-over the old socket is read until this: the rule's moment
    /// and [`Rule::wrong_within`], which is the look a record at `shadow`
    /// takes as well.
    look_until: Instant,
}

impl<S> Offer<S> {
    /// The replacement on offer.
    pub(crate) fn socket(&self) -> &S {
        &self.socket
    }
}

/// One control loop's handle on the hand-over. It clones as cheaply as the
/// `OrgCtx` that carries it, and every clone is the same loop's.
///
/// The loop calls it and never waits on it, but for [`Self::offered`], which
/// it waits on only while [`Self::may_offer`] says a race may hand over. Each
/// call takes a lock for a few instructions, and [`Self::frame`] takes none
/// while no race is listening.
pub(crate) struct Handover<S = Replacement>(Arc<Shared<S>>);

// Written out: a derive would ask that the replacement clones.
impl<S> Clone for Handover<S> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

struct Shared<S> {
    /// A loop that speaks to no fleet server: the stand-in control plane.
    never: bool,
    /// A race is waiting for the old socket's frames. [`Handover::frame`]
    /// reads this on every frame, so the lock is taken only while one is.
    listening: AtomicBool,
    /// A race that may hand over is running. The loop reads this before each
    /// of its waits, and it is false but for the seconds after a network
    /// change on a device and a server that both say `act`.
    may_offer: AtomicBool,
    /// An offer was put into [`State::offer`].
    offer_news: Notify,
    state: Mutex<State<S>>,
    /// A test's eyes: every record, as it was logged.
    #[cfg(test)]
    records: Mutex<Vec<Record>>,
}

struct State<S> {
    /// What this connection's server said. `Off` from the connection's start
    /// until the server says otherwise, and again from its end.
    server: Level,
    /// This connection's hello said the verb. A level from the server is
    /// stored only then: the hello's word is the connection's for its whole
    /// life, so a key turned on later waits for the next one.
    asked: bool,
    race: Option<Race>,
    races: u64,
    last: Option<Instant>,
    /// What the running race offers, until the loop comes for it. The old
    /// socket's first frame, the connection's end and the race's own end each
    /// take it back.
    offer: Option<Offer<S>>,
    /// When this loop's wrong hand-overs were found, [`Rule::wrong_span`] back.
    wrongs: VecDeque<Instant>,
    /// This loop hands over no more before this. In memory only: a daemon
    /// that restarts starts with no hold and no count.
    held_until: Option<Instant>,
}

impl<S> State<S> {
    /// One more wrong hand-over, found at `now`. True when it starts a hold.
    fn wrong_at(&mut self, now: Instant, rule: &Rule) -> bool {
        self.wrongs.push_back(now);
        let old = |first: &Instant| now.saturating_duration_since(*first) > rule.wrong_span;
        while self.wrongs.front().is_some_and(old) {
            self.wrongs.pop_front();
        }
        if self.wrongs.len() < rule.wrong_limit {
            return false;
        }
        self.wrongs.clear();
        self.held_until = Some(now + rule.hold);
        true
    }

    /// Whether the loop's hand-overs are held at `now`. A hold that is over
    /// is forgotten here.
    fn held_at(&mut self, now: Instant) -> bool {
        let held = self.held_until.is_some_and(|until| now < until);
        if !held {
            self.held_until = None;
        }
        held
    }
}

struct Race {
    id: u64,
    /// The stamp of the ping the loop sent at this race's probe.
    ping: u64,
    seen: mpsc::Sender<Seen>,
    told_frame: bool,
    told_pong: bool,
}

/// Why a race at `act` whose rule decided for a hand-over did none. `stands`
/// is what stood in its way from the start (`held`, `no_window`), `unstored`
/// why its offer never reached the loop.
fn why_not(
    stands: Option<&'static str>,
    facts: &Facts,
    unstored: Option<&'static str>,
) -> &'static str {
    stands
        .or(facts.declined)
        .or(unstored)
        .unwrap_or(match (facts.frame, facts.ended) {
            (Some(_), _) => "answered",
            (None, Some(_)) => "ended",
            (None, None) => "untaken",
        })
}

impl<S: Spare> Handover<S> {
    pub(crate) fn new() -> Self {
        Self::build(false)
    }

    /// For a loop that speaks to no fleet server. It says no verb and runs no
    /// race, whatever it is told.
    pub(crate) fn never() -> Self {
        Self::build(true)
    }

    fn build(never: bool) -> Self {
        Self(Arc::new(Shared {
            never,
            listening: AtomicBool::new(false),
            may_offer: AtomicBool::new(false),
            offer_news: Notify::new(),
            state: Mutex::new(State {
                server: Level::Off,
                asked: false,
                race: None,
                races: 0,
                last: None,
                offer: None,
                wrongs: VecDeque::new(),
                held_until: None,
            }),
            #[cfg(test)]
            records: Mutex::new(Vec::new()),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State<S>> {
        self.0.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A connection is up, for a device whose key reads `device`. Its server
    /// has said nothing yet, which reads `off`. Returns whether this
    /// connection's hello says `ws-handover`: the server announces its level
    /// only to a hello that says it, and only such a connection stores one.
    pub(crate) fn began(&self, device: Level) -> bool {
        let asked = !self.0.never && device > Level::Off;
        let mut state = self.state();
        state.server = Level::Off;
        state.asked = asked;
        asked
    }

    /// `rc:agent.handover`: how far this connection's server accepts a
    /// hand-over. `device` is the device's own level, for the line.
    pub(crate) fn server_said(&self, word: &str, device: Level) {
        if self.0.never {
            return;
        }
        let server = Level::heard(word);
        {
            let mut state = self.state();
            if !state.asked {
                debug!(
                    server = server.wire(),
                    "control socket hand-over: a level from a server this connection's hello \
                     did not ask; not stored"
                );
                return;
            }
            state.server = server;
        }
        info!(
            server = server.wire(),
            device = device.wire(),
            does = device.both(server).wire(),
            "control socket hand-over: this connection's server said how far it accepts one \
             (FR-22 Part 5)"
        );
    }

    /// A frame arrived on the loop's socket: `pong` is the stamp a pong
    /// echoes, and `None` for any other frame and for a pong that echoes none
    /// of ours. A race is told its first frame and its first pong, and
    /// nothing after them. Its pong answers the probe's own ping or a later
    /// one: an earlier keepalive's pong may have been on its way before the
    /// change, so it is a frame and no more.
    ///
    /// A frame takes back a replacement the race has offered and the loop has
    /// not come for: the old socket showed life first.
    pub(crate) fn frame(&self, pong: Option<u64>) {
        if !self.0.listening.load(Ordering::Relaxed) {
            return;
        }
        let taken_back = {
            let mut state = self.state();
            let Some(race) = state.race.as_mut() else {
                self.0.listening.store(false, Ordering::Relaxed);
                return;
            };
            let pong = pong.is_some_and(|stamp| stamp >= race.ping);
            if !race.told_frame || (pong && !race.told_pong) {
                let at = Instant::now();
                let _ = race.seen.try_send(Seen::Frame { at, pong });
                race.told_frame = true;
                race.told_pong |= pong;
            }
            if race.told_pong {
                self.0.listening.store(false, Ordering::Relaxed);
            }
            state.offer.take()
        };
        if let Some(offer) = taken_back {
            self.0.may_offer.store(false, Ordering::Relaxed);
            offer.socket.unused();
        }
    }

    /// The loop's connection ended: by the exit `how` names, at that moment,
    /// or with none named. A running race is told and goes on by itself to
    /// its record, and a replacement it offered that the loop did not take is
    /// sent away. The next connection starts with a server that has said
    /// nothing.
    pub(crate) fn ended(&self, how: Option<(&'static str, Instant)>) {
        let taken_back = {
            let mut state = self.state();
            state.server = Level::Off;
            state.asked = false;
            self.0.listening.store(false, Ordering::Relaxed);
            self.0.may_offer.store(false, Ordering::Relaxed);
            if let Some(race) = state.race.take() {
                let (how, at) = how.unwrap_or((UNNAMED, Instant::now()));
                let _ = race.seen.try_send(Seen::Ended { at, how });
            }
            state.offer.take()
        };
        if let Some(offer) = taken_back {
            offer.socket.unused();
        }
    }

    /// Whether a race that may hand over is running: the loop waits on
    /// [`Self::offered`] only then. One atomic read.
    pub(crate) fn may_offer(&self) -> bool {
        self.0.may_offer.load(Ordering::Relaxed)
    }

    /// The running race's offer, when it makes one. Dropping this wait loses
    /// nothing: the offer stays where it is until the next wait, the old
    /// socket's first frame, or the end of the connection or of the race.
    pub(crate) async fn offered(&self) -> Offer<S> {
        loop {
            let news = self.0.offer_news.notified();
            let offer = self.state().offer.take();
            if let Some(offer) = offer {
                return offer;
            }
            news.await;
        }
    }

    /// The loop takes the offered replacement: the hand-over. `old` is the
    /// socket it gives up, which is read from here on only to learn whether
    /// it answers after all ([`look_after`]). Returns the replacement, for
    /// the connection that starts on it.
    ///
    /// ⚠️ The loop says no close on `old` and no hello before this returns.
    /// The server replaces the old connection at the replacement's hello,
    /// which detaches nothing; a close that arrived first would unregister
    /// the device and detach its sessions.
    pub(crate) fn took<St>(&self, offer: Offer<S>, old: St) -> S
    where
        St: Stream<Item = Result<tungstenite::Message, tungstenite::Error>>,
        St: Unpin + Send + 'static,
    {
        self.0.may_offer.store(false, Ordering::Relaxed);
        let Offer {
            socket,
            seen,
            ping,
            look_until,
            ..
        } = offer;
        if seen.try_send(Seen::Took { at: Instant::now() }).is_ok() {
            tokio::spawn(look_after(old, ping, look_until, seen));
        } else {
            warn!(
                "control socket hand-over: the race was over before its replacement took \
                 over, so its record does not hold this hand-over and the old socket is not \
                 read"
            );
        }
        socket
    }

    /// The loop sends the offered replacement away, and says why in one word
    /// for the race's record.
    pub(crate) fn declined(&self, offer: Offer<S>, why: &'static str) {
        self.0.may_offer.store(false, Ordering::Relaxed);
        let _ = offer.seen.try_send(Seen::Declined { why });
        offer.socket.unused();
    }

    /// The loop pinged its socket after a MAJOR network change. Where the
    /// device's key and this connection's server both say `shadow` or more, a
    /// race starts: `dial` makes the replacement's dial, given its budget and
    /// whether to keep its socket. `keeps` is whether this connection keeps
    /// its sessions through its loss (FR-138: its server's window is open
    /// now). `ping` is the stamp of the ping the loop just sent: the race's
    /// pong is the one that answers it, or a later one ([`Self::frame`]).
    ///
    /// The race may hand over where both say `act`, the connection keeps its
    /// sessions, and the loop's hand-overs are not held. Anywhere else its
    /// dial keeps no socket, and the race is the one `shadow` runs.
    ///
    /// One race at a time for a loop, and [`Rule::min_gap`] between two starts.
    pub(crate) fn probe<D>(
        &self,
        device: Level,
        keeps: bool,
        ping: u64,
        org: &str,
        dial: impl FnOnce(Duration, bool) -> D,
    ) where
        D: Future<Output = (Dialled, Option<S>)> + Send + 'static,
    {
        self.probe_under(Rule::FIRST, device, keeps, ping, org, dial);
    }

    fn probe_under<D>(
        &self,
        rule: Rule,
        device: Level,
        keeps: bool,
        ping: u64,
        org: &str,
        dial: impl FnOnce(Duration, bool) -> D,
    ) where
        D: Future<Output = (Dialled, Option<S>)> + Send + 'static,
    {
        if self.0.never {
            return;
        }
        let started = Instant::now();
        let (id, seen, level, stands) = {
            let mut state = self.state();
            let level = device.both(state.server);
            if level < Level::Shadow {
                return;
            }
            if state.race.is_some() {
                debug!(
                    org,
                    "control socket hand-over: a race is still running, so this change starts none"
                );
                return;
            }
            let recent = |last: Instant| started.saturating_duration_since(last) < rule.min_gap;
            if state.last.is_some_and(recent) {
                debug!(
                    org,
                    "control socket hand-over: the last race started too recently, so this \
                     change starts none"
                );
                return;
            }
            // What stands in a hand-over's way from the start, at `act`.
            let stands = if level < Level::Act {
                None
            } else if state.held_at(started) {
                Some("held")
            } else if !keeps {
                Some("no_window")
            } else {
                None
            };
            let (tell, seen) = mpsc::channel(SEEN_CAP);
            state.races += 1;
            state.last = Some(started);
            let id = state.races;
            state.race = Some(Race {
                id,
                ping,
                seen: tell,
                told_frame: false,
                told_pong: false,
            });
            self.0.listening.store(true, Ordering::Relaxed);
            (id, seen, level, stands)
        };
        let may = level >= Level::Act && stands.is_none();
        self.0.may_offer.store(may, Ordering::Relaxed);
        let dial = dial(rule.dial_budget, may);
        // Weak, so a loop that is gone ends its race: the queue closes.
        let shared = Arc::downgrade(&self.0);
        let org = org.to_string();
        tokio::spawn(async move {
            // Why an offer never reached the loop.
            let mut unstored = None;
            let offer = |socket: S, at: Duration| match Weak::upgrade(&shared) {
                Some(shared) => {
                    let until = started + at + rule.wrong_within;
                    unstored = Handover(shared).offer(id, socket, ping, until).err();
                }
                None => socket.unused(),
            };
            let facts = race(rule, started, dial, seen, offer).await;
            // An offer the loop never came for goes back before the record
            // says so. A loop that took it out a moment ago and takes over
            // now finds the race gone, and says that itself ([`Self::took`]).
            let loop_ = Weak::upgrade(&shared).map(Handover);
            if let Some(offer) = loop_.as_ref().and_then(|loop_| loop_.withdraw(id)) {
                offer.socket.unused();
            }
            let mut record = facts.record(&rule);
            if level >= Level::Act && record.handover && !record.acted {
                record.why = Some(why_not(stands, &facts, unstored));
            }
            record.log(&org, level, keeps);
            if let Some(loop_) = loop_ {
                loop_.finished(id, &rule, &org, &record);
            }
        });
    }

    /// The race `id` offers the loop its replacement. Refused, with the word
    /// for the record, when the old socket has spoken or the connection has
    /// ended since the race last looked; the replacement is sent away then.
    fn offer(
        &self,
        id: u64,
        socket: S,
        ping: u64,
        look_until: Instant,
    ) -> Result<(), &'static str> {
        let refused = {
            let mut state = self.state();
            let ear = match state.race.as_ref() {
                Some(race) if race.id == id && !race.told_frame => Ok(race.seen.clone()),
                Some(race) if race.id == id => Err("answered"),
                _ => Err("ended"),
            };
            match ear {
                Ok(seen) => {
                    state.offer = Some(Offer {
                        race: id,
                        socket,
                        seen,
                        ping,
                        look_until,
                    });
                    None
                }
                Err(why) => Some((socket, why)),
            }
        };
        match refused {
            None => {
                self.0.offer_news.notify_one();
                Ok(())
            }
            Some((socket, why)) => {
                socket.unused();
                Err(why)
            }
        }
    }

    /// Take back what the race `id` offered, if the loop has not come for it.
    fn withdraw(&self, id: u64) -> Option<Offer<S>> {
        let mut state = self.state();
        if state.offer.as_ref().is_some_and(|offer| offer.race == id) {
            state.offer.take()
        } else {
            None
        }
    }

    /// A race is over. Its place is free for the next network change, unless
    /// the connection's end freed it already. A hand-over whose old socket
    /// answered after it is counted here, and the one that fills the count
    /// holds the loop's hand-overs ([`Rule::wrong_limit`]).
    fn finished(&self, id: u64, rule: &Rule, org: &str, record: &Record) {
        let wrong = record.acted && record.wrong == Some(true);
        let held = {
            let mut state = self.state();
            if state.race.as_ref().is_some_and(|race| race.id == id) {
                state.race = None;
                self.0.listening.store(false, Ordering::Relaxed);
            }
            if state.races == id {
                self.0.may_offer.store(false, Ordering::Relaxed);
            }
            wrong && state.wrong_at(Instant::now(), rule)
        };
        if held {
            warn!(
                org,
                limit = rule.wrong_limit,
                within_s = rule.wrong_span.as_secs(),
                hold_s = rule.hold.as_secs(),
                "{}",
                HOLD_MSG
            );
        }
        #[cfg(test)]
        self.0
            .records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(record.clone());
    }

    /// Every record so far, oldest first.
    #[cfg(test)]
    fn records(&self) -> Vec<Record> {
        self.0
            .records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::pin::Pin;
    use std::sync::atomic::AtomicUsize;

    use crate::ws_connect::Credential;

    const RULE: Rule = Rule::FIRST;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    /// A replacement that was ready `at_ms` after the probe.
    fn ready(at_ms: u64) -> Option<(Duration, Dialled)> {
        Some((ms(at_ms), Dialled::Ready))
    }

    /// The numbers rest on each other, and on today's rule. A change to one
    /// that breaks what another assumes fails here.
    #[test]
    fn the_first_rule_holds_together() {
        let r = Rule::FIRST;
        // The rule never looks later than today's first window, and a dial
        // that could decide nothing is not waited for.
        assert!(r.floor <= r.window);
        assert!(r.dial_budget <= r.window);
        // A race outlasts today's two windows, so their end is in its record,
        // and the latest look for an answer after a hand-over.
        let todays_end = r.window * u32::from(crate::signaling::WS_NETCHANGE_PROBE_STRIKES);
        assert!(r.watch > todays_end);
        assert!(r.watch >= r.window + r.wrong_within);
        // A race is over before the next one may start.
        assert!(r.min_gap >= r.watch + r.pong_grace);
        // A hold outlasts the span it counts in, and one wrong hand-over
        // alone holds nothing.
        assert!(r.wrong_limit > 1 && r.hold > r.wrong_span);
    }

    #[test]
    fn the_rule_looks_at_two_seconds_or_twice_the_dial_whichever_is_later() {
        assert_eq!(RULE.decides_at(ms(300)), secs(2));
        assert_eq!(RULE.decides_at(secs(1)), secs(2));
        assert_eq!(RULE.decides_at(ms(1500)), secs(3));
        assert_eq!(RULE.decides_at(secs(4)), secs(8));
    }

    #[test]
    fn an_old_socket_that_answers_first_keeps_its_place() {
        let facts = Facts {
            dial: ready(300),
            frame: Some(ms(800)),
            pong: Some(ms(800)),
            ..Facts::default()
        };
        let r = facts.record(&RULE);
        assert!(!r.handover);
        assert_eq!(r.wrong, None);
        assert_eq!(
            (r.dial, r.dial_ms, r.at_ms),
            ("ready", Some(300), Some(2000))
        );
        assert_eq!(
            (r.old, r.answer_ms, r.pong_ms),
            ("answered", Some(800), Some(800))
        );
    }

    #[test]
    fn an_answer_at_the_moment_the_rule_looks_still_counts() {
        let at = |frame_ms| Facts {
            dial: ready(300),
            frame: Some(ms(frame_ms)),
            ..Facts::default()
        };
        assert!(!at(2000).record(&RULE).handover);
        let late = at(2001).record(&RULE);
        assert!(late.handover);
        assert_eq!(late.wrong, Some(true));
    }

    #[test]
    fn silence_through_the_wait_would_hand_over() {
        let facts = Facts {
            dial: ready(300),
            ended: Some((secs(20), "netchange_probe")),
            ..Facts::default()
        };
        let r = facts.record(&RULE);
        assert!(r.handover);
        assert_eq!((r.at_ms, r.wrong), (Some(2000), Some(false)));
        assert_eq!(
            (r.old, r.exit, r.end_ms),
            ("ended", Some("netchange_probe"), Some(20_000))
        );
    }

    #[test]
    fn an_answer_after_a_hand_over_says_it_was_wrong_for_fifteen_seconds() {
        let wrong = |frame_ms| {
            Facts {
                dial: ready(300),
                frame: Some(ms(frame_ms)),
                ..Facts::default()
            }
            .record(&RULE)
            .wrong
        };
        assert_eq!(wrong(4_000), Some(true));
        assert_eq!(wrong(17_000), Some(true));
        assert_eq!(wrong(17_001), Some(false));
    }

    #[test]
    fn a_slow_dial_leaves_the_decision_to_todays_rule() {
        let silent = |dial_ms| {
            Facts {
                dial: ready(dial_ms),
                ..Facts::default()
            }
            .record(&RULE)
        };
        assert!(silent(5_000).handover);
        let past = silent(5_001);
        assert!(!past.handover);
        assert_eq!((past.at_ms, past.wrong), (Some(10_002), None));
    }

    #[test]
    fn a_dial_that_failed_or_ran_out_hands_nothing_over() {
        let refused = Facts {
            dial: Some((
                ms(120),
                Dialled::Failed {
                    word: "http",
                    http: Some(502),
                    io: None,
                },
            )),
            ..Facts::default()
        }
        .record(&RULE);
        assert!(!refused.handover);
        assert_eq!(
            (refused.dial, refused.dial_ms, refused.err, refused.http),
            ("failed", Some(120), Some("http"), Some(502))
        );
        assert_eq!(refused.at_ms, None);
        let out = Facts {
            dial: Some((secs(10), Dialled::TimedOut)),
            ..Facts::default()
        }
        .record(&RULE);
        assert_eq!(
            (out.dial, out.handover, out.at_ms, out.old),
            ("timeout", false, None, "silent")
        );
    }

    #[test]
    fn a_connection_that_ended_before_the_look_hands_nothing_over() {
        let ended = |end_ms| {
            Facts {
                dial: ready(300),
                ended: Some((ms(end_ms), "read_error")),
                ..Facts::default()
            }
            .record(&RULE)
            .handover
        };
        assert!(!ended(1_900));
        assert!(!ended(2_000));
        assert!(ended(2_001));
    }

    #[test]
    fn the_devices_key_reads_shadow_unless_it_says_act_or_off() {
        for (key, level) in [
            (None, Level::Shadow),
            (Some(""), Level::Shadow),
            (Some("  "), Level::Shadow),
            (Some("shadow"), Level::Shadow),
            (Some(" Shadow "), Level::Shadow),
            (Some("off"), Level::Off),
            (Some("OFF"), Level::Off),
            (Some("act"), Level::Act),
            (Some(" ACT "), Level::Act),
            // A word that names no level turns nothing on.
            (Some("on"), Level::Off),
            (Some("shadowy"), Level::Off),
            (Some("1"), Level::Off),
        ] {
            assert_eq!(device_level(key), level, "{key:?}");
        }
    }

    #[test]
    fn the_verb_is_said_once_and_taken_back_whole() {
        let mut rpc = vec!["rc-resume".to_string(), "ws-handover-2".to_string()];
        apply_word(&mut rpc, true);
        apply_word(&mut rpc, true);
        assert_eq!(rpc, ["rc-resume", "ws-handover-2", "ws-handover"]);
        apply_word(&mut rpc, false);
        assert_eq!(rpc, ["rc-resume", "ws-handover-2"]);
    }

    #[test]
    fn a_dial_error_is_recorded_by_its_kind() {
        let refused = std::io::Error::from(std::io::ErrorKind::ConnectionRefused);
        assert_eq!(
            Dialled::failed(&tungstenite::Error::Io(refused)),
            Dialled::Failed {
                word: "io",
                http: None,
                io: Some(std::io::ErrorKind::ConnectionRefused),
            }
        );
        assert_eq!(
            Dialled::failed(&tungstenite::Error::ConnectionClosed),
            Dialled::Failed {
                word: "other",
                http: None,
                io: None,
            }
        );
    }

    /// A dial that ends `how`, `after` its start.
    async fn dial_in(after: Duration, how: Dialled) -> Dialled {
        tokio::time::sleep(after).await;
        how
    }

    fn frame(pong: bool) -> Seen {
        Seen::Frame {
            at: Instant::now(),
            pong,
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_dial_that_never_answers_is_cut_at_its_budget() {
        let started = Instant::now();
        let (_tell, seen) = mpsc::channel(SEEN_CAP);
        let facts = watch(RULE, started, std::future::pending(), seen).await;
        assert_eq!(facts.dial, Some((RULE.dial_budget, Dialled::TimedOut)));
        assert_eq!((facts.frame, facts.ended), (None, None));
        // A socket that neither speaks nor ends is watched to the end.
        assert_eq!(started.elapsed(), RULE.watch);
    }

    #[tokio::test(start_paused = true)]
    async fn a_pong_settles_a_race_as_soon_as_its_dial_is_done() {
        let started = Instant::now();
        let (tell, seen) = mpsc::channel(SEEN_CAP);
        let dial = dial_in(ms(400), Dialled::Ready);
        let race = tokio::spawn(watch(RULE, started, dial, seen));
        tokio::time::sleep(ms(100)).await;
        tell.send(frame(true)).await.unwrap();
        let facts = race.await.unwrap();
        assert_eq!(
            facts,
            Facts {
                dial: ready(400),
                frame: Some(ms(100)),
                pong: Some(ms(100)),
                ..Facts::default()
            }
        );
        assert_eq!(started.elapsed(), ms(400));
    }

    #[tokio::test(start_paused = true)]
    async fn a_frame_that_is_no_pong_waits_for_the_pong_and_not_for_long() {
        // No pong follows: the race waits the grace.
        let started = Instant::now();
        let (tell, seen) = mpsc::channel(SEEN_CAP);
        let dial = dial_in(ms(300), Dialled::Ready);
        let race = tokio::spawn(watch(RULE, started, dial, seen));
        tokio::time::sleep(secs(1)).await;
        tell.send(frame(false)).await.unwrap();
        let facts = race.await.unwrap();
        assert_eq!((facts.frame, facts.pong), (Some(secs(1)), None));
        assert_eq!(started.elapsed(), secs(1) + RULE.pong_grace);

        // The pong follows: the race is over with it.
        let started = Instant::now();
        let (tell, seen) = mpsc::channel(SEEN_CAP);
        let dial = dial_in(ms(300), Dialled::Ready);
        let race = tokio::spawn(watch(RULE, started, dial, seen));
        tokio::time::sleep(secs(1)).await;
        tell.send(frame(false)).await.unwrap();
        tokio::time::sleep(secs(2)).await;
        tell.send(frame(true)).await.unwrap();
        let facts = race.await.unwrap();
        assert_eq!((facts.frame, facts.pong), (Some(secs(1)), Some(secs(3))));
        assert_eq!(started.elapsed(), secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn the_end_of_the_connection_settles_a_race() {
        let started = Instant::now();
        let (tell, seen) = mpsc::channel(SEEN_CAP);
        let dial = dial_in(ms(300), Dialled::Ready);
        let race = tokio::spawn(watch(RULE, started, dial, seen));
        tokio::time::sleep(secs(20)).await;
        let ended = Seen::Ended {
            at: Instant::now(),
            how: "netchange_probe",
        };
        tell.send(ended).await.unwrap();
        let facts = race.await.unwrap();
        assert_eq!(facts.ended, Some((secs(20), "netchange_probe")));
        assert_eq!(started.elapsed(), secs(20));
    }

    #[tokio::test(start_paused = true)]
    async fn an_end_before_the_dial_answers_waits_for_the_dial_and_no_longer() {
        let started = Instant::now();
        let (tell, seen) = mpsc::channel(SEEN_CAP);
        let race = tokio::spawn(watch(RULE, started, std::future::pending(), seen));
        tokio::time::sleep(secs(1)).await;
        let ended = Seen::Ended {
            at: Instant::now(),
            how: "server_closed",
        };
        tell.send(ended).await.unwrap();
        let facts = race.await.unwrap();
        assert_eq!(facts.dial, Some((RULE.dial_budget, Dialled::TimedOut)));
        assert_eq!(started.elapsed(), RULE.dial_budget);
    }

    #[tokio::test(start_paused = true)]
    async fn a_loop_that_is_gone_ends_its_race() {
        let started = Instant::now();
        let (tell, seen) = mpsc::channel::<Seen>(SEEN_CAP);
        let dial = dial_in(ms(300), Dialled::Ready);
        let race = tokio::spawn(watch(RULE, started, dial, seen));
        tokio::time::sleep(secs(1)).await;
        drop(tell);
        let facts = race.await.unwrap();
        assert_eq!(facts.ended, Some((secs(1), LOOP_GONE)));
        assert_eq!(started.elapsed(), secs(1));
    }

    /// A replacement that is no socket. It counts the times one was sent away.
    #[derive(Debug, Clone, Default)]
    struct Fake(Arc<AtomicUsize>);

    impl Spare for Fake {
        fn unused(self) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// A loop whose replacements are no sockets.
    type Loop = Handover<Fake>;

    type BoxedDial = Pin<Box<dyn Future<Output = (Dialled, Option<Fake>)> + Send>>;

    /// A replacement's dial that is ready `after` the probe. Where its race
    /// may hand over it keeps a replacement that counts into `away`.
    fn kept(away: &Arc<AtomicUsize>, after: Duration) -> impl FnOnce(Duration, bool) -> BoxedDial {
        let away = away.clone();
        move |_budget, keep| {
            Box::pin(async move {
                let how = dial_in(after, Dialled::Ready).await;
                (how, keep.then_some(Fake(away)))
            })
        }
    }

    /// A replacement's dial that counts its starts and is ready 300 ms later.
    fn counted(starts: &Arc<AtomicUsize>) -> impl FnOnce(Duration, bool) -> BoxedDial {
        let starts = starts.clone();
        move |budget, keep| {
            starts.fetch_add(1, Ordering::Relaxed);
            kept(&Arc::default(), ms(300))(budget, keep)
        }
    }

    /// A loop whose connection is up, whose hello asked, and whose server
    /// said `word`.
    fn told(word: &str) -> Loop {
        let loop_ = Loop::new();
        assert!(loop_.began(Level::Shadow));
        loop_.server_said(word, Level::Shadow);
        loop_
    }

    /// The stamp of the ping every test race's probe sent.
    const PING: u64 = 5_000;

    /// `probe`, under the first rule, for a connection that keeps its sessions.
    fn probe(loop_: &Loop, device: Level, starts: &Arc<AtomicUsize>) {
        loop_.probe_under(RULE, device, true, PING, "primary", counted(starts));
    }

    /// Let a race that has all it needs write its record.
    async fn settle() {
        tokio::time::sleep(ms(1)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_race_needs_both_sides_to_say_so() {
        let starts = Arc::new(AtomicUsize::new(0));
        // The server said nothing, which is off.
        let silent = Loop::new();
        silent.began(Level::Shadow);
        probe(&silent, Level::Shadow, &starts);
        // The server said off, or a word this build does not know.
        probe(&told("off"), Level::Shadow, &starts);
        probe(&told("sideways"), Level::Shadow, &starts);
        // The server said shadow, and the device says off.
        probe(&told("shadow"), Level::Off, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 0);
        // Both say shadow, or the server says more than this build does.
        probe(&told("shadow"), Level::Shadow, &starts);
        probe(&told("act"), Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn the_servers_word_ends_with_its_connection() {
        let starts = Arc::new(AtomicUsize::new(0));
        // The connection's end takes the word back.
        let loop_ = told("shadow");
        loop_.ended(Some(("server_closed", Instant::now())));
        probe(&loop_, Level::Shadow, &starts);
        // And a connection starts with none, whatever the last one left.
        let loop_ = told("shadow");
        loop_.began(Level::Shadow);
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 0);
    }

    /// The hello's word is the connection's for its whole life. A level the
    /// server names to a connection whose hello did not ask is not stored, so
    /// a key turned on after the hello starts no race before the next one.
    #[tokio::test(start_paused = true)]
    async fn a_level_nobody_asked_for_is_not_stored() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = Loop::new();
        assert!(!loop_.began(Level::Off), "a key at off says no verb");
        loop_.server_said("shadow", Level::Off);
        // The key now reads shadow, on the same connection.
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 0);
        // The next connection's hello asks, and its server answers.
        assert!(loop_.began(Level::Shadow));
        loop_.server_said("shadow", Level::Shadow);
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 1);
    }

    /// The minute between two races is not what keeps them apart: a race
    /// waits for the one before it under any rule.
    #[tokio::test(start_paused = true)]
    async fn a_race_waits_for_the_one_before_it_whatever_the_gap() {
        let quick = Rule {
            min_gap: Duration::ZERO,
            ..RULE
        };
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        let probe = || {
            loop_.probe_under(
                quick,
                Level::Shadow,
                true,
                PING,
                "primary",
                counted(&starts),
            )
        };
        probe();
        tokio::time::sleep(secs(10)).await;
        probe();
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        // The first one watched its silent socket to the end.
        tokio::time::sleep(quick.watch - secs(10) + ms(1)).await;
        probe();
        assert_eq!(starts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn one_race_at_a_time_and_a_minute_between_two() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        probe(&loop_, Level::Shadow, &starts);
        tokio::time::sleep(secs(10)).await;
        // The first one is still watching its silent socket.
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        tokio::time::sleep(secs(40)).await;
        // It is over, and less than a minute has passed since its start.
        assert_eq!(loop_.records().len(), 1);
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 1);
        tokio::time::sleep(secs(10)).await;
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn a_race_ends_in_one_record_of_what_it_saw() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        probe(&loop_, Level::Shadow, &starts);
        tokio::time::sleep(ms(700)).await;
        loop_.frame(None);
        loop_.frame(None);
        tokio::time::sleep(ms(200)).await;
        loop_.frame(Some(PING));
        loop_.frame(Some(PING + 10_000));
        settle().await;
        let records = loop_.records();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert_eq!((r.dial, r.dial_ms), ("ready", Some(300)));
        assert_eq!(
            (r.old, r.answer_ms, r.pong_ms),
            ("answered", Some(700), Some(900))
        );
        assert!(!r.handover);
        // Frames after the race are nobody's.
        loop_.frame(Some(PING));
        settle().await;
        assert_eq!(loop_.records().len(), 1);
    }

    /// The pong of a keepalive sent before the change was on its way when the
    /// network moved: it is a frame, and the race goes on waiting for the pong
    /// of its own ping. So is a pong that echoes no stamp of ours.
    #[tokio::test(start_paused = true)]
    async fn a_pong_for_an_earlier_ping_is_a_frame_and_not_the_races_pong() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        probe(&loop_, Level::Shadow, &starts);
        tokio::time::sleep(ms(400)).await;
        loop_.frame(Some(PING - 1));
        tokio::time::sleep(ms(100)).await;
        // Not settled by it: the race is still listening for its pong.
        assert!(loop_.records().is_empty());
        loop_.frame(None);
        tokio::time::sleep(ms(400)).await;
        loop_.frame(Some(PING));
        settle().await;
        let records = loop_.records();
        assert_eq!(records.len(), 1);
        assert_eq!(
            (records[0].old, records[0].answer_ms, records[0].pong_ms),
            ("answered", Some(400), Some(900))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_socket_that_todays_rule_ends_reads_as_a_hand_over() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        probe(&loop_, Level::Shadow, &starts);
        tokio::time::sleep(secs(20)).await;
        loop_.ended(Some(("netchange_probe", Instant::now())));
        settle().await;
        let records = loop_.records();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert!(r.handover);
        assert_eq!((r.at_ms, r.wrong), (Some(2000), Some(false)));
        assert_eq!(
            (r.old, r.exit, r.end_ms),
            ("ended", Some("netchange_probe"), Some(20_000))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_connection_that_ends_without_a_name_is_still_an_end() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        probe(&loop_, Level::Shadow, &starts);
        tokio::time::sleep(secs(1)).await;
        loop_.ended(None);
        settle().await;
        let records = loop_.records();
        assert_eq!(records.len(), 1);
        assert_eq!(
            (records[0].exit, records[0].end_ms, records[0].handover),
            (Some(UNNAMED), Some(1_000), false)
        );
    }

    #[test]
    fn the_verb_follows_the_devices_key() {
        let loop_ = Loop::new();
        assert!(!loop_.began(Level::Off));
        assert!(loop_.began(Level::Shadow));
        assert!(loop_.began(Level::Act));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stand_in_loop_says_no_verb_and_races_nothing() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = Loop::never();
        assert!(!loop_.began(Level::Shadow));
        loop_.server_said("shadow", Level::Shadow);
        probe(&loop_, Level::Shadow, &starts);
        assert_eq!(starts.load(Ordering::Relaxed), 0);
    }

    /// A loopback server that takes one upgrade, reads its socket to the end,
    /// and says what the close frame held: its code and its reason.
    async fn one_upgrade() -> (
        String,
        tokio::sync::oneshot::Receiver<Option<(u16, String)>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("ws://{}/ws?role=agent", listener.local_addr().unwrap());
        let (said, closed) = tokio::sync::oneshot::channel();
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let mut close = None;
            while let Some(Ok(frame)) = ws.next().await {
                if let tungstenite::Message::Close(frame) = frame {
                    close = frame.map(|f| (u16::from(f.code), f.reason.to_string()));
                }
            }
            let _ = said.send(close);
        });
        (url, closed)
    }

    /// The whole of the wire in shadow: the upgrade, no hello, and a close
    /// whose reason the server reads as an unused probe.
    #[tokio::test]
    async fn an_unused_replacement_says_so_as_it_closes() {
        let (url, closed) = one_upgrade().await;
        let dial = Dial {
            url,
            credential: Credential::token("not-a-real-token"),
        };
        assert_eq!(dial_unused(dial, secs(10)).await, Dialled::Ready);
        let close = tokio::time::timeout(secs(10), closed)
            .await
            .expect("the server saw the socket end")
            .expect("the server said how");
        assert_eq!(close, Some((1000, UNUSED_HANDOVER_PROBE.to_string())));
    }

    /// A front that refuses the upgrade is a fact for the record: its status,
    /// and one dial only.
    #[tokio::test]
    async fn a_refused_replacement_is_recorded_by_its_status() {
        use crate::ws_connect::test_front::{self, Verdict};
        let (base, log) = test_front::start(|_| Verdict::Refuse(502, None)).await;
        let dial = Dial {
            url: format!("{base}/ws?role=agent"),
            credential: Credential::token("not-a-real-token"),
        };
        assert_eq!(
            dial_unused(dial, secs(10)).await,
            Dialled::Failed {
                word: "http",
                http: Some(502),
                io: None,
            }
        );
        assert_eq!(test_front::seen(&log).len(), 1);
    }

    /// A path that drops the header answers a bare 401, and the loop's own
    /// dial would then try once more with the token in the URL. A replacement
    /// nothing depends on does not: one dial, the token never in a URL, the
    /// refusal in the record, and no note for the loop's next dial to read.
    #[tokio::test]
    async fn a_replacement_never_moves_the_token_into_a_url() {
        use crate::ws_connect::test_front::{self, Verdict};
        use roomler_ai_remote_control::upgrade_auth::{self, Carrier};
        let (base, log) = test_front::start(|seen| {
            if seen.uri.contains("token=") {
                Verdict::Accept
            } else {
                Verdict::Refuse(401, None)
            }
        })
        .await;
        let dial = Dial {
            url: format!("{base}/ws?role=agent"),
            credential: Credential::token("not-a-real-token"),
        };
        assert_eq!(
            dial_unused(dial, secs(10)).await,
            Dialled::Failed {
                word: "http",
                http: Some(401),
                io: None,
            }
        );
        let seen = test_front::seen(&log);
        assert_eq!(seen.len(), 1, "one dial, and no redial: {seen:?}");
        assert!(!seen[0].uri.contains("token="), "{seen:?}");
        assert_eq!(
            upgrade_auth::query_form_notes().carrier_for(&format!("{base}/ws")),
            Carrier::Header,
            "and nothing noted"
        );
    }

    // ─── P5b: a race that may hand over ─────────────────────────────────────

    /// A race that may hand over: both sides say `act` and the connection
    /// keeps its sessions. Its replacement is ready after 300 ms, and counts
    /// into `away` if it is sent away.
    fn probe_act(loop_: &Loop, away: &Arc<AtomicUsize>) {
        loop_.probe_under(RULE, Level::Act, true, PING, "primary", kept(away, ms(300)));
    }

    /// The offer of the race `probe_act` started, at the rule's moment.
    async fn the_offer(loop_: &Loop) -> Offer<Fake> {
        tokio::time::timeout(secs(3), loop_.offered())
            .await
            .expect("the race offers its replacement at the rule's moment")
    }

    type OldFrame = Result<tungstenite::Message, tungstenite::Error>;

    /// The old socket's read half, and the end a test feeds it from.
    fn old_socket() -> (
        futures::channel::mpsc::UnboundedSender<OldFrame>,
        futures::channel::mpsc::UnboundedReceiver<OldFrame>,
    ) {
        futures::channel::mpsc::unbounded()
    }

    /// The server's goodbye to a connection a newer hello replaced.
    fn replaced_goodbye() -> tungstenite::Message {
        let goodbye = ServerMsg::Goodbye {
            reason: AgentCloseReason::ReplacedByNewerConnection,
            message: "replaced".into(),
        };
        tungstenite::Message::Text(serde_json::to_string(&goodbye).unwrap().into())
    }

    fn pong(stamp: u64) -> tungstenite::Message {
        tungstenite::Message::Pong(stamp.to_be_bytes().to_vec().into())
    }

    fn text(words: &str) -> tungstenite::Message {
        tungstenite::Message::Text(words.to_string().into())
    }

    /// A hand-over that was done is read as one whatever followed it, and the
    /// old socket's answer after it says it was wrong. The server's goodbye
    /// is no such answer.
    #[test]
    fn a_hand_over_that_was_done_is_judged_by_what_the_old_socket_said_after() {
        let done = Facts {
            dial: ready(300),
            took: Some(secs(2)),
            ended: Some((secs(2), "handover")),
            ..Facts::default()
        };
        let r = done.record(&RULE);
        assert!(r.handover && r.acted);
        assert_eq!(
            (r.wrong, r.old, r.exit, r.why),
            (Some(false), "ended", Some("handover"), None)
        );
        let answered = Facts {
            frame: Some(secs(9)),
            ..done
        }
        .record(&RULE);
        assert_eq!((answered.wrong, answered.old), (Some(true), "answered"));
        let bye = Facts {
            bye: Some(ms(2400)),
            ..done
        }
        .record(&RULE);
        assert_eq!(
            (bye.wrong, bye.old, bye.bye_ms),
            (Some(false), "ended", Some(2400))
        );
        // The look ends with the pong, or fifteen seconds past the rule's
        // moment. The connection's end does not end it: the hand-over is
        // what ended the connection.
        assert_eq!(done.settles_at(&RULE), Some(secs(17)));
        let ponged = Facts {
            frame: Some(secs(3)),
            pong: Some(secs(3)),
            ..done
        };
        assert_eq!(ponged.settles_at(&RULE), Some(ms(300)));
    }

    #[tokio::test(start_paused = true)]
    async fn a_silent_socket_hands_over_to_its_replacement() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        let started = Instant::now();
        probe_act(&loop_, &away);
        assert!(loop_.may_offer());
        // Offered at the rule's moment: two seconds, for a dial of 300 ms.
        let offer = the_offer(&loop_).await;
        assert_eq!(started.elapsed(), secs(2));
        let (_feed, old) = old_socket();
        let _next: Fake = loop_.took(offer, old);
        assert!(!loop_.may_offer());
        loop_.ended(Some(("handover", Instant::now())));
        // The old socket is read for fifteen seconds past the rule's moment.
        tokio::time::sleep(RULE.wrong_within - ms(1)).await;
        assert!(loop_.records().is_empty());
        tokio::time::sleep(ms(2)).await;
        let records = loop_.records();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert!(r.handover && r.acted);
        assert_eq!(
            (r.at_ms, r.wrong, r.why, r.bye_ms),
            (Some(2000), Some(false), None, None)
        );
        assert_eq!(
            (r.old, r.exit, r.end_ms),
            ("ended", Some("handover"), Some(2000))
        );
        // The replacement was taken, not sent away.
        assert_eq!(away.load(Ordering::Relaxed), 0);
    }

    /// A hand-over on `loop_`, done at the rule's moment. Returns the end a
    /// test feeds the old socket from.
    async fn hand_over(
        loop_: &Loop,
        away: &Arc<AtomicUsize>,
    ) -> futures::channel::mpsc::UnboundedSender<OldFrame> {
        probe_act(loop_, away);
        let offer = the_offer(loop_).await;
        let (feed, old) = old_socket();
        let _next: Fake = loop_.took(offer, old);
        loop_.ended(Some(("handover", Instant::now())));
        feed
    }

    /// The pong of the probe's own ping, after the hand-over: the old socket
    /// carried the ping up and its answer down. The hand-over was wrong, and
    /// there is nothing more to learn.
    #[tokio::test(start_paused = true)]
    async fn the_old_sockets_pong_after_a_hand_over_says_it_was_wrong() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        let feed = hand_over(&loop_, &away).await;
        tokio::time::sleep(secs(3)).await;
        feed.unbounded_send(Ok(pong(PING))).unwrap();
        settle().await;
        let records = loop_.records();
        assert_eq!(records.len(), 1, "the pong ends the look");
        let r = &records[0];
        assert!(r.handover && r.acted);
        assert_eq!(
            (r.old, r.answer_ms, r.pong_ms, r.wrong, r.bye_ms),
            ("answered", Some(5000), Some(5000), Some(true), None)
        );
    }

    /// Any other frame of the old connection's says the same, and the look
    /// goes on to its end for the pong.
    #[tokio::test(start_paused = true)]
    async fn a_frame_after_a_hand_over_says_it_was_wrong() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        let feed = hand_over(&loop_, &away).await;
        tokio::time::sleep(secs(1)).await;
        // A keepalive's pong from before the change is a frame like any other.
        feed.unbounded_send(Ok(pong(PING - 1))).unwrap();
        tokio::time::sleep(RULE.wrong_within).await;
        let r = &loop_.records()[0];
        assert!(r.acted);
        assert_eq!(
            (r.old, r.answer_ms, r.pong_ms, r.wrong),
            ("answered", Some(3000), None, Some(true))
        );
    }

    /// The server's goodbye to the connection the replacement replaced, and
    /// the close after it, reach the old socket where the path still delivers
    /// to the device. The hand-over caused them: they are told apart, and the
    /// hand-over is not wrong by them.
    #[tokio::test(start_paused = true)]
    async fn the_servers_goodbye_after_a_hand_over_is_recorded_and_not_counted() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        let feed = hand_over(&loop_, &away).await;
        tokio::time::sleep(ms(400)).await;
        feed.unbounded_send(Ok(replaced_goodbye())).unwrap();
        feed.unbounded_send(Ok(tungstenite::Message::Close(None)))
            .unwrap();
        drop(feed);
        tokio::time::sleep(RULE.wrong_within).await;
        let records = loop_.records();
        assert_eq!(records.len(), 1);
        let r = &records[0];
        assert!(r.handover && r.acted);
        assert_eq!(
            (r.old, r.answer_ms, r.wrong, r.bye_ms),
            ("ended", None, Some(false), Some(2400))
        );
        assert_eq!(r.exit, Some("handover"));
    }

    /// The old socket's first frame takes back a replacement the loop has not
    /// come for: it showed life first.
    #[tokio::test(start_paused = true)]
    async fn a_frame_before_the_loop_comes_takes_the_offer_back() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        probe_act(&loop_, &away);
        tokio::time::sleep(secs(2) + ms(1)).await;
        assert!(loop_.may_offer(), "offered, and waiting for the loop");
        loop_.frame(None);
        assert!(!loop_.may_offer());
        assert_eq!(away.load(Ordering::Relaxed), 1);
        let none = tokio::time::timeout(ms(10), loop_.offered()).await;
        assert!(none.is_err(), "nothing is left to take");
        loop_.frame(Some(PING));
        settle().await;
        let r = &loop_.records()[0];
        assert!(r.handover && !r.acted);
        assert_eq!((r.why, r.wrong), (Some("answered"), Some(true)));
    }

    /// The loop's no, and its word, are the record's.
    #[tokio::test(start_paused = true)]
    async fn a_replacement_the_loop_sends_away_is_recorded_with_its_word() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        probe_act(&loop_, &away);
        let offer = the_offer(&loop_).await;
        loop_.declined(offer, "token");
        assert!(!loop_.may_offer());
        assert_eq!(away.load(Ordering::Relaxed), 1);
        tokio::time::sleep(secs(18)).await;
        loop_.ended(Some(("netchange_probe", Instant::now())));
        settle().await;
        let r = &loop_.records()[0];
        assert!(r.handover && !r.acted);
        assert_eq!(
            (r.why, r.wrong, r.exit, r.end_ms),
            (
                Some("token"),
                Some(false),
                Some("netchange_probe"),
                Some(20_000)
            )
        );
    }

    /// A connection that keeps no session through its loss hands nothing
    /// over: its race is the one `shadow` runs, and its record says why. A
    /// race at `shadow` has no why to give.
    #[tokio::test(start_paused = true)]
    async fn a_connection_that_keeps_no_session_races_as_shadow_does() {
        let away = Arc::new(AtomicUsize::new(0));
        let acts = told("act");
        acts.probe_under(
            RULE,
            Level::Act,
            false,
            PING,
            "primary",
            kept(&away, ms(300)),
        );
        let shadows = told("act");
        shadows.probe_under(
            RULE,
            Level::Shadow,
            true,
            PING,
            "primary",
            kept(&away, ms(300)),
        );
        assert!(!acts.may_offer() && !shadows.may_offer());
        tokio::time::sleep(secs(20)).await;
        for loop_ in [&acts, &shadows] {
            loop_.ended(Some(("netchange_probe", Instant::now())));
        }
        settle().await;
        let (act, shadow) = (&acts.records()[0], &shadows.records()[0]);
        assert!(act.handover && !act.acted && shadow.handover && !shadow.acted);
        assert_eq!((act.why, shadow.why), (Some("no_window"), None));
        assert_eq!(
            away.load(Ordering::Relaxed),
            0,
            "neither dial kept a socket"
        );
    }

    /// A replacement the loop never comes for goes back when its race ends.
    #[tokio::test(start_paused = true)]
    async fn an_offer_the_loop_never_takes_goes_back_with_the_race() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        probe_act(&loop_, &away);
        tokio::time::sleep(RULE.watch + ms(1)).await;
        assert!(!loop_.may_offer());
        assert_eq!(away.load(Ordering::Relaxed), 1);
        let r = &loop_.records()[0];
        assert!(r.handover && !r.acted);
        assert_eq!((r.old, r.why), ("silent", Some("untaken")));
    }

    /// And so does one whose connection ends first, by any exit.
    #[tokio::test(start_paused = true)]
    async fn the_connections_end_takes_the_offer_back() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = told("act");
        probe_act(&loop_, &away);
        tokio::time::sleep(secs(2) + ms(1)).await;
        loop_.ended(Some(("server_closed", Instant::now())));
        assert!(!loop_.may_offer());
        assert_eq!(away.load(Ordering::Relaxed), 1);
        settle().await;
        let r = &loop_.records()[0];
        assert!(r.handover && !r.acted);
        assert_eq!((r.why, r.exit), (Some("ended"), Some("server_closed")));
    }

    /// The race's offer is refused where the old socket spoke, or the
    /// connection ended, between the race's last look and the offer.
    #[tokio::test(start_paused = true)]
    async fn an_offer_after_a_frame_or_the_end_is_refused() {
        let away = Arc::new(AtomicUsize::new(0));
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = told("shadow");
        probe(&loop_, Level::Shadow, &starts);
        let until = Instant::now() + secs(15);
        loop_.frame(None);
        let refused = loop_.offer(1, Fake(away.clone()), PING, until);
        assert_eq!(refused.err(), Some("answered"));
        loop_.ended(None);
        let refused = loop_.offer(1, Fake(away.clone()), PING, until);
        assert_eq!(refused.err(), Some("ended"));
        assert_eq!(away.load(Ordering::Relaxed), 2);
    }

    /// Wrong hand-overs count inside ten minutes, and the third holds the
    /// loop for an hour.
    #[test]
    fn three_wrong_hand_overs_inside_ten_minutes_start_a_hold() {
        let loop_ = Loop::new();
        let mut state = loop_.state();
        let t0 = Instant::now();
        assert!(!state.wrong_at(t0, &RULE));
        assert!(!state.wrong_at(t0 + secs(300), &RULE));
        // The first is more than ten minutes old by now: two are counted.
        assert!(!state.wrong_at(t0 + secs(601), &RULE));
        assert!(!state.held_at(t0 + secs(601)));
        assert!(state.wrong_at(t0 + secs(900), &RULE));
        let held = t0 + secs(900);
        assert!(state.held_at(held + RULE.hold - ms(1)));
        assert!(!state.held_at(held + RULE.hold));
        // The count started again with the hold.
        assert!(!state.wrong_at(held + secs(1), &RULE));
        assert!(!state.wrong_at(held + secs(2), &RULE));
    }

    /// One connection of `loop_` that says `act` on both sides.
    fn next_connection(loop_: &Loop) {
        assert!(loop_.began(Level::Act));
        loop_.server_said("act", Level::Act);
    }

    /// Three hand-overs whose old socket answered after all, a minute apart:
    /// the third holds the loop. Its next races hand nothing over and say
    /// `held`, and after the hold the loop hands over again.
    #[tokio::test(start_paused = true)]
    async fn a_loop_whose_hand_overs_were_wrong_is_held_and_then_let_go() {
        let away = Arc::new(AtomicUsize::new(0));
        let loop_ = Loop::new();
        for _ in 0..RULE.wrong_limit {
            next_connection(&loop_);
            let feed = hand_over(&loop_, &away).await;
            tokio::time::sleep(secs(1)).await;
            feed.unbounded_send(Ok(pong(PING))).unwrap();
            tokio::time::sleep(RULE.min_gap).await;
        }
        let wrong = loop_.records();
        assert_eq!(wrong.len(), RULE.wrong_limit);
        assert!(wrong.iter().all(|r| r.acted && r.wrong == Some(true)));

        next_connection(&loop_);
        probe_act(&loop_, &away);
        assert!(!loop_.may_offer(), "held");
        tokio::time::sleep(secs(20)).await;
        loop_.ended(Some(("netchange_probe", Instant::now())));
        settle().await;
        let held = loop_.records().pop().unwrap();
        assert!(held.handover && !held.acted);
        assert_eq!(held.why, Some("held"));

        tokio::time::sleep(RULE.hold).await;
        next_connection(&loop_);
        probe_act(&loop_, &away);
        assert!(loop_.may_offer(), "the hold is over");
        assert_eq!(away.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn after_a_hand_over_the_servers_goodbye_is_told_apart_from_an_answer() {
        use tungstenite::Message;
        assert_eq!(after(&pong(PING), PING), After::Pong);
        assert_eq!(after(&pong(PING + 1), PING), After::Pong);
        // An earlier keepalive's pong, and one that echoes no stamp of ours.
        assert_eq!(after(&pong(PING - 1), PING), After::Frame);
        assert_eq!(
            after(&Message::Pong(Vec::<u8>::new().into()), PING),
            After::Frame
        );
        assert_eq!(after(&replaced_goodbye(), PING), After::Bye);
        assert_eq!(after(&Message::Close(None), PING), After::Bye);
        // Any other goodbye is a frame of the old connection's, and so is
        // every other text and every binary frame.
        let deleted = ServerMsg::Goodbye {
            reason: AgentCloseReason::AgentDeleted,
            message: "deleted".into(),
        };
        let deleted = text(&serde_json::to_string(&deleted).unwrap());
        assert_eq!(after(&deleted, PING), After::Frame);
        assert_eq!(after(&text("not json"), PING), After::Frame);
        assert_eq!(
            after(&Message::Binary(vec![1u8].into()), PING),
            After::Frame
        );
    }

    /// What a look told, in a word each.
    fn told_words(seen: &mut mpsc::Receiver<Seen>) -> Vec<&'static str> {
        let mut words = Vec::new();
        while let Ok(told) = seen.try_recv() {
            words.push(match told {
                Seen::Bye { .. } => "bye",
                Seen::Frame { pong: true, .. } => "pong",
                Seen::Frame { pong: false, .. } => "frame",
                _ => "other",
            });
        }
        words
    }

    #[tokio::test(start_paused = true)]
    async fn the_look_after_tells_each_thing_once_and_ends_with_the_pong() {
        let (tell, mut seen) = mpsc::channel(SEEN_CAP);
        let (feed, old) = old_socket();
        let frames = [
            replaced_goodbye(),
            text("one"),
            replaced_goodbye(),
            text("two"),
            pong(PING - 1),
            pong(PING),
            text("after the pong"),
        ];
        for frame in frames {
            feed.unbounded_send(Ok(frame)).unwrap();
        }
        look_after(old, PING, Instant::now() + secs(15), tell).await;
        assert_eq!(told_words(&mut seen), ["bye", "frame", "pong"]);
    }

    /// A silent socket is read to the deadline and no longer. A socket that
    /// ends or fails ends the look at once, and neither is a frame.
    #[tokio::test(start_paused = true)]
    async fn the_look_after_ends_at_its_deadline_or_with_the_socket() {
        let started = Instant::now();
        let (tell, mut seen) = mpsc::channel(SEEN_CAP);
        let (_silent, old) = old_socket();
        look_after(old, PING, started + secs(15), tell.clone()).await;
        assert_eq!(started.elapsed(), secs(15));
        let (feed, old) = old_socket();
        drop(feed);
        look_after(old, PING, started + secs(60), tell.clone()).await;
        let (feed, old) = old_socket();
        feed.unbounded_send(Err(tungstenite::Error::ConnectionClosed))
            .unwrap();
        look_after(old, PING, started + secs(60), tell).await;
        assert_eq!(started.elapsed(), secs(15));
        assert!(told_words(&mut seen).is_empty());
    }

    /// The names the lines `f` writes can carry, read off their events.
    fn field_names(f: impl FnOnce()) -> Vec<&'static str> {
        use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

        #[derive(Clone, Default)]
        struct Names(Arc<std::sync::Mutex<Vec<&'static str>>>);
        impl<S: tracing::Subscriber> Layer<S> for Names {
            fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
                let fields = event.metadata().fields();
                self.0
                    .lock()
                    .unwrap()
                    .extend(fields.iter().map(|f| f.name()));
            }
        }
        let names = Names::default();
        roomler_log_capture::with_default(tracing_subscriber::registry().with(names.clone()), f);
        let names = names.0.lock().unwrap();
        names
            .iter()
            .copied()
            .filter(|name| *name != "message")
            .collect()
    }

    /// The fleet read (`scripts/handover-shadow-read.cjs`) finds a record by
    /// the start of its message and reads it by its fields' names. A rename
    /// here alone would leave that read with no race, and a verdict over
    /// nothing.
    #[test]
    fn the_reader_reads_the_record_the_daemon_writes() {
        let reader = include_str!("../../../scripts/handover-shadow-read.cjs");
        let named = |name: &str| {
            let start = format!("const {name} = ");
            reader
                .lines()
                .find_map(|line| line.strip_prefix(start.as_str()))
                .and_then(|rest| rest.strip_suffix(';'))
                .unwrap_or_else(|| panic!("the reader names {name}"))
        };
        // Its text search and its filter go by the phrase.
        let phrase = named("PHRASE").trim_matches('\'');
        assert!(
            RECORD_MSG.starts_with(phrase),
            "{phrase:?} starts {RECORD_MSG:?}"
        );
        // Its fields are the record's, in the order a line writes them.
        let reads: Vec<&str> = named("FIELDS")
            .trim_matches(['[', ']'])
            .split(", ")
            .map(|field| field.trim_matches('\''))
            .collect();
        let record = Facts::default().record(&RULE);
        let writes = field_names(|| record.log("primary", Level::Shadow, true));
        assert_eq!(reads, writes);
        // A hold is found by the start of its own line.
        let hold = named("HOLD_PHRASE").trim_matches('\'');
        assert!(HOLD_MSG.starts_with(hold), "{hold:?} starts {HOLD_MSG:?}");
        // And the three times it reads a record by are the rule's.
        let ms_of = |name: &str| named(name).parse::<u128>().unwrap();
        assert_eq!(ms_of("WRONG_WITHIN_MS"), RULE.wrong_within.as_millis());
        assert_eq!(ms_of("WATCH_MS"), RULE.watch.as_millis());
        assert_eq!(
            ms_of("SETTLES_WITHIN_MS"),
            (RULE.watch + RULE.pong_grace).as_millis()
        );
    }

    /// What FR-165 P0's read (`scripts/netchange-read.cjs`) names `name`: the
    /// rest of the one line its `const` is written on, without the `;`.
    fn netchange_named(name: &str) -> &'static str {
        let start = format!("const {name} = ");
        include_str!("../../../scripts/netchange-read.cjs")
            .lines()
            .find_map(|line| line.strip_prefix(start.as_str()))
            .and_then(|rest| rest.strip_suffix(';'))
            .unwrap_or_else(|| panic!("the reader names {name}"))
    }

    /// FR-165 P0's read finds a race and a hold by the start of their lines
    /// and reads a race by its fields' names. A change here alone would leave
    /// that read with no race to set against the change that started it.
    #[test]
    fn the_netchange_reader_finds_the_race_and_the_hold() {
        // A string as the reader writes it: in one kind of quote, with no escape.
        let text = |name: &str| {
            let quoted = netchange_named(name);
            let inner = quoted
                .strip_prefix('\'')
                .and_then(|rest| rest.strip_suffix('\''))
                .or_else(|| {
                    quoted
                        .strip_prefix('"')
                        .and_then(|rest| rest.strip_suffix('"'))
                })
                .unwrap_or_else(|| panic!("{name} is a string: {quoted}"));
            assert!(!inner.contains('\\'), "{name} holds no escape: {inner}");
            inner
        };
        // The pattern of a kind, as the server's filter matches it.
        let kind = |name: &str| {
            let start = format!("['{name}', '^");
            include_str!("../../../scripts/netchange-read.cjs")
                .lines()
                .find_map(|line| line.trim().strip_prefix(start.as_str()))
                .and_then(|rest| rest.strip_suffix("'],"))
                .unwrap_or_else(|| panic!("the reader has the kind {name}"))
        };
        // The lines, whole, and the starts the server finds them by.
        assert_eq!(text("RACE_MSG"), RECORD_MSG);
        assert_eq!(text("HOLD_MSG"), HOLD_MSG);
        assert!(RECORD_MSG.starts_with(kind("race")), "{}", kind("race"));
        assert!(HOLD_MSG.starts_with(kind("hold")), "{}", kind("hold"));
        // Every field it reads is a field of the record's line.
        let record = Facts::default().record(&RULE);
        let writes = field_names(|| record.log("primary", Level::Shadow, true));
        let reads: Vec<&str> = netchange_named("RACE_FIELDS")
            .trim_matches(['[', ']'])
            .split(", ")
            .map(|field| field.trim_matches('\''))
            .collect();
        for field in &reads {
            assert!(
                writes.iter().any(|name| name == field),
                "the record writes {field}: {writes:?}"
            );
        }
    }

    /// FR-165 P0's read times a race from its record's own times with the
    /// rule's numbers (`raceRanMs`, after [`Facts::settles_at`]): the race
    /// began that long before its record, and the probe written then is the
    /// one that started it. A rule changed here alone would leave that read
    /// pairing a race with another change's probe, or with none.
    #[test]
    fn the_netchange_reader_times_a_race_by_the_rule() {
        let ms_of = |name: &str| {
            netchange_named(name)
                .parse::<u128>()
                .unwrap_or_else(|_| panic!("{name} is a number"))
        };
        assert_eq!(ms_of("FLOOR_MS"), RULE.floor.as_millis());
        assert_eq!(ms_of("DIAL_FACTOR"), u128::from(RULE.dial_factor));
        assert_eq!(ms_of("WRONG_WITHIN_MS"), RULE.wrong_within.as_millis());
        assert_eq!(ms_of("WATCH_MS"), RULE.watch.as_millis());
        assert_eq!(ms_of("PONG_GRACE_MS"), RULE.pong_grace.as_millis());
        // And its bound: a frame at the end of the watch and its grace. A
        // hand-over decided by the end of the window looks less long, and a
        // dial is cut at its budget.
        let longest = (RULE.watch + RULE.pong_grace)
            .max(RULE.window + RULE.wrong_within)
            .max(RULE.dial_budget);
        assert_eq!(ms_of("SETTLES_WITHIN_MS"), longest.as_millis());
    }
}
