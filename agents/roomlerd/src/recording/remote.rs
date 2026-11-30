// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-85 P3b — the device's half of REMOTE recording.
//!
//! A controller already in a session asks, over the session's own `record`
//! DataChannel, to record this screen. The recording is made HERE, by the same
//! recorder a local one uses, and stays here; the server only ever sees the
//! grant (P3a) and what this side reports about it. The channel exists only on
//! a session whose grant holds `Permissions::RECORD`, which the hub strips
//! unless the controller may record AND this device advertises `record`.
//!
//! A start passes, in order (each refusal is named on the channel and
//! reported to the server):
//!
//! | # | gate | refusal |
//! |---|---|---|
//! | 1 | the owner's `record_remote_enabled`, read NOW | `disabled_on_device` |
//! | 2 | a recorder can run in this process | `unavailable` |
//! | 3 | computer audio asked for: this build can record it at all ([`super::system_audio_supported`]: the `audio` feature on Windows or Linux — a fact about the device that no setting fixes, so it is named BEFORE the owner's gate; #1760) | `audio_unsupported` |
//! | 4 | computer audio asked for: `record_remote_audio` | `audio_not_allowed` |
//! | 5 | one recording at a time | `busy` |
//! | 6 | one start at a time per session | `already_starting` |
//! | 7 | a session consented ON THE HOST asks the host again (a fresh prompt id, never the session's); a deny is final for [`DENY_COOLDOWN`] | `consent_denied`, `consent_timeout`, `no_prompt_surface`, `rate_limited` |
//! | 8 | something ON SCREEN says "recording" before the first frame: the daemon's badge (Windows) or the companion's banner | `no_indicator_surface` |
//!
//! Gates 3 and 4 are ONE predicate, [`audio_unavailable`], which also decides
//! whether `remote-audio` is advertised and is stamped on every
//! `rc:record.state` (`audio_unavailable`), so the viewer greys its
//! "Include what the computer plays" box out with the reason instead of
//! offering a start that can only fail.
//!
//! P1f — **the unattended exception to gate 8.** A service with nobody signed
//! in (SYSTEM or root, no console user) records a remote session with no
//! banner, because there is nobody to show one to: the owner's gate 1 is
//! what allows it, the controller is told (`unattended: true` on the state),
//! and the recorder is the daemon itself writing into the daemon's own folder,
//! locked to the service side, never a person's. Someone who signs in is
//! never recorded without a banner:
//! - the identity is decided ONCE, before the indicator is skipped, and the
//!   manager refuses the launch if it no longer holds;
//! - an unattended recording already running is stopped `session_changed` the
//!   moment someone signs in ([`Handler::follow`], every tick).
//!
//! All three read who is signed in FRESH: a cached "nobody" read twice within
//! milliseconds is one observation, and review found the launch re-check a
//! no-op on the cache before this was so. A LOCAL recording still needs
//! someone at the device.
//!
//! #3830 — each waits for that answer `launch::unix::CONSOLE_LOOKUP_WAIT` at
//! most, off the async runtime, and an answer not had in that time is NOT
//! CONFIRMED (`Refusal::NotKnownYet`): the start is refused, and the
//! unattended recording is stopped, as for a sign-in. An ATTENDED recording
//! is never asked: its person is at the screen with its banner up, and a hung
//! logind cannot change who that is.
//!
//! The microphone is not a remote option: [`RecordingManager::start_remote`]
//! has no parameter for it.
//!
//! P3b-3 — **a recording outlives its session for the re-attach grace.** The
//! reconnect ladder mints a new session id on every drop, and a relay flap or
//! a reloaded viewer must not cost a recording. When the session that owns a
//! recording goes, the recording is DETACHED, not stopped:
//! - its banner stays up, marked reconnecting (the indicator keeps a
//!   recording session's entry when the session ends): a recording is never
//!   unseen;
//! - the SAME controller (user id, not session id) on a new session holding
//!   RECORD picks it up when its `record` channel asks for the status, and
//!   the new session's banner takes over;
//! - nobody else can: another controller is told nothing is recording;
//! - after [`RecordingManager::reattach_grace`] with nobody back, it stops
//!   `session_ended`. Meanwhile the owner's OFF still stops it
//!   (`gate_revoked`), and an unattended one still stops `session_changed`
//!   the moment someone signs in.
//!
//! ⚠️ "Goes" is the signalling loop's word first ([`session_ended`]): it
//! knows every end, including a peer whose close overran its budget and
//! whose channel therefore stays open. The channel's STATE is watched as
//! well, not only its `on_close`: a channel closed from this side often
//! never fires it, and that is every network drop (the device's own session
//! watchdog closes the peer). See [`channel_gone`].
//!
//! ⚠️ **The host's Disconnect is not a drop** ([`host_ended`]): the
//! recording stops then and there, `host_stopped`, and waits for nobody.
//!
//! Exactly one party speaks for a recording's ending, and every hand-off
//! names the recording (its file): the follower that last claimed it
//! ([`Speakers`]), or the grace while it waits ([`Slot`]). The grace acts on
//! its own recording only, and claims it before stopping it. A detached
//! recording is the grace's to report only once its follower has handed it
//! on (#3447): a session's end can detach it while the follower still
//! follows it, and the follower then reports it.

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex as StdMutex, OnceLock};
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::{RecordCap, RecordingActivityKind};
use roomler_ai_remote_control::signaling::ClientMsg;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};
use tracing::{info, warn};
use webrtc::data_channel::RTCDataChannel;
use webrtc::data_channel::data_channel_state::RTCDataChannelState;

use super::launch::{Identity, Refusal};
use super::manager::{RecordingManager, RemoteInitiator, StartError};

/// After a host says no, the same session may not ask again for this long:
/// a controller must not be able to wear the person down with prompts.
pub const DENY_COOLDOWN: Duration = Duration::from_secs(60);

/// How often a recording in progress reports its size and length.
const PROGRESS_EVERY: Duration = Duration::from_secs(1);

/// How often a session's `record` channel is looked at for its end (see
/// [`channel_gone`]).
const WATCH_EVERY: Duration = Duration::from_millis(500);

/// Is this session's channel over, whichever end closed it?
///
/// ⚠️ Not `== Closed`, and not `on_close` alone. A close from the FAR end
/// always reaches `Closed` and fires `on_close`. A channel closed from THIS
/// side (the peer's own `close()`: the session watchdog after a network drop,
/// a terminate) is set `Closing` and its read loop told to stop, and whether
/// it then reaches `Closed` and fires `on_close` depends on which branch that
/// loop's `select!` takes: in the tests, most drops (8 of 13) stayed
/// `Closing` for good. A dropped network never hears from the far end, and
/// it is the case the re-attach grace exists for: a recording that waited
/// for `Closed` ran on, never detached.
///
/// Not `!= Open` either: webrtc-rs hands a channel the far end opened to
/// `on_data_channel` before it is open.
fn channel_gone(dc: &RTCDataChannel) -> bool {
    matches!(
        dc.ready_state(),
        RTCDataChannelState::Closing | RTCDataChannelState::Closed
    )
}

// ── P3b-3: a recording whose session dropped ───────────────────────────────

/// A remote recording whose session is gone, waiting for its controller to
/// come back on a new one. One at a time, like recordings.
struct Detached {
    /// The session it belonged to (its banner entry, its reports).
    session_id: ObjectId,
    /// Who may pick it up: the USER, since every reconnect is a new session.
    controller_user_id: ObjectId,
    /// The controller's handle for it: every state it is sent carries it.
    id: String,
    unattended: bool,
    /// WHICH recording (its file name). ⚠️ The grace acts on this recording
    /// only: by the time it looks again, this one may have ended by itself
    /// and another begun, and "whatever is recording" would be that other one.
    file: Option<String>,
    /// The grace is stopping it. From here nobody picks it up or detaches it
    /// again, or its ending would be reported twice.
    stopping: bool,
    /// #3447 — the session's follower has handed it on and stopped following
    /// it. Until then that follower still speaks for its ending: the session
    /// may have asked it to end as it ended, or it may end before the
    /// follower looks again, and the follower reports it either way. Whoever
    /// takes it out of the slot meanwhile says nothing ([`finish_detached`]).
    handed_on: bool,
    /// The dropped session's surfaces: its banner comes down, and the ending
    /// is reported on its queue, if nobody picks it up.
    indicator: crate::indicator::ViewerIndicator,
    outbound: mpsc::Sender<ClientMsg>,
}

/// What [`Slot::detach`] did.
enum Detach {
    /// The recording is in the grace now.
    Done,
    /// It is, and ANOTHER session's recording was still there: that one is
    /// over (recordings are one at a time, and the running one is the new
    /// one), and the caller finishes it, or its banner would never come down.
    Evicted(Detached),
    /// That session's recording was already there.
    Already,
    /// #3451 — that session's recorder is still launching: nothing is
    /// detached, and the start decides once the recorder runs.
    Launching,
}

/// The one detached recording, and every way it changes hands. Each change
/// is one call under one lock, so two parties can never both win it.
#[derive(Default)]
struct Slot {
    held: Option<Detached>,
    /// #3451 — the sessions whose recorder is launching, one entry per start
    /// (a second start that finds the recorder busy adds and takes back its
    /// own). A recording of theirs is not detached meanwhile: once the
    /// recorder runs, the start looks at its session and either stops the
    /// recording or leaves its follower to hand it on, as for any drop.
    /// Detached during the launch, it could be picked up before the start had
    /// looked, and the start's own decision then came too late.
    launching: Vec<ObjectId>,
}

impl Slot {
    /// Put `d` into the grace. A follower's hand-on of a recording already
    /// there marks that entry (#3447), and nothing unmarks it.
    fn detach(&mut self, d: Detached) -> Detach {
        if self.launching.contains(&d.session_id) {
            return Detach::Launching;
        }
        if let Some(cur) = self
            .held
            .as_mut()
            .filter(|cur| cur.session_id == d.session_id)
        {
            cur.handed_on |= d.handed_on;
            return Detach::Already;
        }
        match self.held.replace(d) {
            Some(old) => Detach::Evicted(old),
            None => Detach::Done,
        }
    }

    /// #3451 — `session`'s recorder is launching.
    fn launching(&mut self, session: ObjectId) {
        self.launching.push(session);
    }

    /// #3451 — that launch is over: one entry comes off.
    fn launched(&mut self, session: ObjectId) {
        if let Some(i) = self.launching.iter().position(|s| *s == session) {
            self.launching.swap_remove(i);
        }
    }

    /// The controller's next session picks it up: the same USER, and never a
    /// recording the grace is already stopping.
    fn pick_up(&mut self, user: ObjectId) -> Option<Detached> {
        if self
            .held
            .as_ref()
            .is_some_and(|d| d.controller_user_id == user && !d.stopping)
        {
            self.held.take()
        } else {
            None
        }
    }

    /// The grace claims `session`'s recording for a stop. `false` = it is not
    /// there to claim (picked up, or claimed already).
    fn claim_stop(&mut self, session: ObjectId) -> bool {
        match self.held.as_mut() {
            Some(d) if d.session_id == session && !d.stopping => {
                d.stopping = true;
                true
            }
            _ => false,
        }
    }

    /// Take `session`'s recording out: the grace is done with it.
    fn take(&mut self, session: ObjectId) -> Option<Detached> {
        if self.holds(session) {
            self.held.take()
        } else {
            None
        }
    }

    /// `session`'s recording, while it waits (not being stopped): whether it
    /// runs unattended.
    fn waiting(&self, session: ObjectId) -> Option<bool> {
        self.held
            .as_ref()
            .filter(|d| d.session_id == session && !d.stopping)
            .map(|d| d.unattended)
    }

    fn holds(&self, session: ObjectId) -> bool {
        self.held.as_ref().is_some_and(|d| d.session_id == session)
    }
}

static DETACHED: StdMutex<Slot> = StdMutex::new(Slot {
    held: None,
    launching: Vec::new(),
});

/// Run `f` on the slot, under its lock.
fn slot<T>(f: impl FnOnce(&mut Slot) -> T) -> Option<T> {
    DETACHED.lock().ok().map(|mut s| f(&mut s))
}

/// #3451 — a start's mark in the slot while its recorder launches
/// ([`Slot::launching`]). It comes off when the start has looked at its
/// session, when the launch failed, or when the start went away.
struct Launch(ObjectId);

impl Launch {
    fn begin(session: ObjectId) -> Self {
        slot(|s| s.launching(session));
        Self(session)
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        slot(|s| s.launched(self.0));
    }
}

/// P3b-3 — the handler whose session holds the remote recording in progress.
/// The controller's next session may ask for the status before that
/// session's end has been seen (its channel is looked at twice a second);
/// with this it can see the drop itself and detach the recording first,
/// instead of answering "idle" to the one controller it belongs to.
static HOLDER: StdMutex<Option<std::sync::Weak<Handler>>> = StdMutex::new(None);

fn hold(h: &Arc<Handler>) {
    if let Ok(mut slot) = HOLDER.lock() {
        *slot = Some(Arc::downgrade(h));
    }
}

/// Who speaks for a recording's ending: the follower that last claimed THAT
/// recording, by its file. ⚠️ Keyed by the recording, not one counter for
/// all of them: a counter let a NEW recording's follower silence the
/// follower of the one before, whose ending then went unreported, its
/// banner up and its session's Stop stuck. A pick-up's claim, for the same
/// recording, does silence the dropped session's follower, so an ending is
/// reported once, by the session that holds it last.
#[derive(Default)]
struct Speakers {
    current: Option<(String, u64)>,
    next: u64,
}

impl Speakers {
    /// `file`'s follower from now on: its number.
    fn claim(&mut self, file: &str) -> u64 {
        self.next += 1;
        self.current = Some((file.to_string(), self.next));
        self.next
    }

    /// Has another follower claimed `file` since follower `id` did?
    fn superseded(&self, file: &str, id: u64) -> bool {
        self.current
            .as_ref()
            .is_some_and(|(f, n)| f == file && *n != id)
    }
}

static SPEAKERS: StdMutex<Speakers> = StdMutex::new(Speakers {
    current: None,
    next: 0,
});

fn claim_speaker(file: &str) -> u64 {
    SPEAKERS.lock().map(|mut s| s.claim(file)).unwrap_or(0)
}

