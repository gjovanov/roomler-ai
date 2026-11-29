// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-22 Part 5, P5a — the control socket's hand-over, in shadow.
//!
//! When the network changes under a control socket, the loop pings it and
//! gives a silent one two windows of ten seconds before it lets it go
//! (`WS_NETCHANGE_PROBE_DEADLINE`). Part 5 opens a replacement beside it at
//! once and lets the two race: the old socket's first frame, against a wait of
//! at least two seconds and at least twice the replacement's dial.
//!
//! P5a runs that race and acts on none of it. The replacement is closed unused
//! as soon as its upgrade answers, and one log line per network change says
//! what the race saw and what the rule would have done ([`Record`]). The
//! hand-over itself is P5b.
//!
//! Three parts:
//! - [`Rule`] and [`Facts`]: the rule, and what one race saw. No clock and no
//!   socket.
//! - [`watch`]: one race on the clock. The dial, the old socket's frames and
//!   its end go in, the facts come out.
//! - [`Handover`]: one loop's handle. The loop tells it what it sees and never
//!   waits on it.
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

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use futures::StreamExt;
use roomler_ai_remote_control::handover::Level;
use roomler_ai_remote_control::models::RpcCap;
use roomler_ai_remote_control::ws_close::UNUSED_HANDOVER_PROBE;
use tokio::sync::mpsc;
use tokio::time::Instant;
use tokio_tungstenite::tungstenite;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tracing::{debug, info};

use crate::ws_connect::{Dial, Ws};

/// The log line of one race, whole: what a fleet read of `agent_logs` matches.
pub(crate) const RECORD_MSG: &str =
    "control socket hand-over, shadow: what the race at this network change saw (FR-22 P5a)";

/// The most this build does with the device's key. P5b raises it to `act`.
pub(crate) const DEVICE_CEILING: Level = Level::Shadow;

/// The device's own say: its `control_ws_handover` key, as this build reads it.
/// Unset is `shadow`. `act` reads as `shadow`, the most this build does. A
/// word that names no level is `off`, so a typo never turns a device on.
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

/// The rule's numbers. They are first values: P5b sets them from P5a's
/// records, which is why a record keeps the raw times beside the verdict.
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
    /// already damps its MAJORs, and this does not rest on that.
    pub min_gap: Duration,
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
    fn settles_at(&self, rule: &Rule) -> Option<Duration> {
        let (dialled, _) = self.dial?;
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
        let handover = decides.filter(|at| *at <= rule.window && !spoke_by(*at) && !over_by(*at));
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
    /// A hand-over the old socket answered after: it worked after all.
    pub wrong: Option<bool>,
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
}

/// The exit of a connection whose loop is gone: its process is stopping.
const LOOP_GONE: &str = "loop_gone";

/// The exit of a connection that ended without naming one (a `?` way out).
const UNNAMED: &str = "unnamed";

/// One race on the clock, from the probe at `started` until there is nothing
/// more to learn ([`Facts::settles_at`]). `dial` is the replacement's dial
/// and is cut at [`Rule::dial_budget`]. `seen` is what the loop tells of the
/// old socket.
pub(crate) async fn watch<D>(
    rule: Rule,
    started: Instant,
    dial: D,
    mut seen: mpsc::Receiver<Seen>,
) -> Facts
where
    D: Future<Output = Dialled>,
{
    let since = |at: Instant| at.saturating_duration_since(started);
    let mut facts = Facts::default();
    let dial = tokio::time::timeout_at(started + rule.dial_budget, dial);
    tokio::pin!(dial);
    let mut listening = true;
    loop {
        let settles = facts.settles_at(&rule).map(|at| started + at);
        if settles.is_some_and(|at| Instant::now() >= at) {
            return facts;
        }
        tokio::select! {
            dialled = &mut dial, if facts.dial.is_none() => {
                let how = dialled.unwrap_or(Dialled::TimedOut);
                facts.dial = Some((since(Instant::now()), how));
            }
            told = seen.recv(), if listening => match told {
                Some(Seen::Frame { at, pong }) => facts.saw_frame(since(at), pong),
                Some(Seen::Ended { at, how }) => facts.saw_end(since(at), how),
                None => {
                    listening = false;
                    facts.saw_end(since(Instant::now()), LOOP_GONE);
                }
            },
            _ = until(settles) => {}
        }
    }
}