fn superseded(file: &str, id: u64) -> bool {
    SPEAKERS.lock().is_ok_and(|s| s.superseded(file, id))
}

/// Report how a detached recording ended, on its own session, and take its
/// banner down. `last` describes it only if it is its file.
///
/// #3447 — nothing, for one its follower never handed on: that follower
/// still follows it and reports the ending itself. Both speaking was two
/// `stopped` for one recording, and its banner taken down twice.
fn finish_detached(m: &RecordingManager, d: Detached) {
    if !d.handed_on {
        return;
    }
    let last = m.state().last.unwrap_or_default();
    let this = d.file.is_some() && file_name(last.path.as_deref()) == d.file;
    let msg = ClientMsg::RecordingActivity {
        session_id: d.session_id,
        kind: RecordingActivityKind::Stopped,
        name: d.file.clone(),
        bytes: this.then_some(last.bytes),
        duration_ms: this.then_some(last.duration_ms),
        reason: this.then(|| {
            if last.reason.is_empty() {
                "session_ended".into()
            } else {
                last.reason.clone()
            }
        }),
    };
    if d.outbound.try_send(msg).is_err() {
        tracing::debug!(session = %d.session_id, "recording activity dropped (queue full or closed)");
    }
    d.indicator.end_recording(d.session_id);
    info!(session = %d.session_id, reason = %last.reason, "detached remote recording ended");
}

/// P3b-3 — watch a detached recording until it is picked up or ends: every
/// look, the owner's OFF (`gate_revoked`), someone signing in at an
/// unattended one (`session_changed`), the recording ending on its own (the
/// host's Stop, a full disk), or the grace running out (`session_ended`).
/// Whichever wins the slot owns its ending: this task, or the controller's
/// next session.
async fn grace_watch(session_id: ObjectId) {
    let Some(m) = manager() else { return };
    let deadline = Instant::now() + m.reattach_grace();
    // The first look is immediate: with no grace at all, it stops at once.
    let mut tick = tokio::time::interval(m.grace_poll());
    loop {
        tick.tick().await;
        let Some(unattended) = slot(|s| s.waiting(session_id)).flatten() else {
            // Picked up by the controller's next session.
            return;
        };
        // ⚠️ ITS recording, by session: never "whatever is recording". It may
        // have ended by itself and another begun since the last look.
        let ours = m
            .active_remote()
            .is_some_and(|r| r.session_id == session_id);
        let reason = if !ours {
            // It ended by itself; its own reason stands.
            None
        } else if !gates().enabled {
            Some("gate_revoked")
        // P1f — only an unattended recording is asked, and an answer not had
        // in time stops it, as a sign-in does (#3830).
        } else if unattended && fresh_remote_identity(m).await != Ok(Identity::Unattended) {
            Some("session_changed")
        } else if Instant::now() >= deadline {
            Some("session_ended")
        } else {
            continue;
        };
        if let Some(r) = reason {
            // Claimed BEFORE the stop: while the file finalizes, the
            // controller's next session must neither pick it up nor detach
            // it again (both would report its ending a second time).
            if slot(|s| s.claim_stop(session_id)) != Some(true) {
                return;
            }
            info!(session = %session_id, reason = r, "stopping a detached remote recording");
            m.stop_with(Some(r)).await;
        }
        if let Some(d) = slot(|s| s.take(session_id)).flatten() {
            finish_detached(m, d);
        }
        return;
    }
}

/// Every live `record` channel's handler, by session, for the signalling
/// loop to tell. ⚠️ A session's end is not only its channel's: the loop
/// closes a peer within a budget, and a close that overruns it is dropped
/// before it ever reaches the channel, which then stays `Open` for good.
/// The loop knows every end (the server's terminate, the control connection
/// lost, the host's Disconnect) and says so here, and it says when a re-offer
/// replaces the session's peer (#3451).
///
/// ⚠️ An entry stays while its handler lives, after its channel's end too
/// (#3451). A start still launching there must hear its session's end, or its
/// peer's replacement, and its channel may have gone first.
static HANDLERS: StdMutex<Vec<(ObjectId, std::sync::Weak<Handler>)>> = StdMutex::new(Vec::new());

fn register(session_id: ObjectId, h: &Arc<Handler>) {
    if let Ok(mut all) = HANDLERS.lock() {
        all.retain(|(_, w)| w.strong_count() > 0);
        all.push((session_id, Arc::downgrade(h)));
    }
}

fn handlers_of(session_id: ObjectId) -> Vec<Arc<Handler>> {
    HANDLERS
        .lock()
        .map(|all| {
            all.iter()
                .filter(|(s, _)| *s == session_id)
                .filter_map(|(_, w)| w.upgrade())
                .collect()
        })
        .unwrap_or_default()
}

/// P3b-3 — the signalling loop ended `session_id` (the server's terminate,
/// or the control connection lost): a recording it holds waits for its
/// controller (the grace), a question standing for it comes down. Whether
/// or not its channel ever closes.
pub fn session_ended(session_id: ObjectId) {
    for h in handlers_of(session_id) {
        h.over.store(true, Ordering::Release);
        h.end_session();
    }
}

/// #3451 — the signalling loop is replacing `session_id`'s peer with one that
/// carries the recording (a re-offer whose grant holds RECORD and whose record
/// context is set). Said BEFORE the old peer closes: that peer's `record`
/// channel ending is then not the session's end. The session goes on under
/// the new peer, and a recorder launching for it carries on, for the new
/// peer's channel to pick up.
///
/// ⚠️ Never for a peer without the recording (#3468, from review): nothing on
/// such a peer picks the recording up, so the old channel's end IS the
/// recording's end, and said for it, a recording launching there waited in
/// the grace past the host's Disconnect. A re-offer is built from the
/// session's own setup (#4690), so the new peer carries the recording exactly
/// when the session's grant holds RECORD and its record context is set: the
/// loop's check, `signaling::reoffer_carries_record`. The hub forwards one
/// offer per session (`admit_offer`).
pub fn peer_replaced(session_id: ObjectId) {
    for h in handlers_of(session_id) {
        h.replaced.store(true, Ordering::Release);
    }
}

/// P3b-3 — the person AT the device ended `session_id` (the banner's or the
/// badge's Disconnect). ⚠️ A recording it holds STOPS now, `host_stopped`:
/// it does not wait for the controller to come back. Detaching it would
/// keep recording someone who just sent the controller away, and a
/// controller whose device auto-grants would reconnect straight into it.
///
/// ⚠️ That includes a recording the re-attach grace holds for the session
/// (#3474): `stop_held` stops it here, then and there, and reports it once.
/// Left to the grace, the controller's next session would pick it up. Another
/// session's recording is never stopped by it.
pub fn host_ended(session_id: ObjectId) {
    for h in handlers_of(session_id) {
        h.over.store(true, Ordering::Release);
        h.host_ended();
    }
    stop_held(session_id, "host_stopped");
}

/// Stop the recording the grace holds for `session_id`, `reason`, and report
/// how it ended. Claimed under the slot's lock BEFORE the stop, as the grace
/// does: while its file finalizes, the controller's next session can neither
/// pick it up nor detach it again. ⚠️ ITS recording only: one that ended by
/// itself (another may have begun since) is not stopped, only reported. Its
/// follower, if it has not handed it on yet, reports it instead (#3447).
fn stop_held(session_id: ObjectId, reason: &'static str) {
    let Some(m) = manager() else { return };
    if slot(|s| s.claim_stop(session_id)) != Some(true) {
        return;
    }
    info!(session = %session_id, reason, "stopping a detached remote recording");
    tokio::spawn(async move {
        if m.active_remote()
            .is_some_and(|r| r.session_id == session_id)
        {
            m.stop_with(Some(reason)).await;
        }
        if let Some(d) = slot(|s| s.take(session_id)).flatten() {
            finish_detached(m, d);
        }
    });
}

// ── The device owner's gates ────────────────────────────────────────────────

/// The owner's two remote-recording gates, as they are NOW.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Gates {
    /// `record_remote_enabled`.
    pub enabled: bool,
    /// `record_remote_audio`.
    pub audio: bool,
}

fn gates_tx() -> &'static watch::Sender<Gates> {
    static TX: OnceLock<watch::Sender<Gates>> = OnceLock::new();
    TX.get_or_init(|| watch::channel(Gates::default()).0)
}

/// Seed (at start-up) or re-seed (after a LOCAL `ConfigSet`) the live gates.
/// The server can never reach this: both keys are structurally absent from
/// `DesiredConfig`. A gate going OFF stops a remote recording in progress
/// (see [`Handler::follow`]).
pub fn adopt(cfg: &roomler_node_core::config::AgentConfig) {
    let next = Gates {
        enabled: cfg.record_remote_enabled,
        audio: cfg.record_remote_audio,
    };
    gates_tx().send_if_modified(|g| {
        let changed = *g != next;
        *g = next;
        changed
    });
}

/// The gates as they are now.
pub fn gates() -> Gates {
    *gates_tx().borrow()
}

/// FR-85 P1e-mac — be told when the gates change. A supervised Mac's GUI worker
/// re-sends its caps to the daemon on each change, because the DEVICE's row
/// advertises the worker's `record` caps and an OFF must reach the hub within
/// a heartbeat, not at the next attach.
pub fn subscribe_gates() -> watch::Receiver<Gates> {
    gates_tx().subscribe()
}

// ── The recorder this process runs ─────────────────────────────────────────

static MANAGER: OnceLock<Arc<RecordingManager>> = OnceLock::new();

/// Hand the daemon's recorder supervisor to the remote path — the SAME one
/// the LocalAPI verbs use, so a local and a remote recording can never run at
/// once. Called once, where the daemon builds it.
pub fn install(manager: Arc<RecordingManager>) {
    let _ = MANAGER.set(manager);
}

fn manager() -> Option<&'static Arc<RecordingManager>> {
    MANAGER.get()
}

/// P1f — [`RecordingManager::identity_remote_fresh`]: who is signed in,
/// asked afresh. #3830 — never on an async worker: on Linux, through the
/// console lookup's one lookup in flight, `launch::unix::CONSOLE_LOOKUP_WAIT`
/// at most (a blocking thread elsewhere). An answer that cannot be had in
/// time is NOT CONFIRMED ([`Refusal::NotKnownYet`]): a start refuses it, and
/// the watch over an unattended recording reads it as a possible sign-in and
/// stops the recording. Closed both ways, never "nobody".
async fn fresh_remote_identity(m: &'static Arc<RecordingManager>) -> Result<Identity, Refusal> {
    m.identity_remote_fresh().await
}

/// The wire code and words for a remote start the identity rule refuses. A
/// login screen has its own code (decision 6): the controller's fix is to
/// wait for someone to sign in, which "unavailable" would never say.
fn identity_refusal(r: Refusal) -> (&'static str, Option<String>) {
    let code = match r {
        Refusal::LoginScreen => "login_screen",
        Refusal::NoConsoleUser
        | Refusal::RootDaemon
        | Refusal::SwitchedOff
        | Refusal::NotKnownYet => "unavailable",
    };
    (code, Some(r.message().into()))
}

/// What this device advertises in `AgentCaps.record` right now.
pub fn advertised() -> Vec<String> {
    advertised_by(manager().map(Arc::as_ref))
}

/// [`advertised`], for `m` as the recorder that serves a remote session: the
/// daemon's own ([`install`]), or a test's.
pub(crate) fn advertised_by(m: Option<&RecordingManager>) -> Vec<String> {
    advertise(
        gates(),
        m.is_some_and(|m| m.available_remote()),
        super::system_audio_supported(),
    )
}

/// Pure half of [`advertised`]. Nothing at all unless a recorder can serve a
/// remote session here: silence is how the hub learns "no recorder", and a
/// viewer then shows no Record control. Then `available` (P3c-2: the device
/// HAS the feature — capability, never permission); `remote` only while the
/// owner's gate is on; `remote-audio` only on top of that, where computer
/// audio can be recorded at all (`system_audio`, the caller's
/// [`super::system_audio_supported`]) AND the audio gate is on — the same
/// predicate as the start's ([`audio_unavailable`]).
pub fn advertise(g: Gates, can_record: bool, system_audio: bool) -> Vec<String> {
    let mut out = Vec::new();
    if !can_record {
        return out;
    }
    out.push(RecordCap::Available.wire().to_string());
    if g.enabled {
        out.push(RecordCap::Remote.wire().to_string());
        if audio_unavailable(g, system_audio).is_none() {
            out.push(RecordCap::RemoteAudio.wire().to_string());
        }
    }
    out
}

/// Why a remote recording here could not include what the computer plays,
/// or `None` where it could (#1760). `system_audio` is
/// [`super::system_audio_supported`], passed in so both answers are testable
/// on any OS. The platform comes first: a device that cannot record computer
/// audio is `audio_unsupported` whatever the owner set, because no setting
/// fixes it; only then is the owner's gate `audio_not_allowed`.
///
/// ONE predicate for three entry points — what is advertised
/// ([`advertise`]), what a start is refused ([`precheck`]) and what every
/// state tells the viewer ([`StateMsg::audio_unavailable`]) — so they cannot
/// drift apart again. Before it, a Mac advertised `remote-audio` and let an
/// audio start through to the recorder, which refused it as `start_failed`.
pub fn audio_unavailable(g: Gates, system_audio: bool) -> Option<&'static str> {
    if !system_audio {
        Some("audio_unsupported")
    } else if !g.audio {
        Some("audio_not_allowed")
    } else {
        None
    }
}

// ── The wire, on the `record` DataChannel ──────────────────────────────────

/// Controller → device.
#[derive(Debug, Deserialize, PartialEq, Eq)]
#[serde(tag = "t")]
pub enum Incoming {
    /// Start recording. `id` is the controller's handle for this attempt
    /// (echoed on every state); `audio` asks for what the computer plays.
    #[serde(rename = "rc:record.start")]
    Start {
        #[serde(default)]
        id: String,
        #[serde(default)]
        audio: bool,
    },
    /// Stop the recording this session started.
    #[serde(rename = "rc:record.stop")]
    Stop {
        #[serde(default)]
        id: String,
    },
    /// Say where things stand (a viewer that reconnected its channel).
    #[serde(rename = "rc:record.status")]
    Status,
    /// P3b-2 — this controller's finished recordings on this device.
    #[serde(rename = "rc:record.list")]
    List {
        #[serde(default)]
        id: String,
    },
    /// P3b-2 — send one of them from byte `offset` (a resumed transfer asks
    /// for where the last one broke off).
    #[serde(rename = "rc:record.get")]
    Get {
        #[serde(default)]
        id: String,
        name: String,
        #[serde(default)]
        offset: u64,
    },
    /// P3b-2 — abandon the transfer in progress.
    #[serde(rename = "rc:record.cancel")]
    Cancel {
        #[serde(default)]
        id: String,
    },
}

/// Device → controller: one `rc:record.state`.
#[derive(Debug, Serialize, Default, Clone, PartialEq, Eq)]
pub struct StateMsg {
    pub t: &'static str,
    pub id: String,
    /// `pending_consent` | `recording` | `stopped` | `refused` | `failed` | `idle`.
    pub state: &'static str,
    /// The refusal code or stop reason (closed sets, `docs/recording.md` §10).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    /// A sentence for a human, when there is more to say than the code.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// The recording's file name (never a path).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub bytes: u64,
    pub duration_ms: u64,
    pub audio: bool,
    /// FR-85 P1f — recording with nobody signed in at the device, so nothing
    /// on its screen says so. Absent (false) otherwise; a viewer that does
    /// not know the field reads nothing different.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub unattended: bool,
    /// #1760 — why a remote recording here could not include what the
    /// computer plays: `audio_unsupported` (this device cannot record it at
    /// all) or `audio_not_allowed` (the owner has not allowed it). Absent
    /// where it could. Stamped on EVERY state ([`send`]), so the answer to
    /// `rc:record.status` reaches the viewer before it offers the box, and
    /// it greys the box out with the reason instead of offering a start
    /// that can only fail. A device older than this sends no field, and a
    /// viewer reads that as today's behaviour: the box offered, the device
    /// refusing by name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_unavailable: Option<&'static str>,
}

impl StateMsg {
    fn new(id: &str, state: &'static str) -> Self {
        Self {
            t: "rc:record.state",
            id: id.to_string(),
            state,
            ..Default::default()
        }
    }
}

/// The refusals decided before anything is asked or launched, in order
/// (the module's gate table). `system_audio` is the caller's
/// [`super::system_audio_supported`]; an audio start where it is false is
/// `audio_unsupported` ahead of the owner's gate ([`audio_unavailable`]).
pub fn precheck(
    g: Gates,
    can_record: bool,
    audio: bool,
    system_audio: bool,
    busy: bool,
) -> Result<(), &'static str> {
    if !g.enabled {
        return Err("disabled_on_device");
    }
    if !can_record {
        return Err("unavailable");
    }
    if audio && let Some(code) = audio_unavailable(g, system_audio) {
        return Err(code);
    }
    if busy {
        return Err("busy");
    }
    Ok(())
}

/// A file name for the controller: never the path it lives at.
fn file_name(path: Option<&str>) -> Option<String> {
    path.and_then(|p| {
        std::path::Path::new(p)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    })
}

// ── One session's handler ──────────────────────────────────────────────────

/// FR-85 P3d — one turn of the banner's slowest poll, and a margin. The
/// banner's text is polled once a second (`panel-viewing.js`) and the window
/// behind it every 750 ms, so this long after a first read both have had theirs.
const BANNER_POLL: Duration = Duration::from_millis(1100);

/// FR-85 P3d — how long a companion that is up gets to read the flag at all.
/// Generous on purpose: a slow companion on a busy desktop still records, and
/// only one that reads nothing is refused. With [`BANNER_POLL`] and the start
/// budget, a remote start waits 9.1 s at the very most, and about 1.5 s when
/// the companion is already running.
const BANNER_READ_CEILING: Duration = Duration::from_secs(5);

// Whether the desktop companion can show this session's prompt and banner. The
// type lives with the companion (#3442): an SSH question asks through it too.
pub use crate::companion::Companion;

impl Companion {
    /// The wait before a recorder may start, if this one has any.
    fn banner_wait(self) -> Option<(Duration, Duration)> {
        match self {
            // `ROOMLERD_RECORD_WAITS_FOR_BANNER=0` — start at once, as before P3d.
            Self::System => tunnel_core::env::flag("RECORD_WAITS_FOR_BANNER", true)
                .then_some((BANNER_POLL, BANNER_READ_CEILING)),
            Self::Fixed(_) | Self::Starting(_) => None,
            Self::Timed { poll, ceiling } => Some((poll, ceiling)),
        }
    }
}

/// FR-85 P3d — has the banner had its turn? A flag on the registry is not yet
/// on the screen: the companion finds out on its next poll. So wait for the
/// first read, then for one more turn of the slowest poll. `false` = nothing
/// read it within `ceiling`.
///
/// ⚠️ A read proves the companion is alive and was told, not that the banner
/// painted: the daemon has no word back from the window.
async fn banner_had_its_turn(
    indicator: &crate::indicator::ViewerIndicator,
    session: &ObjectId,
    poll: Duration,
    ceiling: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + ceiling;
    loop {
        if let Some(read) = indicator.recording_read_at(session) {
            tokio::time::sleep_until(tokio::time::Instant::from_std(read + poll)).await;
            return true;
        }
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// What a session's `record` channel needs from the signalling loop that
/// built the peer. Set once per session, before the offer is answered.
#[derive(Clone)]
pub struct SessionCtx {
    pub session_id: ObjectId,
    pub controller_user_id: ObjectId,
    pub controller_name: String,
    /// The asking organisation on a multi-org device; empty otherwise.
    pub org: String,
    /// `Some(window)` when this session was consented ON THE HOST, so a
    /// recording asks the host again with the same window; `None` when it
    /// was auto-granted (the owner opted into remote recording at gate 1).
    pub prompt_window: Option<Duration>,
    pub consent: crate::consent::ConsentBroker,
    pub indicator: crate::indicator::ViewerIndicator,
    /// This session's outbound queue — where activity reports go.
    pub outbound: mpsc::Sender<ClientMsg>,
    /// [`Companion::System`] in production.
    pub companion: Companion,
}

struct Handler {
    ctx: SessionCtx,
    dc: Arc<RTCDataChannel>,
    /// A start is between its first check and its answer.
    starting: AtomicBool,
    /// When the host last said no (for [`DENY_COOLDOWN`]).
    last_deny: StdMutex<Option<Instant>>,
    /// The prompt standing on the host's screen for this session, if any.
    prompt: StdMutex<Option<String>>,
    /// The controller's id for the recording in progress.
    current: StdMutex<Option<String>>,
    /// P1f — the recording in progress runs unattended (a service with
    /// nobody signed in), for the re-attach grace to keep watching for a
    /// sign-in once this session is gone.
    unattended: AtomicBool,
    /// P3b-3 — THIS session asked the recording to end (the controller's
    /// Stop, or the follower's own gate / sign-in stop). A drop while it
    /// finalizes then neither detaches it nor silences its report: this
    /// session's follower still reports the ending, once. So does a drop
    /// that detached it a moment before (#3447): the follower never hands it
    /// on, and the grace says nothing.
    ending: AtomicBool,
    /// The session's end has been handled ([`Handler::end_session`] runs
    /// once: from the signalling loop, `on_close`, or the channel watch that
    /// sees an end `on_close` never reports).
    gone: AtomicBool,
    /// #3451 — the signalling loop ended this session ([`session_ended`],
    /// [`host_ended`]), whichever end of it this handler saw first.
    over: AtomicBool,
    /// #3451 — the signalling loop replaced this session's peer
    /// ([`peer_replaced`]): this channel's end is not the session's.
    replaced: AtomicBool,
    /// P3b-2 — the transfer in progress (`id`, its cancel flag): one at a
    /// time per session.
    transfer: StdMutex<Option<(String, Arc<AtomicBool>)>>,
}

/// Serve `rc:record.*` on `dc` for the session in `ctx`. Installed only when
/// the session's grant holds `Permissions::RECORD`.
pub fn attach(dc: Arc<RTCDataChannel>, ctx: SessionCtx) {
    info!(session = %ctx.session_id, "record DC attached");
    let h = Arc::new(Handler {
        ctx,
        dc: dc.clone(),
        starting: AtomicBool::new(false),
        last_deny: StdMutex::new(None),
        prompt: StdMutex::new(None),
        current: StdMutex::new(None),
        unattended: AtomicBool::new(false),
        ending: AtomicBool::new(false),
        gone: AtomicBool::new(false),
        over: AtomicBool::new(false),
        replaced: AtomicBool::new(false),
        transfer: StdMutex::new(None),
    });
    // The session's end, three ways: the signalling loop says so
    // (`session_ended`, `host_ended`); `on_close` when the far end closed the
    // channel; and a look at the channel's state for when this side did,
    // which `on_close` often never reports (see `channel_gone`).
    register(h.ctx.session_id, &h);
    let on_close = h.clone();
    dc.on_close(Box::new(move || {
        let h = on_close.clone();
        Box::pin(async move {
            h.end_session();
        })
    }));
    let watched = Arc::downgrade(&h);
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(WATCH_EVERY).await;
            let Some(h) = watched.upgrade() else { return };
            if h.gone.load(Ordering::Acquire) {
                return;
            }
            if channel_gone(&h.dc) {
                h.end_session();
                return;
            }
        }
    });
    dc.on_message(Box::new(move |msg| {
        let h = h.clone();
        Box::pin(async move {
            if !msg.is_string {
                return;
            }
            let Ok(text) = std::str::from_utf8(&msg.data) else {
                return;
            };
            match serde_json::from_str::<Incoming>(text) {
                // A prompt can stand for minutes: never hold the channel's
                // message loop for it, or a Stop could not get through.
                Ok(Incoming::Start { id, audio }) => {
                    tokio::spawn(h.start(id, audio));
                }
                Ok(Incoming::Stop { id }) => h.stop(id).await,
                Ok(Incoming::Status) => h.status().await,
                Ok(Incoming::List { id }) => h.list(id).await,
                // A transfer runs for as long as the file takes: off the
                // message loop, so a Cancel can get through.
                Ok(Incoming::Get { id, name, offset }) => {
                    tokio::spawn(h.get(id, name, offset));
                }
                Ok(Incoming::Cancel { id }) => h.cancel(&id),
                Err(e) => warn!(session = %h.ctx.session_id, e = ?e.to_string(), "record DC: unparseable message"),
            }
        })
    }));
}

/// A channel that answers every request with `reason` instead of silence, so
/// a viewer that opened it anyway is told why rather than left waiting:
/// `not_granted` on a session WITHOUT `Permissions::RECORD`, `unavailable`
/// where the session was not given a recording context.
pub fn attach_refusing(dc: Arc<RTCDataChannel>, session_id: ObjectId, reason: &'static str) {
    info!(session = %session_id, reason, "record DC attached in REFUSE mode");
    let dc_for_handler = dc.clone();
    dc.on_message(Box::new(move |msg| {
        let dc = dc_for_handler.clone();
        Box::pin(async move {
            if !msg.is_string {
                return;
            }
            let id = std::str::from_utf8(&msg.data)
                .ok()
                .and_then(|t| serde_json::from_str::<serde_json::Value>(t).ok())
                .and_then(|v| v.get("id").and_then(|i| i.as_str()).map(str::to_string))
                .unwrap_or_default();
            let mut s = StateMsg::new(&id, "refused");
            s.reason = Some(reason.into());
            send(&dc, &s).await;
        })
    }));
}

/// Send a state, stamped with whether a remote recording here could include
/// what the computer plays (#1760, [`StateMsg::audio_unavailable`]). On
/// every state, from the one place every state goes through: a viewer that
/// asks for the status learns it before it offers the box, and one that
/// reads it off a refusal, a `recording` or a `stopped` is told the same.
async fn send(dc: &RTCDataChannel, s: &StateMsg) {
    let mut s = s.clone();
    s.audio_unavailable = audio_unavailable(gates(), super::system_audio_supported());
    send_json(dc, &s).await
}

async fn send_json<T: Serialize>(dc: &RTCDataChannel, v: &T) {
    if let Ok(text) = serde_json::to_string(v)
        && let Err(e) = dc.send_text(text).await
    {
        tracing::debug!(%e, "record DC: send failed (channel closing)");
    }
}

// ── P3b-2: downloading a remote recording ──────────────────────────────────

/// A transfer's chunk: the files channel's size, so the two pumps behave
/// alike under the same SCTP limits.
const CHUNK: usize = 64 * 1024;
/// Stop queuing chunks past this much buffered on the channel (the files
/// channel's number): a multi-GB file must not become a multi-GB queue.
const BACKPRESSURE_HIGH: usize = 4 * 1024 * 1024;

/// One of this controller's recordings, as the list says it.
#[derive(Debug, Serialize, Clone, PartialEq, Eq)]
pub struct ListedRecording {
    pub name: String,
    pub bytes: u64,
    pub duration_ms: u64,
    /// RFC 3339.
    pub started_at: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_reason: Option<String>,
    pub width: u32,
    pub height: u32,
}

/// Does `name`'s sidecar say `controller` started it remotely? The only
/// thing that makes a recording theirs to list or fetch — a recording the
/// person at the device made, or another controller's, is not.
///
/// ⚠️ By USER, never by session: the reconnect ladder mints new session ids,
/// and a controller whose connection flapped must still reach their file.
pub fn owned_by(dir: &Path, name: &str, controller: &ObjectId) -> bool {
    let path = dir.join(name);
    let Ok(json) = std::fs::read_to_string(super::sidecar::Sidecar::path_for(&path)) else {
        return false;
    };
    let Ok(sc) = serde_json::from_str::<super::sidecar::Sidecar>(&json) else {
        return false;
    };
    matches!(
        sc.initiator,
        super::sidecar::Initiator::Remote { ref controller_user_id, .. }
            if *controller_user_id == controller.to_hex()
    )
}

/// `controller`'s finished recordings in `dir`, newest first.
pub fn owned_recordings(dir: &Path, controller: &ObjectId) -> Vec<ListedRecording> {
    super::manager::list_recordings(dir)
        .into_iter()
        .filter(|it| owned_by(dir, &it.name, controller))
        .map(|it| ListedRecording {
            name: it.name,
            bytes: it.bytes,
            duration_ms: it.duration_ms,
            started_at: it.started_at,
            stop_reason: it.stop_reason,
            width: it.width,
            height: it.height,
        })
        .collect()
}