async fn until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// The replacement's dial, through the loop's own dial path and up to the
/// upgrade's answer. No hello is said on it, so the server registers nothing.
/// It is closed at once, with the reason the server reads as exactly this
/// ([`UNUSED_HANDOVER_PROBE`]). The goodbye runs on a task of its own, so the
/// time this takes is the upgrade's and not the goodbye's.
///
/// ⚠️ It touches no credential state. A refusal here is a fact for the record,
/// and only the loop's own dial marks a token refused or accepted. It carries
/// the token the way this endpoint's dials carry it now and in no other
/// ([`crate::ws_connect::dial_as_noted`]): a dial nothing depends on never
/// moves a token into a URL, and never notes that an endpoint needs it there.
/// A failed dial asks the address cache to look again, as every failed dial
/// does, and the remembered address stays until a lookup finds another.
pub(crate) async fn dial_unused(dial: Dial, budget: Duration) -> Dialled {
    match crate::ws_connect::dial_as_noted(&dial, budget).await {
        Ok(Ok((ws, _answer))) => {
            tokio::spawn(close_unused(ws));
            Dialled::Ready
        }
        Ok(Err(e)) => Dialled::failed(&e),
        Err(_) => Dialled::TimedOut,
    }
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

/// What a race is ever told: its first frame, its first pong and its end. One
/// place to spare.
const SEEN_CAP: usize = 4;

/// One control loop's handle on the hand-over. It clones as cheaply as the
/// `OrgCtx` that carries it, and every clone is the same loop's.
///
/// The loop calls it and never waits on it. Each call takes a lock for a few
/// instructions, and [`Self::frame`] takes none while no race is listening.
#[derive(Clone)]
pub(crate) struct Handover(Arc<Shared>);

struct Shared {
    /// A loop that speaks to no fleet server: the stand-in control plane.
    never: bool,
    /// A race is waiting for the old socket's frames. [`Handover::frame`]
    /// reads this on every frame, so the lock is taken only while one is.
    listening: AtomicBool,
    state: Mutex<State>,
    /// A test's eyes: every record, as it was logged.
    #[cfg(test)]
    records: Mutex<Vec<Record>>,
}

struct State {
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
}

struct Race {
    id: u64,
    /// The stamp of the ping the loop sent at this race's probe.
    ping: u64,
    seen: mpsc::Sender<Seen>,
    told_frame: bool,
    told_pong: bool,
}

impl Handover {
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
            state: Mutex::new(State {
                server: Level::Off,
                asked: false,
                race: None,
                races: 0,
                last: None,
            }),
            #[cfg(test)]
            records: Mutex::new(Vec::new()),
        }))
    }

    fn state(&self) -> MutexGuard<'_, State> {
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
    pub(crate) fn frame(&self, pong: Option<u64>) {
        if !self.0.listening.load(Ordering::Relaxed) {
            return;
        }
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
    }

    /// The loop's connection ended: by the exit `how` names, at that moment,
    /// or with none named. A running race is told and goes on by itself to
    /// its record. The next connection starts with a server that has said
    /// nothing.
    pub(crate) fn ended(&self, how: Option<(&'static str, Instant)>) {
        let mut state = self.state();
        state.server = Level::Off;
        state.asked = false;
        self.0.listening.store(false, Ordering::Relaxed);
        if let Some(race) = state.race.take() {
            let (how, at) = how.unwrap_or((UNNAMED, Instant::now()));
            let _ = race.seen.try_send(Seen::Ended { at, how });
        }
    }

    /// The loop pinged its socket after a MAJOR network change. Where the
    /// device's key and this connection's server both say `shadow` or more, a
    /// race starts: `dial` makes the replacement's dial, given its budget.
    /// `keeps` is whether this connection keeps its sessions through its loss
    /// (FR-138: its server's window is open now), which is where P5b will
    /// act. `ping` is the stamp of the ping the loop just sent: the race's
    /// pong is the one that answers it, or a later one ([`Self::frame`]).
    ///
    /// One race at a time for a loop, and [`Rule::min_gap`] between two starts.
    pub(crate) fn probe<D>(
        &self,
        device: Level,
        keeps: bool,
        ping: u64,
        org: &str,
        dial: impl FnOnce(Duration) -> D,
    ) where
        D: Future<Output = Dialled> + Send + 'static,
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
        dial: impl FnOnce(Duration) -> D,
    ) where
        D: Future<Output = Dialled> + Send + 'static,
    {
        if self.0.never {
            return;
        }
        let started = Instant::now();
        let (id, seen, level) = {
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
            (id, seen, level)
        };
        let dial = dial(rule.dial_budget);
        // Weak, so a loop that is gone ends its race: the queue closes.
        let shared = Arc::downgrade(&self.0);
        let org = org.to_string();
        tokio::spawn(async move {
            let facts = watch(rule, started, dial, seen).await;
            let record = facts.record(&rule);
            record.log(&org, level, keeps);
            if let Some(shared) = Weak::upgrade(&shared) {
                Handover(shared).finished(id, record);
            }
        });
    }

    /// A race is over. Its place is free for the next network change, unless
    /// the connection's end freed it already.
    #[cfg_attr(not(test), allow(unused_variables))]
    fn finished(&self, id: u64, record: Record) {
        {
            let mut state = self.state();
            if state.race.as_ref().is_some_and(|race| race.id == id) {
                state.race = None;
                self.0.listening.store(false, Ordering::Relaxed);
            }
        }
        #[cfg(test)]
        self.0
            .records
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push(record);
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
            ended: None,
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
    fn the_devices_key_reads_shadow_unless_it_says_off() {
        for (key, level) in [
            (None, Level::Shadow),
            (Some(""), Level::Shadow),
            (Some("  "), Level::Shadow),
            (Some("shadow"), Level::Shadow),
            (Some(" Shadow "), Level::Shadow),
            (Some("off"), Level::Off),
            (Some("OFF"), Level::Off),
            // The most this build does.
            (Some("act"), Level::Shadow),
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
                ended: None,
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

    type BoxedDial = Pin<Box<dyn Future<Output = Dialled> + Send>>;

    /// A replacement's dial that counts its starts and is ready 300 ms later.
    fn counted(starts: &Arc<AtomicUsize>) -> impl FnOnce(Duration) -> BoxedDial {
        let starts = starts.clone();
        move |_budget| {
            starts.fetch_add(1, Ordering::Relaxed);
            Box::pin(dial_in(ms(300), Dialled::Ready))
        }
    }

    /// A loop whose connection is up, whose hello asked, and whose server
    /// said `word`.
    fn told(word: &str) -> Handover {
        let loop_ = Handover::new();
        assert!(loop_.began(Level::Shadow));
        loop_.server_said(word, Level::Shadow);
        loop_
    }

    /// The stamp of the ping every test race's probe sent.
    const PING: u64 = 5_000;

    /// `probe`, under the first rule, for a connection that keeps its sessions.
    fn probe(loop_: &Handover, device: Level, starts: &Arc<AtomicUsize>) {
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
        let silent = Handover::new();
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
        let loop_ = Handover::new();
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
        let loop_ = Handover::new();
        assert!(!loop_.began(Level::Off));
        assert!(loop_.began(Level::Shadow));
        assert!(loop_.began(Level::Act));
    }

    #[tokio::test(start_paused = true)]
    async fn a_stand_in_loop_says_no_verb_and_races_nothing() {
        let starts = Arc::new(AtomicUsize::new(0));
        let loop_ = Handover::never();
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
        // Two dispatchers, never one: with one, a callsite's interest is taken
        // once for every thread.
        let _second = tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default());
        tracing::subscriber::with_default(tracing_subscriber::registry().with(names.clone()), f);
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
        // And the three times it reads a record by are the rule's.
        let ms_of = |name: &str| named(name).parse::<u128>().unwrap();
        assert_eq!(ms_of("WRONG_WITHIN_MS"), RULE.wrong_within.as_millis());
        assert_eq!(ms_of("WATCH_MS"), RULE.watch.as_millis());
        assert_eq!(
            ms_of("SETTLES_WITHIN_MS"),
            (RULE.watch + RULE.pong_grace).as_millis()
        );
    }
}