/// Open a recording to send it: never through a link. The name has already
/// passed `check_recording_name` (a bare `*.mp4`, no separator, no `..`);
/// this refuses a symlink or junction at that name, and anything that is not
/// a regular file once open.
///
/// ⚠️ Two layers, and each refuses a link on its own, so the unit test stays
/// green with either one deleted. Keep both: the pre-check also keeps a FIFO
/// from blocking `open`, and the no-follow open closes the swap between the
/// check and the open.
pub fn open_no_follow(path: &Path) -> std::io::Result<std::fs::File> {
    let meta = std::fs::symlink_metadata(path)?;
    if !meta.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        // FILE_FLAG_OPEN_REPARSE_POINT: open the link itself, never its target.
        opts.custom_flags(0x0020_0000);
    }
    let file = opts.open(path)?;
    // Swapped between the check and the open? The handle says what was opened.
    if !file.metadata()?.file_type().is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "not a regular file",
        ));
    }
    Ok(file)
}

impl Handler {
    fn report(
        &self,
        kind: RecordingActivityKind,
        name: Option<String>,
        bytes: Option<u64>,
        duration_ms: Option<u64>,
        reason: Option<String>,
    ) {
        let msg = ClientMsg::RecordingActivity {
            session_id: self.ctx.session_id,
            kind,
            name,
            bytes,
            duration_ms,
            reason,
        };
        // Never blocks a session: a full queue means the connection is
        // already struggling, and losing a log line beats stalling.
        if self.ctx.outbound.try_send(msg).is_err() {
            tracing::debug!(session = %self.ctx.session_id, "recording activity dropped (queue full or closed)");
        }
    }

    async fn refuse(&self, id: &str, reason: &str, detail: Option<String>) {
        info!(session = %self.ctx.session_id, %reason, ?detail, "remote recording refused");
        let mut s = StateMsg::new(id, "refused");
        s.reason = Some(reason.to_string());
        s.detail = detail;
        send(&self.dc, &s).await;
        self.report(
            RecordingActivityKind::Refused,
            None,
            None,
            None,
            Some(reason.to_string()),
        );
    }

    /// Is the recording in progress this session's?
    fn owns_active(&self) -> bool {
        manager()
            .and_then(|m| m.active_remote())
            .is_some_and(|r| r.session_id == self.ctx.session_id)
    }

    async fn start(self: Arc<Self>, id: String, audio: bool) {
        let Some(m) = manager() else {
            self.refuse(&id, "unavailable", None).await;
            return;
        };
        if let Err(code) = precheck(
            gates(),
            m.available_remote(),
            audio,
            super::system_audio_supported(),
            m.state().active,
        ) {
            // The platform's refusal carries the words (a Mac, a build
            // without audio): the viewer shows them under the code's
            // sentence, where before it saw only `start_failed`.
            let detail = match code {
                "audio_unsupported" => super::system_audio_unsupported_reason().map(String::from),
                _ => None,
            };
            self.refuse(&id, code, detail).await;
            return;
        }
        if self.starting.swap(true, Ordering::AcqRel) {
            self.refuse(&id, "already_starting", None).await;
            return;
        }
        let outcome = self.clone().start_inner(&id, audio).await;
        self.starting.store(false, Ordering::Release);
        if let Some((code, detail)) = outcome {
            self.refuse(&id, code, detail).await;
        }
    }

    /// The prompt, the indicator and the launch. `Some((code, detail))` is a
    /// refusal for the caller to send; `None` = recording (or the session
    /// went away mid-prompt, which owes nobody an answer).
    async fn start_inner(
        self: Arc<Self>,
        id: &str,
        audio: bool,
    ) -> Option<(&'static str, Option<String>)> {
        let m = manager()?;
        let sid = self.ctx.session_id;

        // FR-85 decision 6 — a device at its login screen is refused before
        // anyone is asked: whoever stands at a sign-in screen must not be
        // asked to approve what could never run there. #3830 — nor is anyone
        // asked while who is at the screen cannot be told: that start could
        // only be refused after the question. The answer after the question
        // is decided afresh below, whatever this one said.
        if self.ctx.prompt_window.is_some()
            && let Err(r @ (Refusal::LoginScreen | Refusal::NotKnownYet)) =
                fresh_remote_identity(m).await
        {
            return Some(identity_refusal(r));
        }

        if let Some(window) = self.ctx.prompt_window {
            if self
                .last_deny
                .lock()
                .ok()
                .and_then(|d| *d)
                .is_some_and(|at| at.elapsed() < DENY_COOLDOWN)
            {
                return Some(("rate_limited", None));
            }
            send(&self.dc, &StateMsg::new(id, "pending_consent")).await;
            let (decision, have_surface) = self.ask_host(window, audio).await;
            use crate::consent::Decision;
            match decision {
                // ⚠️ An Allow taken after the session ended is not one
                // (#3433): `end_session` marks the session over before it
                // withdraws the question, and an Allow can land in between.
                // Nothing is owed to a session that is over, as for a
                // withdrawn question.
                Decision::Granted if self.gone.load(Ordering::Acquire) => return None,
                Decision::Granted => {
                    self.report(RecordingActivityKind::PromptGranted, None, None, None, None);
                }
                Decision::Denied => {
                    if let Ok(mut d) = self.last_deny.lock() {
                        *d = Some(Instant::now());
                    }
                    self.report(RecordingActivityKind::PromptDenied, None, None, None, None);
                    return Some(("consent_denied", None));
                }
                Decision::Timeout => {
                    self.report(
                        RecordingActivityKind::PromptTimedOut,
                        None,
                        None,
                        None,
                        Some(
                            if have_surface {
                                "consent_timeout"
                            } else {
                                "no_prompt_surface"
                            }
                            .into(),
                        ),
                    );
                    return Some(if have_surface {
                        ("consent_timeout", None)
                    } else {
                        ("no_prompt_surface", None)
                    });
                }
                // The session ended while the host was being asked.
                Decision::Cancelled => return None,
            }
            // The owner may have switched it off while the prompt stood.
            if !gates().enabled {
                return Some(("disabled_on_device", None));
            }
        }

        // P1f — decided ONCE, here, and asked FRESH (never a cached "nobody"):
        // the manager re-checks it, fresh again, before the recorder launches,
        // and `follow` stops an unattended recording the moment someone signs
        // in.
        let identity = match fresh_remote_identity(m).await {
            Ok(i) => i,
            Err(r) => return Some(identity_refusal(r)),
        };
        let unattended = identity == Identity::Unattended;

        // ⚠️ Something on screen says "recording" BEFORE the first frame —
        // wherever there is someone to see it. An unattended host (a service
        // with nobody signed in) has no one: the owner's gate is what allowed
        // it, and the controller is told it records unattended.
        if !unattended {
            let shown = self.ctx.indicator.set_recording(sid, true);
            let companion = shown.listed && self.ctx.companion.up().await;
            if !(shown.native || companion) {
                self.ctx.indicator.end_recording(sid);
                return Some((
                    "no_indicator_surface",
                    Some(
                        "nothing on this device can show that it is being recorded (no banner, \
                         and the Roomler desktop app is not running)"
                            .into(),
                    ),
                ));
            }
            // FR-85 P3d — a native badge has painted by now. A companion holds
            // a flag it has not read, and a recorder started here would write
            // its first frames under "Being viewed", with no Stop on screen.
            if !shown.native
                && let Some((poll, ceiling)) = self.ctx.companion.banner_wait()
            {
                send(&self.dc, &StateMsg::new(id, "announcing")).await;
                if !banner_had_its_turn(&self.ctx.indicator, &sid, poll, ceiling).await {
                    self.ctx.indicator.end_recording(sid);
                    return Some((
                        "no_indicator_surface",
                        Some(
                            "nothing on this device can show that it is being recorded (the \
                             Roomler desktop app is running but did not answer)"
                                .into(),
                        ),
                    ));
                }
            }
        }

        // The session may have gone while the host was asked, or the banner
        // raised: nobody is left to record for, or to answer. ⚠️ Its end, not
        // only its channel (#3433): the signalling loop can end a session
        // whose channel stays open (a peer whose close overran its budget),
        // and an Allow given just before was then recorded for a session that
        // was over.
        if self.gone.load(Ordering::Acquire) || channel_gone(&self.dc) {
            if !unattended {
                self.ctx.indicator.end_recording(sid);
            }
            return None;
        }

        let initiator = RemoteInitiator {
            session_id: sid,
            controller_user_id: self.ctx.controller_user_id,
            controller_name: self.ctx.controller_name.clone(),
        };
        // #3451 — from here until the look below, nothing detaches this
        // session's recording.
        let launch = Launch::begin(sid);
        match m.start_remote(initiator, audio, identity).await {
            Ok(state) => {
                let name = file_name(state.path.as_deref());
                // This session speaks for this recording's ending, claimed
                // before anything awaits.
                let speaker = claim_speaker(name.as_deref().unwrap_or_default());
                info!(session = %sid, ?name, audio, "remote recording started");
                // ⚠️ The session may have ended while the recorder launched
                // (#3433). Detached then, the recording waited in the grace,
                // and the controller's next session picked up a recording made
                // for a session that was over. Nothing detached it meanwhile
                // (the launch's mark, #3451), so it is this start's to decide:
                // on the session's end it stops now, `session_ended`, and this
                // session's follower reports it like any stop it asked for.
                //
                // ⚠️ The SESSION's end, not its channel's (#3451): the loop's
                // word, or the channel gone with no replacement behind it. Only
                // a re-offer whose new peer carries the recording replaces the
                // channel (`peer_replaced`): the recording then carries on under
                // the new one, its follower handing it on as for any drop. The
                // hub forwards one offer per session (`admit_offer`), so a
                // channel end here is the session's end but for such a re-offer
                // (#3468, from review).
                //
                // `ending` is set before the mark comes off, and a detach reads
                // both under the slot's lock: it came before and was refused,
                // or it sees `ending` and leaves the recording to this stop.
                // An ending something else asked for first (the controller's
                // Stop, the host's Disconnect) stands.
                let over = self.over.load(Ordering::Acquire)
                    || (channel_gone(&self.dc) && !self.replaced.load(Ordering::Acquire));
                let stop = over && !self.ending.swap(true, Ordering::AcqRel);
                // Also before the mark comes off (#3468, from review): what a
                // detach builds the grace's record from, and the start's report.
                // A detach right after the mark read an empty id and a stale
                // `unattended: false`, and the grace then never stopped an
                // unattended recording when someone signed in.
                if let Ok(mut c) = self.current.lock() {
                    *c = Some(id.to_string());
                }
                self.unattended.store(unattended, Ordering::Release);
                self.report(
                    RecordingActivityKind::Started,
                    name.clone(),
                    None,
                    None,
                    None,
                );
                hold(&self);
                drop(launch);
                if stop {
                    info!(session = %sid, "the session ended while its recorder launched — stopping it");
                    tokio::spawn(async move {
                        if let Some(m) = manager() {
                            m.stop_with(Some("session_ended")).await;
                        }
                    });
                }
                let mut s = StateMsg::new(id, "recording");
                s.name = name.clone();
                s.audio = state.system_audio;
                s.unattended = unattended;
                send(&self.dc, &s).await;
                tokio::spawn(
                    self.clone()
                        .follow(id.to_string(), unattended, name, speaker),
                );
                None
            }
            Err(e) => {
                drop(launch);
                self.ctx.indicator.end_recording(sid);
                Some(match e {
                    StartError::Busy => ("busy", None),
                    // The launch re-check found a refusal (a login screen
                    // that came up since the decision): its own name.
                    StartError::Unavailable(r) => identity_refusal(r),
                    StartError::Failed(d) => ("start_failed", Some(d)),
                })
            }
        }
    }

    /// The just-in-time question, through the same surfaces as every other
    /// prompt: the daemon's own panel first, the companion second, the CLI
    /// always. Returns the decision and whether anyone could have been asked.
    async fn ask_host(&self, window: Duration, audio: bool) -> (crate::consent::Decision, bool) {
        // ⚠️ A FRESH id, never the session's, nor derived from it: the session
        // already has an answered prompt, and a decision recorded against its
        // id must not be able to answer this one (the ssh / ssh-consent lesson).
        let prompt_id = ObjectId::new().to_hex();
        // ⚠️ Armed, and registered with this session, BEFORE anything shows
        // it: registered under the lock `end_session` reads, and only while
        // the session is still on (#3433). Shown first, as it was, the
        // question could not be answered yet: the device may still be
        // starting a companion (up to its 3 s budget) or posting a
        // notification, and a click then was refused. Nor could it be
        // withdrawn: a session that ended in that time found no question to
        // cancel, and a session ends once, so the question stood for its whole
        // window and an Allow in it was taken.
        //
        // The window still runs from the show: the prompt starts its clock at
        // its first poll, below, once every surface is up, and each surface
        // counts down from when it went up, so the host is never shown more
        // time than it has.
        //
        // Armed before that lock is taken, not under it: arming clears old
        // answers off the disk, and `end_session` waits on the lock from the
        // signalling loop. It holds as tight: `end_session` marks the session
        // over before it reads the lock, so either the question is registered
        // and that end withdraws it, or the end is seen here and the question
        // dropped. Nothing can answer a fresh id before it is shown.
        let asking = self
            .ctx
            .consent
            .request_with_mode(&prompt_id, crate::consent::Mode::Prompt { timeout: window });
        let registered = match self.prompt.lock() {
            Ok(mut p) if !self.gone.load(Ordering::Acquire) => {
                *p = Some(prompt_id.clone());
                true
            }
            _ => false,
        };
        if !registered {
            // The session is over, so nobody is asked. A poisoned lock is
            // treated the same: what could not be withdrawn is not asked.
            // Dropped outside the lock: it takes the question off the books
            // and its files off the disk.
            drop(asking);
            return (crate::consent::Decision::Cancelled, false);
        }
        let what = if audio {
            "record this screen and what the computer plays"
        } else {
            "record this screen"
        };
        let name = &self.ctx.controller_name;
        let view = crate::indicator::PromptView {
            session_hex: prompt_id.clone(),
            title: "Screen recording request".into(),
            lead: format!("{name} wants to {what}."),
            detail: "The recording is saved on this device, and a banner shows while it runs."
                .into(),
            permissions: String::new(),
            org: self.ctx.org.clone(),
            expires_at: Instant::now() + window,
        };
        // FR-149 P1 — the screen worker's panel first on a one-row Mac's root
        // daemon, `PANEL_WITHIN` at most.
        let on_screen = self.ctx.indicator.show_prompt(view.clone()).await;
        let native = on_screen.native;
        let mut prompt = crate::consent::PendingPrompt {
            kind: crate::consent::PromptKind::Record,
            asked_by: name,
            permissions: "RECORD".into(),
            // The whole question, for a companion that predates `record`.
            detail: format!("Wants to {what}. The recording stays on this device."),
            org: self.ctx.org.clone(),
            timeout: window,
            surface: if native {
                crate::consent::PromptSurface::Native
            } else {
                crate::consent::PromptSurface::Companion
            },
        };
        // The marker is written either way (`roomlerd consent --list` shows a
        // natively-prompted question too); without it the companion has
        // nothing to render, so it is part of "could anyone be asked".
        // FR-149 P1 — and read on the session panel's books after it.
        let marker = match crate::indicator::session_panel::write_marker(
            &self.ctx.consent,
            &prompt_id,
            &prompt,
            &on_screen,
        ) {
            Ok(_) => true,
            Err(e) => {
                warn!(%e, native, "record: could not write the .pending consent marker");
                false
            }
        };
        let mut have_surface = native || (marker && self.ctx.companion.up().await);
        // FR-93 P6f — the last on-screen surface: a desktop notification where
        // neither the panel nor the companion can show the question.
        //
        // ⚠️ Not for a session that ended meanwhile (#3433): starting the
        // companion can take its whole budget, and its question is withdrawn
        // by then. Nothing more goes up for it, and its marker is not written
        // again: the wait below ends at once, and takes what is up down.
        let mut notified = false;
        if !have_surface && !self.gone.load(Ordering::Acquire) {
            notified = self.ctx.indicator.show_notification_prompt(view).await;
            have_surface = notified;
            if notified && marker && !self.gone.load(Ordering::Acquire) {
                prompt.surface = crate::consent::PromptSurface::Notification;
                if let Err(e) = self.ctx.consent.write_prompt(&prompt_id, &prompt) {
                    warn!(%e, "record: could not mark the consent prompt as shown by a notification");
                }
            }
        }
        info!(
            session = %self.ctx.session_id, native, panel = on_screen.panel(),
            session_panel = on_screen.session_panel(), why = on_screen.why(), notified,
            have_surface,
            "consent prompt surface (record)"
        );
        let decision = asking.await;
        self.ctx.indicator.hide_prompt(&prompt_id);
        if let Ok(mut p) = self.prompt.lock() {
            *p = None;
        }
        (decision, have_surface)
    }

    async fn stop(&self, id: String) {
        if !self.owns_active() {
            let mut s = StateMsg::new(&id, "idle");
            s.reason = Some("not_recording".into());
            send(&self.dc, &s).await;
            return;
        }
        // The follower reports the ending once the file is final — even if
        // the session drops meanwhile (P3b-3: an ending asked for is not
        // detached).
        self.ending.store(true, Ordering::Release);
        tokio::spawn(async move {
            if let Some(m) = manager() {
                m.stop_with(Some("requested")).await;
            }
        });
    }

    async fn status(self: Arc<Self>) {
        // P3b-3 — a recording this controller's previous session left
        // running (a relay flap, a reloaded viewer) continues on this one.
        // Only the same USER: the channel exists only on a session holding
        // RECORD, and a recording is its controller's alone.
        let me = self.ctx.controller_user_id;
        // The session holding it may already be gone without its channel
        // watch having looked yet: if it is this controller's and its channel
        // is over, detach it now rather than answer "idle".
        let holder = HOLDER
            .lock()
            .ok()
            .and_then(|h| h.as_ref().and_then(std::sync::Weak::upgrade));
        if let Some(h) = holder
            && h.ctx.controller_user_id == me
            && channel_gone(&h.dc)
        {
            h.detach_recording(false);
        }
        if let Some(d) = slot(|s| s.pick_up(me)).flatten()
            && self.clone().reattach(d).await
        {
            return;
        }
        let id = self
            .current
            .lock()
            .ok()
            .and_then(|c| c.clone())
            .unwrap_or_default();
        let s = match manager().map(|m| m.state()) {
            Some(st) if st.active && self.owns_active() => {
                let mut s = StateMsg::new(&id, "recording");
                s.name = file_name(st.path.as_deref());
                s.bytes = st.bytes;
                s.duration_ms = st.duration_ms;
                s.audio = st.system_audio;
                s
            }
            _ => StateMsg::new(&id, "idle"),
        };
        send(&self.dc, &s).await;
    }

    /// P3b-3 — pick up `d`, which this controller's previous session left
    /// running: the recording moves to this session, this session's banner
    /// says so and the old one comes down, and this session's follower speaks
    /// for it from now on. `false` = it ended before it could be picked up:
    /// its ending is reported on its own session, and the caller answers the
    /// plain status.
    async fn reattach(self: Arc<Self>, d: Detached) -> bool {
        let Some(m) = manager() else { return false };
        let sid = self.ctx.session_id;
        // A re-offer on the SAME session (the old peer replaced, the session
        // not ended): the recording is this session's already, and its
        // banner entry is this one. Moving it, or taking "the old banner"
        // down, would take THIS banner down while it records.
        let same = d.session_id == sid;
        let moved = if same {
            m.active_remote().is_some_and(|r| r.session_id == sid)
        } else {
            m.retarget_remote(d.session_id, sid)
        };
        if !moved {
            // It ended between the drop and now: reported here, or by its
            // follower if that never handed it on (#3447).
            finish_detached(m, d);
            return false;
        }
        // The speaker from here, claimed before anything awaits: the dropped
        // session's follower, if it still runs, falls silent.
        let speaker = claim_speaker(d.file.as_deref().unwrap_or_default());
        // The new banner first, then the old one down: never a moment with
        // neither (an unattended recording has neither, and needs none).
        if !d.unattended {
            self.ctx.indicator.set_recording(sid, true);
        }
        if !same {
            d.indicator.end_recording(d.session_id);
        }
        if let Ok(mut c) = self.current.lock() {
            *c = Some(d.id.clone());
        }
        self.unattended.store(d.unattended, Ordering::Release);
        let st = m.state();
        let name = file_name(st.path.as_deref());
        info!(
            session = %sid,
            from = %d.session_id,
            ?name,
            "remote recording picked up by its controller's new session"
        );
        let mut s = StateMsg::new(&d.id, "recording");
        s.name = name.clone();
        s.bytes = st.bytes;
        s.duration_ms = st.duration_ms;
        s.audio = st.system_audio;
        s.unattended = d.unattended;
        send(&self.dc, &s).await;
        self.report(RecordingActivityKind::Reattached, name, None, None, None);
        hold(&self);
        tokio::spawn(self.clone().follow(d.id, d.unattended, d.file, speaker));
        true
    }

    /// P3b-2 — this controller's finished recordings.
    async fn list(&self, id: String) {
        let mut items = Vec::new();
        if let Some(m) = manager() {
            // P1e — each place read as its own identity: the person's folder
            // as the person (so whatever it has been made to point at is read
            // with their rights), the unattended folder (P1f) as the daemon.
            // The first place wins a name, as `get` does.
            for (dir, identity) in m.remote_places().await {
                let who = self.ctx.controller_user_id;
                let found = m
                    .as_identity(identity, move || owned_recordings(&dir, &who))
                    .await
                    .unwrap_or_default();
                for item in found {
                    if !items.iter().any(|i: &ListedRecording| i.name == item.name) {
                        items.push(item);
                    }
                }
            }
        }
        send_json(
            &self.dc,
            &serde_json::json!({ "t": "rc:record.list", "id": id, "items": items }),
        )
        .await;
    }

    async fn transfer_error(&self, id: &str, reason: &str, detail: Option<String>) {
        info!(session = %self.ctx.session_id, %reason, ?detail, "record: transfer refused");
        send_json(
            &self.dc,
            &serde_json::json!({ "t": "rc:record.error", "id": id, "reason": reason, "detail": detail }),
        )
        .await;
    }

    /// P3b-2 — send one of this controller's recordings from `offset`.
    ///
    /// `rc:record.file {id, name, offset, size}`, then the bytes as binary
    /// messages, then `rc:record.done {id, name, bytes, sha256}`: `sha256`
    /// is of the WHOLE file, so a transfer resumed from an offset (the prefix
    /// read from disk, not sent) is checked end to end like any other.
    async fn get(self: Arc<Self>, id: String, name: String, offset: u64) {
        if let Err(detail) = super::manager::check_recording_name(&name) {
            self.transfer_error(&id, "bad_name", Some(detail)).await;
            return;
        }
        let Some(m) = manager() else {
            self.transfer_error(&id, "unavailable", None).await;
            return;
        };
        let places = m.remote_places().await;
        if places.is_empty() {
            self.transfer_error(&id, "unavailable", None).await;
            return;
        }
        let who = self.ctx.controller_user_id;
        // P1e — the ownership check and the open run as each place's
        // identity, so a link or a junction in the person's folder reaches
        // only what the person could read themselves. The first place that
        // holds this controller's recording by that name answers (P1f: the
        // person's folder, then the unattended one), as the list does.
        let mut opened = None;
        for (dir, identity) in places {
            let name_c = name.clone();
            opened = m
                .as_identity(identity, move || {
                    if !owned_by(&dir, &name_c, &who) {
                        return None;
                    }
                    Some(open_no_follow(&dir.join(&name_c)))
                })
                .await
                .flatten();
            if opened.is_some() {
                break;
            }
        }
        // ⚠️ Someone else's recording and no recording look alike: a
        // controller learns nothing about files that are not theirs.
        let file = match opened {
            Some(Ok(f)) => f,
            Some(Err(e)) => {
                self.transfer_error(&id, "not_found", Some(e.to_string()))
                    .await;
                return;
            }
            None => {
                self.transfer_error(&id, "not_found", None).await;
                return;
            }
        };
        let cancel = Arc::new(AtomicBool::new(false));
        // The slot is claimed in ONE expression, so the (non-`Send`) guard is
        // gone before anything awaits.
        let claimed = match self.transfer.lock() {
            Ok(mut t) if t.is_none() => {
                *t = Some((id.clone(), cancel.clone()));
                true
            }
            Ok(_) => false,
            Err(_) => return,
        };
        if !claimed {
            self.transfer_error(&id, "transfer_in_progress", None).await;
            return;
        }
        let outcome = self.pump(&id, file, &name, offset, &cancel).await;
        if let Ok(mut t) = self.transfer.lock() {
            *t = None;
        }
        match outcome {
            Ok(sent) => {
                info!(session = %self.ctx.session_id, ?name, offset, sent, "record: download sent");
                self.report(
                    RecordingActivityKind::Downloaded,
                    Some(name),
                    Some(sent),
                    None,
                    None,
                );
            }
            Err((reason, detail)) => self.transfer_error(&id, reason, detail).await,
        }
    }

    /// `std_file` was opened as the recorder's identity (P1e); reading an
    /// open handle needs no identity at all.
    async fn pump(
        &self,
        id: &str,
        std_file: std::fs::File,
        name: &str,
        offset: u64,
        cancel: &AtomicBool,
    ) -> Result<u64, (&'static str, Option<String>)> {
        use sha2::{Digest, Sha256};
        use tokio::io::{AsyncReadExt, AsyncSeekExt};

        let read_failed = |e: std::io::Error| ("read_failed", Some(e.to_string()));
        let size = std_file.metadata().map_err(read_failed)?.len();
        if offset > size {
            return Err((
                "bad_offset",
                Some(format!("{offset} is past the end ({size})")),
            ));
        }
        let mut file = tokio::fs::File::from_std(std_file);
        let mut hasher = Sha256::new();
        let mut buf = vec![0u8; CHUNK];
        // The part the controller already has: hashed, not sent.
        let mut left = offset;
        while left > 0 {
            let want = buf.len().min(left as usize);
            let n = file.read(&mut buf[..want]).await.map_err(read_failed)?;
            if n == 0 {
                return Err(("read_failed", Some("the file shrank".into())));
            }
            hasher.update(&buf[..n]);
            left -= n as u64;
        }
        file.seek(std::io::SeekFrom::Start(offset))
            .await
            .map_err(read_failed)?;
        send_json(
            &self.dc,
            &serde_json::json!({ "t": "rc:record.file", "id": id, "name": name, "offset": offset, "size": size }),
        )
        .await;
        let mut sent: u64 = 0;
        loop {
            if cancel.load(Ordering::Acquire) {
                return Err(("cancelled", None));
            }
            if channel_gone(&self.dc) {
                return Err(("session_ended", None));
            }
            // ⚠️ `channel_gone`, not `== Closed`: a channel this side closed
            // may never reach `Closed`, and that check could not end this wait.
            while self.dc.buffered_amount().await > BACKPRESSURE_HIGH {
                tokio::time::sleep(Duration::from_millis(20)).await;
                if cancel.load(Ordering::Acquire) {
                    return Err(("cancelled", None));
                }
                if channel_gone(&self.dc) {
                    return Err(("session_ended", None));
                }
            }
            let n = file.read(&mut buf).await.map_err(read_failed)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            self.dc
                .send(&bytes::Bytes::copy_from_slice(&buf[..n]))
                .await
                .map_err(|e| ("send_failed", Some(e.to_string())))?;
            sent += n as u64;
        }
        send_json(
            &self.dc,
            &serde_json::json!({
                "t": "rc:record.done", "id": id, "name": name, "bytes": sent,
                "size": size, "sha256": hex::encode(hasher.finalize()),
            }),
        )
        .await;
        Ok(sent)
    }

    fn cancel(&self, id: &str) {
        if let Ok(t) = self.transfer.lock()
            && let Some((tid, flag)) = t.as_ref()
            && (id.is_empty() || tid == id)
        {
            flag.store(true, Ordering::Release);
        }
    }

    /// The session is over: its channel closed (`on_close`, the channel
    /// watch) or the signalling loop said so ([`session_ended`]). A prompt
    /// standing for it is withdrawn. A recording it holds is DETACHED
    /// (P3b-3): it waits for its controller's next session for the re-attach
    /// grace, its banner still up, and ends `session_ended` if nobody comes
    /// back ([`grace_watch`]). Once, whichever gets here first.
    fn end_session(&self) {
        if self.gone.swap(true, Ordering::AcqRel) {
            return;
        }
        // ⚠️ Read only after `gone` is set (#3433). `ask_host` registers its
        // question under this lock, and only while `gone` is clear: either it
        // sees this end and asks nobody, or this sees its question, armed,
        // and withdraws it.
        let prompt = self.prompt.lock().ok().and_then(|p| p.clone());
        if let Some(p) = prompt {
            self.ctx.consent.cancel(&p);
        }
        // A transfer has nowhere left to go (the controller resumes it from
        // its offset on the next session).
        self.cancel("");
        self.detach_recording(false);
        // The channel's callbacks hold this handler, and it holds the
        // channel: without letting go here neither is ever freed, nor the
        // session's queue the handler keeps. A follower still reporting keeps
        // its own reference until it has.
        self.dc.on_message(Box::new(|_| Box::pin(async {})));
        self.dc.on_close(Box::new(|| Box::pin(async {})));
    }

    /// The person at the device ended this session ([`host_ended`]): its
    /// recording stops now, `host_stopped`, reported by its follower, and is
    /// never detached (`ending` is set first).
    fn host_ended(&self) {
        if self.gone.load(Ordering::Acquire) {
            return;
        }
        if self.owns_active() && !self.ending.swap(true, Ordering::AcqRel) {
            info!(session = %self.ctx.session_id, "the host ended the session — stopping its remote recording");
            tokio::spawn(async move {
                if let Some(m) = manager() {
                    m.stop_with(Some("host_stopped")).await;
                }
            });
        }
        self.end_session();
    }

    /// P3b-3 — put this session's recording into the re-attach grace. Once:
    /// the session's end (`end_session`) and the follower finding it gone
    /// both land here, and whichever comes first detaches it. The follower's
    /// look is what stops it following; the detach is the same either way.
    ///
    /// A recording this session already asked to end is left to finish: its
    /// follower reports the ending. One that moved to another session (picked
    /// up) is not this session's any more.
    ///
    /// #3447 — `follower`: the session's follower hands the recording on, and
    /// the entry says so (under the slot's lock, as it goes in or onto the
    /// one there). `true` = the grace holds it now, put there here or before:
    /// only then does the follower stop following it. Otherwise (asked to end
    /// since the follower looked, its recorder still launching, not this
    /// session's) the follower looks again. It used to leave on a detach that
    /// did nothing, and that ending then had nobody to report it.
    fn detach_recording(&self, follower: bool) -> bool {
        if !self.owns_active() || self.ending.load(Ordering::Acquire) {
            return false;
        }
        let Some(m) = manager() else { return false };
        let sid = self.ctx.session_id;
        let d = Detached {
            session_id: sid,
            controller_user_id: self.ctx.controller_user_id,
            id: self
                .current
                .lock()
                .ok()
                .and_then(|c| c.clone())
                .unwrap_or_default(),
            unattended: self.unattended.load(Ordering::Acquire),
            file: file_name(m.state().path.as_deref()),
            stopping: false,
            handed_on: follower,
            indicator: self.ctx.indicator.clone(),
            outbound: self.ctx.outbound.clone(),
        };
        // ⚠️ `ending` read again under the slot's lock (#3433): a start that
        // finds its session ended once its recorder runs sets it, then takes
        // back under that lock whatever is here, so the recording is that
        // start's to stop or the grace's to hold, never both.
        let detached = slot(|s| (!self.ending.load(Ordering::Acquire)).then(|| s.detach(d)));
        match detached.flatten() {
            Some(Detach::Done) => {}
            // Another session's recording, over, whose grace had not looked
            // since: finished here, or its banner stays up for good.
            Some(Detach::Evicted(old)) => finish_detached(m, old),
            // In the grace already (a follower's hand-on marked on it).
            Some(Detach::Already) => return true,
            // Its recorder still launching, where the start decides (#3451);
            // or asked to end since the first look.
            Some(Detach::Launching) | None => return false,
        }
        info!(
            session = %sid,
            grace_s = m.reattach_grace().as_secs(),
            "session ended while recording — waiting for its controller to come back"
        );
        tokio::spawn(grace_watch(sid));
        true
    }

    /// Follow a recording this session started (or picked up, P3b-3) until
    /// its file is final: progress once a second, a stop when the owner
    /// switches remote recording off or someone signs in at an unattended
    /// one, then how it ended. A session that drops hands the recording to
    /// the re-attach grace and stops following it.
    ///
    /// `file` is WHICH recording (its file name) and `speaker` this
    /// follower's claim to report its ending ([`Speakers`]).
    async fn follow(
        self: Arc<Self>,
        id: String,
        unattended: bool,
        file: Option<String>,
        speaker: u64,
    ) {
        let Some(m) = manager() else { return };
        let file = file.unwrap_or_default();
        let sid = self.ctx.session_id;
        let mut gates_rx = gates_tx().subscribe();
        let mut tick = tokio::time::interval(PROGRESS_EVERY);
        let mut stopping = false;
        loop {
            tokio::select! {
                _ = tick.tick() => {}
                changed = gates_rx.changed() => {
                    if changed.is_err() {
                        // Unreachable (the sender is a static); keep ticking.
                    }
                }
            }
            // P3b-3 — another session's follower speaks for THIS recording
            // now (a pick-up).
            if superseded(&file, speaker) {
                return;
            }
            let st = m.state();
            let running =
                st.active && file_name(st.path.as_deref()).as_deref() == Some(file.as_str());
            if running && !self.owns_active() {
                // Moved to another session whose follower has not claimed it
                // yet: its claim comes before its first look.
                continue;
            }
            if running {
                // P3b-3 — the session is gone and this session had not asked
                // it to end: the recording is detached (here if nothing else
                // has done it), and whoever picks it up, or the grace, reports
                // how it ends. A stop this session asked for is still
                // reported here.
                if !self.ending.load(Ordering::Acquire)
                    && (self.gone.load(Ordering::Acquire)
                        || slot(|s| s.holds(sid)) == Some(true)
                        || channel_gone(&self.dc))
                {
                    // #3447 — it stops following only once the grace holds
                    // the recording, its hand-on marked; else it looks again.
                    if self.detach_recording(true) {
                        return;
                    }
                    continue;
                }
                let off = !gates().enabled;
                // P1f — an UNATTENDED recording ends the moment someone signs
                // in: they never saw it start, and nothing on their screen
                // says it runs. Asked fresh every tick, never from a cache;
                // an answer that cannot be had counts as "someone" (closed),
                // and so does one not had in time (#3830, `NotKnownYet`).
                // ⚠️ Asked ONLY while unattended: an attended recording's
                // person is at the screen with its banner up, and a hung
                // logind must not end it.
                let signed_in = unattended
                    && !stopping
                    && fresh_remote_identity(m).await != Ok(Identity::Unattended);
                if !stopping && (off || signed_in) {
                    stopping = true;
                    self.ending.store(true, Ordering::Release);
                    let reason = if off {
                        "gate_revoked"
                    } else {
                        "session_changed"
                    };
                    info!(session = %sid, reason, "stopping a remote recording");
                    tokio::spawn(async move {
                        if let Some(m) = manager() {
                            m.stop_with(Some(reason)).await;
                        }
                    });
                }
                let mut s = StateMsg::new(&id, "recording");
                s.name = file_name(st.path.as_deref());
                s.bytes = st.bytes;
                s.duration_ms = st.duration_ms;
                s.audio = st.system_audio;
                s.unattended = unattended;
                send(&self.dc, &s).await;
                continue;
            }
            // Over: how it ended is the state's `last`, if `last` is this
            // recording (another may have begun and ended since the last
            // look, and its numbers are not this one's). A `last` with no
            // file is a failure, which names no recording to tell by.
            let last = st.last.clone().filter(|l| {
                file.is_empty()
                    || l.path.is_none()
                    || file_name(l.path.as_deref()).as_deref() == Some(file.as_str())
            });
            let failed = last.as_ref().is_some_and(|l| l.path.is_none());
            let last = last.unwrap_or_default();
            let name = if failed {
                None
            } else {
                file_name(last.path.as_deref()).or_else(|| (!file.is_empty()).then(|| file.clone()))
            };
            let mut s = StateMsg::new(&id, if failed { "failed" } else { "stopped" });
            s.reason = Some(if last.reason.is_empty() {
                "requested".into()
            } else {
                last.reason.clone()
            });
            s.detail = last.detail.clone();
            s.name = name.clone();
            s.bytes = last.bytes;
            s.duration_ms = last.duration_ms;
            send(&self.dc, &s).await;
            self.report(
                RecordingActivityKind::Stopped,
                name,
                Some(last.bytes),
                Some(last.duration_ms),
                s.reason.clone(),
            );
            self.ctx.indicator.end_recording(sid);
            if let Ok(mut c) = self.current.lock() {
                *c = None;
            }
            self.ending.store(false, Ordering::Release);
            info!(session = %sid, reason = ?s.reason, bytes = last.bytes, "remote recording ended");
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn on() -> Gates {
        Gates {
            enabled: true,
            audio: false,
        }
    }

    fn detached(session: ObjectId, user: ObjectId) -> Detached {
        Detached {
            session_id: session,
            controller_user_id: user,
            id: "r1".into(),
            unattended: false,
            file: Some("a.mp4".into()),
            stopping: false,
            handed_on: false,
            indicator: crate::indicator::ViewerIndicator::disabled(),
            outbound: mpsc::channel::<ClientMsg>(1).0,
        }
    }

    /// FR-85 decision 6 — a login screen has its own wire code, with the
    /// device's words; every other identity refusal is `unavailable`, with
    /// its words. Red when the code is folded into `unavailable`: the viewer
    /// would say "can't record right now" where "once someone signs in" is
    /// the answer.
    #[test]
    fn a_login_screen_is_its_own_refusal_on_the_wire() {
        assert_eq!(
            identity_refusal(Refusal::LoginScreen),
            (
                "login_screen",
                Some(Refusal::LoginScreen.message().to_string())
            )
        );
        for r in [
            Refusal::NoConsoleUser,
            Refusal::RootDaemon,
            Refusal::SwitchedOff,
            Refusal::NotKnownYet,
        ] {
            assert_eq!(
                identity_refusal(r),
                ("unavailable", Some(r.message().to_string())),
                "{r:?}"
            );
        }
    }

    /// P3b-3 — the slot hands a detached recording to ONE party. A recording
    /// the grace is stopping is never picked up (its ending would be
    /// reported twice, on two sessions); the same session never detaches
    /// twice; a detach over ANOTHER session's recording hands that one back
    /// to be finished, or its banner would stay up for good.
    #[test]
    fn the_slot_hands_a_detached_recording_to_one_party() {
        let (a, b, user, other) = (
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
            ObjectId::new(),
        );
        let mut s = Slot::default();
        assert!(matches!(s.detach(detached(a, user)), Detach::Done));
        assert!(matches!(s.detach(detached(a, user)), Detach::Already));
        assert!(
            s.pick_up(other).is_none(),
            "another controller picked it up"
        );
        assert_eq!(s.waiting(a), Some(false));

        // The grace claims it for a stop: from here nobody picks it up.
        assert!(s.claim_stop(a));
        assert!(!s.claim_stop(a), "claimed twice");
        assert!(
            s.pick_up(user).is_none(),
            "picked up while the grace stops it"
        );
        assert_eq!(s.waiting(a), None, "a stopping recording still waits");
        assert!(s.holds(a));
        assert!(s.take(a).is_some());
        assert!(s.take(a).is_none());

        // Its own controller picks up one that waits.
        assert!(matches!(s.detach(detached(a, user)), Detach::Done));
        assert!(s.pick_up(user).is_some_and(|d| d.session_id == a));
        assert!(!s.holds(a));

        // A detach over another session's recording hands that one back.
        assert!(matches!(s.detach(detached(a, user)), Detach::Done));
        match s.detach(detached(b, user)) {
            Detach::Evicted(old) => assert_eq!(old.session_id, a),
            _ => panic!("the other session's recording was not handed back"),
        }
        assert!(s.holds(b) && !s.holds(a));
    }

    /// #3451 — nothing detaches a recording whose recorder is still
    /// launching: its start decides once the recorder runs. So nothing can
    /// pick it up first and leave that decision too late. Another session's
    /// detach is not held up, and a second start's mark (one that found the
    /// recorder busy) comes off without taking the launching start's.
    #[test]
    fn a_launching_recording_is_never_detached() {
        let (a, b, user) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        let mut s = Slot::default();
        s.launching(a);
        assert!(matches!(s.detach(detached(a, user)), Detach::Launching));
        assert!(s.pick_up(user).is_none(), "picked up while it launched");
        assert!(matches!(s.detach(detached(b, user)), Detach::Done));

        s.launching(a);
        s.launched(a);
        assert!(
            matches!(s.detach(detached(a, user)), Detach::Launching),
            "a busy start's mark took the launching start's with it"
        );
        s.launched(a);
        match s.detach(detached(a, user)) {
            Detach::Evicted(old) => assert_eq!(old.session_id, b),
            _ => panic!("once launched, the recording is detached as any other"),
        }
        assert!(s.holds(a));
    }

    /// #3447 — a follower hands its recording on by marking the entry, under
    /// the slot's lock, whoever put the entry there: the session's end first
    /// (its follower still follows it), or the follower's own detach. A later
    /// detach that is not the follower's never takes the mark off.
    #[test]
    fn a_followers_hand_on_is_marked_on_the_entry() {
        let (a, user) = (ObjectId::new(), ObjectId::new());
        let handing_on = || Detached {
            handed_on: true,
            ..detached(a, user)
        };
        let mut s = Slot::default();
        assert!(matches!(s.detach(detached(a, user)), Detach::Done));
        assert!(s.held.as_ref().is_some_and(|d| !d.handed_on));
        assert!(matches!(s.detach(handing_on()), Detach::Already));
        assert!(
            s.held.as_ref().is_some_and(|d| d.handed_on),
            "the follower left and the entry does not say so"
        );
        assert!(matches!(s.detach(detached(a, user)), Detach::Already));
        assert!(
            s.held.as_ref().is_some_and(|d| d.handed_on),
            "a session end's detach took the follower's mark off"
        );
        assert!(s.take(a).is_some());
        assert!(matches!(s.detach(handing_on()), Detach::Done));
        assert!(s.held.as_ref().is_some_and(|d| d.handed_on));
    }

    /// #3447 — whoever takes a detached recording out of the slot (the grace,
    /// a detach over it, a pick-up whose recording ended) reports its ending
    /// only once its follower has handed it on. Before that the follower
    /// still follows it and reports it: both speaking was two `stopped` for
    /// one recording, and its banner taken down twice.
    #[test]
    fn a_recording_its_follower_still_follows_is_not_reported_by_its_taker() {
        let m = RecordingManager::new("roomlerd".into(), "config.toml".into());
        let (a, user) = (ObjectId::new(), ObjectId::new());
        let (tx, mut rx) = mpsc::channel::<ClientMsg>(4);
        finish_detached(
            &m,
            Detached {
                outbound: tx.clone(),
                ..detached(a, user)
            },
        );
        assert!(
            rx.try_recv().is_err(),
            "reported while its follower still follows it"
        );
        finish_detached(
            &m,
            Detached {
                handed_on: true,
                outbound: tx,
                ..detached(a, user)
            },
        );
        assert!(matches!(
            rx.try_recv(),
            Ok(ClientMsg::RecordingActivity {
                kind: RecordingActivityKind::Stopped,
                session_id,
                ..
            }) if session_id == a
        ));
        assert!(rx.try_recv().is_err(), "reported twice");
    }

    /// P3b-3 — a recording's ending has one speaker. A pick-up's claim for
    /// the SAME recording silences the dropped session's follower; a NEW
    /// recording's claim does not silence the follower of the one before,
    /// which has yet to report its ending.
    #[test]
    fn a_new_recording_does_not_silence_the_last_ones_follower() {
        let mut sp = Speakers::default();
        let first = sp.claim("a.mp4");
        assert!(!sp.superseded("a.mp4", first));
        let picked_up = sp.claim("a.mp4");
        assert!(
            sp.superseded("a.mp4", first),
            "the dropped session's follower still speaks"
        );
        assert!(!sp.superseded("a.mp4", picked_up));
        let _next = sp.claim("b.mp4");
        assert!(
            !sp.superseded("a.mp4", picked_up),
            "a new recording silenced the last one's follower"
        );
    }

    #[test]
    fn nothing_is_served_unless_the_owner_opted_in_and_a_recorder_can_run() {
        // P3c-2: a recorder that could serve says only that it exists.
        assert_eq!(advertise(Gates::default(), true, true), vec!["available"]);
        assert!(
            advertise(on(), false, true).is_empty(),
            "a host that cannot record a remote session must claim nothing, not even `available`"
        );
        assert!(advertise(Gates::default(), false, true).is_empty());
        assert_eq!(advertise(on(), true, true), vec!["available", "remote"]);
        let both = Gates {
            enabled: true,
            audio: true,
        };
        assert_eq!(
            advertise(both, true, true),
            vec!["available", "remote", "remote-audio"]
        );
        assert_eq!(
            advertise(both, true, false),
            vec!["available", "remote"],
            "where computer audio cannot be recorded (a Mac, a build without audio), \
             no audio claim — whatever the owner set (#1760)"
        );
        // The audio gate alone opts nothing in.
        let audio_only = Gates {
            enabled: false,
            audio: true,
        };
        assert_eq!(advertise(audio_only, true, true), vec!["available"]);
    }

    #[test]
    fn the_prechecks_refuse_in_order_and_by_name() {
        let off = Gates::default();
        assert_eq!(
            precheck(off, false, true, false, true),
            Err("disabled_on_device")
        );
        assert_eq!(
            precheck(on(), false, false, true, false),
            Err("unavailable")
        );
        assert_eq!(
            precheck(on(), true, true, true, false),
            Err("audio_not_allowed")
        );
        let both = Gates {
            enabled: true,
            audio: true,
        };
        // #1760 — a device that cannot record computer audio at all names
        // that, ahead of the owner's gate: a fact no setting fixes, where
        // `audio_not_allowed` would send the controller to ask the owner.
        assert_eq!(
            precheck(both, true, true, false, false),
            Err("audio_unsupported"),
            "the owner allowed it, but this device cannot record it"
        );
        assert_eq!(
            precheck(on(), true, true, false, false),
            Err("audio_unsupported"),
            "with both against it, the platform is the one named"
        );
        assert_eq!(precheck(both, true, true, true, true), Err("busy"));
        assert_eq!(precheck(both, true, true, true, false), Ok(()));
        assert_eq!(precheck(on(), true, false, false, false), Ok(()));
        assert_eq!(
            precheck(both, true, false, false, false),
            Ok(()),
            "a video-only start on such a device is not the audio gate's business"
        );
    }

    /// #1760 — computer audio is ONE answer at every entry point, on both
    /// kinds of device. `supported` stands in for `system_audio_supported()`
    /// (the `audio` feature on Windows or Linux), so a Mac's answer is
    /// checked on a Windows or Linux box and the reverse. What is advertised,
    /// what a start is refused, and what every state tells the viewer must
    /// agree: before this, a Mac's gates read only the audio FEATURE, so it
    /// advertised `remote-audio`, let the start through, and the recorder
    /// refused it as a bare `start_failed`. Red with the `supported` check
    /// dropped from `audio_unavailable`.
    #[test]
    fn computer_audio_is_one_answer_at_every_entry_point() {
        let both = Gates {
            enabled: true,
            audio: true,
        };
        // A device that cannot record it: named as such whatever the owner
        // set, never offered, never started.
        assert_eq!(audio_unavailable(both, false), Some("audio_unsupported"));
        assert_eq!(
            audio_unavailable(on(), false),
            Some("audio_unsupported"),
            "the platform comes before the owner's gate"
        );
        assert!(
            !advertise(both, true, false)
                .iter()
                .any(|c| c == "remote-audio")
        );
        assert_eq!(
            precheck(both, true, true, false, false),
            Err("audio_unsupported")
        );
        // A device that can: the owner's gate decides, and says so.
        assert_eq!(audio_unavailable(both, true), None);
        assert_eq!(audio_unavailable(on(), true), Some("audio_not_allowed"));
        assert!(
            advertise(both, true, true)
                .iter()
                .any(|c| c == "remote-audio")
        );
        assert_eq!(precheck(both, true, true, true, false), Ok(()));
        // The three entry points agree on every combination.
        for enabled in [false, true] {
            for audio in [false, true] {
                for supported in [false, true] {
                    let g = Gates { enabled, audio };
                    let offered = enabled && audio_unavailable(g, supported).is_none();
                    assert_eq!(
                        advertise(g, true, supported)
                            .iter()
                            .any(|c| c == "remote-audio"),
                        offered,
                        "advertise {g:?} supported={supported}"
                    );
                    assert_eq!(
                        precheck(g, true, true, supported, false).is_ok(),
                        offered,
                        "precheck {g:?} supported={supported}"
                    );
                }
            }
        }
    }

    #[test]
    fn the_wire_parses_and_speaks_the_documented_shapes() {
        assert_eq!(
            serde_json::from_str::<Incoming>(r#"{"t":"rc:record.start","id":"a1","audio":true}"#)
                .unwrap(),
            Incoming::Start {
                id: "a1".into(),
                audio: true
            }
        );
        assert_eq!(
            serde_json::from_str::<Incoming>(r#"{"t":"rc:record.start"}"#).unwrap(),
            Incoming::Start {
                id: String::new(),
                audio: false
            },
            "audio is OFF unless asked for"
        );
        assert_eq!(
            serde_json::from_str::<Incoming>(r#"{"t":"rc:record.stop","id":"a1"}"#).unwrap(),
            Incoming::Stop { id: "a1".into() }
        );
        // ⚠️ There is no microphone on this wire: a field that asks for one is
        // ignored, never honoured.
        assert_eq!(
            serde_json::from_str::<Incoming>(
                r#"{"t":"rc:record.start","id":"m","microphone":true}"#
            )
            .unwrap(),
            Incoming::Start {
                id: "m".into(),
                audio: false
            }
        );

        let mut s = StateMsg::new("a1", "refused");
        s.reason = Some("no_indicator_surface".into());
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["t"], "rc:record.state");
        assert_eq!(v["state"], "refused");
        assert_eq!(v["reason"], "no_indicator_surface");
        assert!(v.get("name").is_none() && v.get("detail").is_none());
        // #1760 — `audio_unavailable` is absent where computer audio is
        // available (so an old device and an able one read alike), and the
        // code where it is not.
        assert!(
            v.get("audio_unavailable").is_none(),
            "absent where computer audio is available: {v}"
        );
        let mut s = StateMsg::new("", "idle");
        s.audio_unavailable = audio_unavailable(on(), false);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["audio_unavailable"], "audio_unsupported");
        s.audio_unavailable = audio_unavailable(on(), true);
        let v = serde_json::to_value(&s).unwrap();
        assert_eq!(v["audio_unavailable"], "audio_not_allowed");
        s.audio_unavailable = audio_unavailable(
            Gates {
                enabled: true,
                audio: true,
            },
            true,
        );
        let v = serde_json::to_value(&s).unwrap();
        assert!(v.get("audio_unavailable").is_none(), "{v}");
    }

    #[test]
    fn the_controller_is_told_a_file_name_never_a_path() {
        let p = if cfg!(windows) {
            r"C:\Users\someone\Videos\Roomler\Roomler Recording 2026-09-25 14-30-12.mp4"
        } else {
            "/home/someone/Videos/Roomler/Roomler Recording 2026-09-25 14-30-12.mp4"
        };
        assert_eq!(
            file_name(Some(p)).as_deref(),
            Some("Roomler Recording 2026-09-25 14-30-12.mp4")
        );
        assert_eq!(file_name(None), None);
    }

    /// A recording and its sidecar, in `dir`.
    fn made(dir: &Path, name: &str, initiator: Option<super::super::sidecar::Initiator>) {
        use super::super::mp4::ColorInfo;
        use super::super::sidecar::{AudioInfo, SIDECAR_VERSION, Sidecar};
        let path = dir.join(name);
        std::fs::write(&path, b"not really an mp4").unwrap();
        if let Some(initiator) = initiator {
            let sc = Sidecar {
                version: SIDECAR_VERSION,
                file: name.into(),
                initiator,
                started_at: "2026-09-25T12:30:12Z".into(),
                ended_at: None,
                duration_ms: 1000,
                width: 320,
                height: 240,
                fps: 30,
                codec: "h264".into(),
                encoder: "openh264".into(),
                color: ColorInfo::BT601_LIMITED,
                audio: AudioInfo::default(),
                frames: 30,
                late_ticks: 0,
                events: Vec::new(),
                stop_reason: None,
                bytes: 17,
                pointer: None,
                scaled_from: None,
            };
            std::fs::write(Sidecar::path_for(&path), sc.to_json()).unwrap();
        }
    }

    /// P3b-2 — a recording is a controller's to list or fetch only when its
    /// sidecar says THAT user started it remotely: not the person at the
    /// device's own, not another controller's, not one with no sidecar or a
    /// broken one.
    #[test]
    fn only_the_controller_who_started_it_owns_a_recording() {
        use super::super::sidecar::Initiator;
        let dir = tempfile::tempdir().unwrap();
        let me = ObjectId::new();
        let other = ObjectId::new();
        let remote = |who: &ObjectId| Initiator::Remote {
            controller_user_id: who.to_hex(),
            controller_name: Some("x".into()),
        };
        made(dir.path(), "mine.mp4", Some(remote(&me)));
        made(dir.path(), "theirs.mp4", Some(remote(&other)));
        made(
            dir.path(),
            "local.mp4",
            Some(Initiator::Local { user: None }),
        );
        made(dir.path(), "bare.mp4", None);
        made(dir.path(), "broken.mp4", None);
        std::fs::write(dir.path().join("broken.mp4.roomler.json"), b"{nope").unwrap();

        assert!(owned_by(dir.path(), "mine.mp4", &me));
        for name in [
            "theirs.mp4",
            "local.mp4",
            "bare.mp4",
            "broken.mp4",
            "absent.mp4",
        ] {
            assert!(!owned_by(dir.path(), name, &me), "{name}");
        }
        let listed: Vec<String> = owned_recordings(dir.path(), &me)
            .into_iter()
            .map(|r| r.name)
            .collect();
        assert_eq!(listed, vec!["mine.mp4"]);
        assert!(owned_recordings(dir.path(), &ObjectId::new()).is_empty());
    }

    /// P3b-2 — a download never follows a link out of the folder.
    #[test]
    fn a_link_at_a_recordings_name_is_never_opened() {
        let dir = tempfile::tempdir().unwrap();
        let outside = dir.path().join("outside.txt");
        std::fs::write(&outside, b"secret").unwrap();
        let real = dir.path().join("real.mp4");
        std::fs::write(&real, b"a recording").unwrap();
        assert!(open_no_follow(&real).is_ok(), "the positive control");
        assert!(
            open_no_follow(dir.path()).is_err(),
            "a directory is not a recording"
        );

        let link = dir.path().join("link.mp4");
        #[cfg(unix)]
        let made = std::os::unix::fs::symlink(&outside, &link).is_ok();
        // Creating a symlink on Windows needs a privilege (or developer
        // mode): where it is refused, the case cannot be staged here.
        #[cfg(windows)]
        let made = std::os::windows::fs::symlink_file(&outside, &link).is_ok();
        if made {
            assert!(
                open_no_follow(&link).is_err(),
                "followed a link out of the folder"
            );
        }
    }

    #[test]
    fn adopt_follows_the_config_and_only_signals_a_change() {
        let mut cfg = roomler_node_core::config::test_fixture();
        cfg.record_remote_enabled = true;
        adopt(&cfg);
        let rx = gates_tx().subscribe();
        adopt(&cfg);
        assert!(!rx.has_changed().unwrap(), "the same gates are not news");
        cfg.record_remote_enabled = false;
        adopt(&cfg);
        assert!(
            rx.has_changed().unwrap(),
            "an OFF must reach a recording in progress"
        );
        assert_eq!(gates(), Gates::default());
    }
}

/// #3830 — the console lookup held up: what the daemon shows, decides and
/// watches while logind does not answer. The `loginctl` walk is stood in
/// (`launch::unix::StandIn`) and the manager decides as a Linux root daemon;
/// everything above the walk is the daemon's own. Each probe runs as a task on
/// a multi-thread runtime like the daemon's and is waited for from the test's
/// own thread, so a probe that holds a worker cannot also hold up its verdict.
#[cfg(all(test, target_os = "linux"))]
mod console_lookup_tests {
    use super::*;
    use crate::recording::launch::unix::{Seat, StandIn};
    use std::path::PathBuf;
    use std::sync::atomic::AtomicUsize;
    use std::sync::{Condvar, PoisonError};
    use tunnel_core::localapi::{RecordStartOpts, Response};

    /// How long a caller that must have an answer waits for the stood-in
    /// lookup, as the daemon's callers wait for logind.
    const WAIT: Duration = Duration::from_millis(300);
    /// What "at once" may take on a busy CI runner: the bar #3830 sets for
    /// `roomler status` while logind is paused.
    const AT_ONCE: Duration = Duration::from_millis(500);
    /// How long a test waits for the lookups it started to begin (#4134):
    /// far longer than a busy runner takes to schedule a thread. A count
    /// already there returns at once, so only a lookup that never begins
    /// waits this out.
    const BEGINS: Duration = Duration::from_secs(10);

    /// Lookups, counted as they begin. The first `quick` answer at once; every
    /// later one holds until the gate opens, as a stopped logind holds
    /// `loginctl`.
    #[derive(Clone, Default)]
    struct Held(Arc<HeldState>);

    #[derive(Default)]
    struct HeldState {
        open: StdMutex<bool>,
        opened: Condvar,
        began: AtomicUsize,
    }

    impl Held {
        fn lookup(
            &self,
            quick: usize,
            first: Seat,
            then: Seat,
        ) -> impl Fn() -> Seat + Send + Sync + 'static {
            let held = self.clone();
            move || {
                if held.0.began.fetch_add(1, Ordering::SeqCst) < quick {
                    return first;
                }
                let open = held.0.open.lock().unwrap_or_else(PoisonError::into_inner);
                drop(
                    held.0
                        .opened
                        .wait_while(open, |open| !*open)
                        .unwrap_or_else(PoisonError::into_inner),
                );
                then
            }
        }

        fn open(&self) {
            *self.0.open.lock().unwrap_or_else(PoisonError::into_inner) = true;
            self.0.opened.notify_all();
        }

        fn began(&self) -> usize {
            self.0.began.load(Ordering::SeqCst)
        }

        /// The lookups begun, once `want` of them have, waited for `within`
        /// at most. A lookup counts when its own thread runs it, and an ask
        /// can answer before that thread has run: `now` at once, and an ask
        /// that waits once its wait is out. So a count read straight after
        /// the asks can miss a lookup they started (#4134). The caller
        /// asserts the exact count, so one lookup more than `want` still
        /// fails.
        fn began_within(&self, want: usize, within: Duration) -> usize {
            let deadline = Instant::now() + within;
            loop {
                let began = self.began();
                if began >= want {
                    return began;
                }
                assert!(
                    Instant::now() < deadline,
                    "{began} of {want} lookups began within {within:?}"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    /// Opens the gate when dropped: a failed assertion leaves nothing held,
    /// and the runtime declared before it can shut down.
    struct OpenedAtTheEnd(Held);

    impl Drop for OpenedAtTheEnd {
        fn drop(&mut self) {
            self.0.open();
        }
    }

    /// A manager that decides as a Linux root daemon whose console lookup is
    /// `lookup`, for the rest of the test binary's life: the remote path takes
    /// a `'static` one.
    fn manager_over(
        lookup: impl Fn() -> Seat + Send + Sync + 'static,
    ) -> &'static Arc<RecordingManager> {
        Box::leak(Box::new(Arc::new(
            RecordingManager::new(
                PathBuf::from("does-not-exist-so-a-spawn-would-fail"),
                PathBuf::from("does-not-exist.toml"),
            )
            .with_console_stand_in(StandIn::new(lookup, WAIT)),
        )))
    }

    /// A runtime like the daemon's: more than one worker, timers and I/O.
    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("a runtime")
    }

    /// `probe`, run as a task on `rt`: its answer and how long it took,
    /// waited for `within` at most from THIS thread.
    fn on_a_worker<T: Send + 'static>(
        rt: &tokio::runtime::Runtime,
        within: Duration,
        probe: impl Future<Output = T> + Send + 'static,
    ) -> Result<(T, Duration), String> {
        let (tx, rx) = std::sync::mpsc::channel();
        let asked = Instant::now();
        rt.spawn(async move {
            let answer = probe.await;
            let _ = tx.send((answer, asked.elapsed()));
        });
        rx.recv_timeout(within)
            .map_err(|_| format!("no answer within {within:?}"))
    }

    fn initiator() -> RemoteInitiator {
        RemoteInitiator {
            session_id: ObjectId::new(),
            controller_user_id: ObjectId::new(),
            controller_name: "Tester".into(),
        }
    }

    /// #3830 — a console lookup that never answers holds up no worker. While
    /// it hangs, the status the tray polls (`record_status`), the caps the
    /// heartbeat sends (`record_caps()`), a listing and a local start (what is
    /// decided) and P1f's fresh check (what the watch over an unattended
    /// recording asks every second) all ask, again and again, from tasks on a
    /// two-worker runtime, and a 10 ms timer beside them still wakes on time:
    /// the runtime canary's own measure (`runtime_canary.rs`). And the hang
    /// holds one lookup, however many ask.
    ///
    /// Red before #3830: the first caller held the console cache's mutex
    /// across the lookup on its worker, the next blocked on that mutex on the
    /// other, and no worker was left to drive the timer.
    #[test]
    fn a_console_lookup_that_never_answers_delays_no_timer() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let m = manager_over(held.lookup(0, Seat::Empty, Seat::Person(1000)));
        // What is shown: one reader per worker, and one more.
        for _ in 0..3 {
            rt.spawn(async move {
                for _ in 0..1_000 {
                    let _ = m.status();
                    let _ = advertised_by(Some(Arc::as_ref(m)));
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            });
        }
        // What is decided.
        rt.spawn(async move {
            for _ in 0..1_000 {
                let _ = m.list().await;
                let _ = m.start(RecordStartOpts::default()).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        // What P1f's watch asks.
        rt.spawn(async move {
            for _ in 0..1_000 {
                let _ = fresh_remote_identity(m).await;
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        });
        let tick = Duration::from_millis(10);
        let late = on_a_worker(&rt, Duration::from_secs(10), async move {
            let mut worst = Duration::ZERO;
            for _ in 0..100 {
                let asked = tokio::time::Instant::now();
                tokio::time::sleep(tick).await;
                worst = worst.max(asked.elapsed().saturating_sub(tick));
            }
            worst
        });
        let began = held.began_within(1, BEGINS);
        let (worst, _) = late.expect("a 10 ms timer kept waking while the console lookup hung");
        assert!(
            worst < AT_ONCE,
            "a 10 ms timer woke {worst:?} late while the console lookup hung"
        );
        assert_eq!(began, 1, "one lookup in flight, however many asked");
    }

    /// #3830 — the status the tray polls (`record_status`) and the caps the
    /// heartbeat sends (`record_caps()`, which is `advertised()`) answer at
    /// once while the console lookup hangs, asked from a worker. With no
    /// answer had yet, the status says who is signed in cannot be told, and
    /// the caps still say `available`: a capability, not who is at the screen
    /// (as at a login screen, decision 6), so the viewer's Record control does
    /// not come and go with logind.
    ///
    /// Red before #3830: both waited on the lookup for as long as logind did
    /// not answer.
    #[test]
    fn the_status_and_the_caps_answer_while_the_console_lookup_hangs() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let m = manager_over(held.lookup(0, Seat::Empty, Seat::Person(1000)));
        let available = RecordCap::Available.wire().to_string();
        // The first asks start the lookup; the later ones find it hanging.
        for _ in 0..3 {
            let (status, took) = on_a_worker(&rt, AT_ONCE * 4, async move { m.status() })
                .expect("the status answers while the console lookup hangs");
            assert!(took < AT_ONCE, "the status took {took:?}");
            match status {
                Response::Recording(st) => {
                    assert!(!st.available, "{st:?}");
                    assert_eq!(
                        st.unavailable_reason.as_deref(),
                        Some(Refusal::NotKnownYet.message()),
                        "{st:?}"
                    );
                }
                other => panic!("{other:?}"),
            }
            let (caps, took) = on_a_worker(&rt, AT_ONCE * 4, async move {
                advertised_by(Some(Arc::as_ref(m)))
            })
            .expect("the caps answer while the console lookup hangs");
            assert!(took < AT_ONCE, "the caps took {took:?}");
            assert!(caps.contains(&available), "{caps:?}");
        }
        assert_eq!(
            held.began_within(1, BEGINS),
            1,
            "one lookup in flight, however many asked"
        );
    }

    /// #3830 — FR-85 P1f's guards ask who is signed in afresh, and a fresh
    /// check with no answer in time is NOT CONFIRMED: never the answer had
    /// before it, never "nobody". The last answer here was "no session, and no
    /// screen the recorder could reach" (an unattended recording could start),
    /// and then logind stops answering.
    /// - The check a remote start decides on before it skips the indicator,
    ///   which is also what the watch over an unattended recording asks every
    ///   tick (`fresh_remote_identity`), answers `NotKnownYet` within its wait:
    ///   the start is refused `unavailable`, and the watch reads it as it reads
    ///   a sign-in, so it stops the recording.
    /// - The launch re-check refuses the start, by that name.
    ///
    /// Red before #3830: a fresh check waited on the lookup for as long as
    /// logind did not answer, and the launch re-check did so on a worker.
    #[test]
    fn a_fresh_check_with_no_answer_in_time_is_not_confirmed() {
        let rt = runtime();
        let held = Held::default();
        let _opened = OpenedAtTheEnd(held.clone());
        let m = manager_over(held.lookup(1, Seat::Empty, Seat::Empty));
        let bound = WAIT + Duration::from_secs(1);
        let (first, _) =
            on_a_worker(&rt, bound, fresh_remote_identity(m)).expect("a check logind answers");
        assert_eq!(
            first,
            Ok(Identity::Unattended),
            "nobody, and no screen: unattended"
        );

        let (fresh, took) = on_a_worker(&rt, bound, fresh_remote_identity(m))
            .expect("a fresh check answers within its wait while the console lookup hangs");
        assert_eq!(
            fresh,
            Err(Refusal::NotKnownYet),
            "not confirmed: never the cached nobody"
        );
        assert!(took >= WAIT, "it answered in {took:?}, before its wait");
        // A start refuses it on the wire; the watch (`follow`, `grace_watch`)
        // stops on anything but `Ok(Unattended)`.
        assert_eq!(identity_refusal(Refusal::NotKnownYet).0, "unavailable");

        let (started, _) = on_a_worker(&rt, bound, async move {
            m.start_remote(initiator(), false, Identity::Unattended)
                .await
        })
        .expect("the launch re-check answers within its wait while the console lookup hangs");
        assert!(
            matches!(started, Err(StartError::Unavailable(Refusal::NotKnownYet))),
            "{started:?}"
        );
        assert_eq!(
            held.began_within(2, BEGINS),
            2,
            "the held lookup, and only it, since the first"
        );
    }

    /// #3830 — with a console lookup that answers, every decision stands as
    /// before: the recorder runs as the person signed in, a login screen
    /// refuses (a local start, and a remote one at the launch re-check, by its
    /// own name) while the device still advertises `available`, and with no
    /// session and no screen a remote recording runs unattended while a local
    /// one is refused. The control for the tests above: green before #3830 and
    /// after.
    #[test]
    fn with_a_console_lookup_that_answers_every_decision_stands() {
        let rt = runtime();
        let bound = WAIT + Duration::from_secs(1);
        let start_locally = |m: &'static Arc<RecordingManager>| async move {
            match m.start(RecordStartOpts::default()).await {
                Response::Error { message } => message,
                other => panic!("a local start went ahead: {other:?}"),
            }
        };

        let person = manager_over(|| Seat::Person(1000));
        let (who, _) =
            on_a_worker(&rt, bound, fresh_remote_identity(person)).expect("a person: answered");
        assert_eq!(who, Ok(Identity::SessionUser { uid: 1000 }));
        let (status, _) =
            on_a_worker(&rt, bound, async move { person.status() }).expect("a status: answered");
        assert!(
            matches!(status, Response::Recording(ref st) if st.available),
            "{status:?}"
        );

        let greeter = manager_over(|| Seat::NoPerson);
        let (who, _) =
            on_a_worker(&rt, bound, fresh_remote_identity(greeter)).expect("a greeter: answered");
        assert_eq!(who, Err(Refusal::LoginScreen));
        let (refused, _) =
            on_a_worker(&rt, bound, start_locally(greeter)).expect("a local start: answered");
        assert_eq!(refused, Refusal::LoginScreen.message());
        let (started, _) = on_a_worker(&rt, bound, async move {
            greeter
                .start_remote(initiator(), false, Identity::Unattended)
                .await
        })
        .expect("a remote start: answered");
        assert!(
            matches!(started, Err(StartError::Unavailable(Refusal::LoginScreen))),
            "{started:?}"
        );
        assert!(
            advertised_by(Some(Arc::as_ref(greeter)))
                .contains(&RecordCap::Available.wire().to_string()),
            "a login screen still advertises `available`"
        );

        let nobody = manager_over(|| Seat::Empty);
        let (who, _) =
            on_a_worker(&rt, bound, fresh_remote_identity(nobody)).expect("nobody: answered");
        assert_eq!(who, Ok(Identity::Unattended));
        let (refused, _) =
            on_a_worker(&rt, bound, start_locally(nobody)).expect("a local start: answered");
        assert_eq!(refused, Refusal::NoConsoleUser.message());
    }
}
