// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Lock-screen detection for the user-context worker (M3 Z-path).
//!
//! Background. The M5 verification on the field-test host + operator confirmed
//! the field gap: when the user presses Win+L (or Windows otherwise
//! switches the input desktop to `winsta0\Winlogon`), the user-
//! context agent worker stays alive — `WTSGetActiveConsoleSessionId`
//! doesn't change, the SCM supervisor's `decide_spawn` returns
//! `KeepCurrent`, the WS connection stays connected, the WebRTC
//! peer stays connected — but capture frames go black/stale because
//! the worker's desktop attachment (`winsta0\Default`) is no longer
//! visible, and input injection is silently dropped because
//! `SendInput` targets the wrong desktop.
//!
//! M3's Z-path closes this in the simplest possible way: detect the
//! lock transition from the user-context worker, paint a static
//! "Host is locked" overlay frame to the encoder until unlock, and
//! suppress input injection. No SYSTEM-context capture+input thread,
//! no IPC, no remote-unlock — just a dignified "we're paused"
//! signal so the operator doesn't see a frozen desktop and assume
//! the agent crashed.
//!
//! Detection mechanism. We poll `OpenInputDesktop` every 500 ms from
//! the user-context worker. Because the worker runs in the user's
//! security context — *not* SYSTEM — the call returns:
//!   - `Ok(Some(_))` with desktop name `"Default"` when the user is
//!     on their normal interactive desktop
//!   - `Ok(None)` (`ERROR_ACCESS_DENIED`) when the input desktop has
//!     transitioned to `winsta0\Winlogon` (the lock screen, UAC
//!     consent, or a service-launched secure prompt)
//!   - `Ok(Some(_))` with a different desktop name in unusual cases
//!     (Citrix / RDP custom desktops); we treat anything that isn't
//!     `Default` as "not visible to me" → locked from our POV.
//!
//! 500 ms is a calm cadence. The actual desktop transition takes
//! ~250 ms on Win11, so the worst case the user sees is one half-
//! second of "frozen" frames before the overlay kicks in. Could be
//! tightened to 250 ms if field reports show that's user-visible,
//! but a full second of poll-loop CPU work × N agents × forever is
//! not free.
//!
//! Why not `WTSRegisterSessionNotification`? It fires on
//! `WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK` exactly when we want,
//! but requires a top-level window owned by the calling process to
//! receive the WM_WTSSESSION_CHANGE message — the agent worker is
//! a console app with no message pump, so plumbing that in adds
//! more code than the polling loop saves. Polling is also more
//! robust to the "user opened a UAC prompt" case which doesn't
//! fire WTS_SESSION_LOCK but DOES switch the input desktop.
//!
//! **FR-164 — one lock state.** "Is the console locked" has ONE answer for
//! every caller: [`console_lock`]. It reads the lock state of the session this
//! device shows from WTS first ([`session_to_ask`]: the daemon's own session,
//! or the console's for the service in session 0), and the input desktop's
//! name only when WTS cannot answer, and the answer says which one answered
//! ([`LockSource`]). The input
//! desktop's name answers a different question: does input reach the desktop
//! this process reads from, which a UAC prompt or another secure desktop
//! changes too; and its answer depends on the caller's window station (FR-34
//! P3b, the WTS probe's doc in `win`). The callers whose question includes a
//! secure desktop read both, through [`console_lock_or_secure_desktop`], and
//! the capture path's monitor carries both ([`Observed`]). Every raw probe is
//! private to this module, and a test
//! (`no_code_outside_lock_state_reads_a_raw_probe`) fails when code anywhere
//! else in the crate names one. The kill switch `lock_from_session`
//! ([`adopt_from_session`]) gives each caller back the reading it had before.
//!
//! **FR-164 P2a — one read in flight per kind.** Each kind of lock read (one
//! per [`Caller`]) has one read in flight in the process at most, across
//! sessions ([`Slot`]): a read that finds one joins it and takes its answer
//! within its own bound. A kind's reads run one at a time on its reader, one
//! thread (`lock-read`) reused from read to read, which ends once its kind
//! has read nothing for [`IDLE`]: a healthy kind holds one thread, and an
//! idle kind none. A read in flight past [`STALE`] takes no more joiners: it
//! keeps its reader, and the next read starts a new one. At most [`STALE_CAP`]
//! such reads stay in flight per kind, so a WTS that never answers holds
//! `1 + STALE_CAP` busy threads per kind. A read whose reader cannot start
//! runs as before P2a. The kill switch `lock_one_flight`
//! ([`adopt_one_flight`]) gives back the reads as they were before P2a: a read
//! asked on a thread runs on that thread, as long as it takes, and the
//! monitor's, `auto`'s and consent's run on the blocking pool, never joined,
//! and are waited for their bound.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, PoisonError};
use std::time::Duration;

/// Observable state of the user's interactive desktop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockState {
    /// Input desktop is `winsta0\Default` and we have access to it.
    /// Capture works, input injection works, normal operation.
    Unlocked,
    /// Input desktop is `winsta0\Winlogon` (or otherwise inaccessible
    /// to the user-context worker). Capture frames will be black or
    /// stale; input injection silently fails. The encoder should
    /// paint the "Host is locked" overlay until this flips back.
    Locked,
}

/// How often the lock-state poll loop wakes up. Tuned for "one half-
/// second of stale frames at worst is acceptable" against "we don't
/// burn a CPU core polling forever." Locked here so the encoder
/// pump and tests use the same value.
pub const POLL_INTERVAL: Duration = Duration::from_millis(500);

/// FR-164 — how long a caller waits for a lock reading: every caller (P2a),
/// the monitor's first read and `lock_on_end`'s `auto` reading among them,
/// which a session's start awaits in the signalling loop. A caller past it
/// reads what it reads when nothing answered, and the read finishes on its
/// kind's reader; a poll past it WARNs, once per run of slow reads, and waits
/// on, to the read's ceiling ([`STALE`]). Under P2a's kill switch
/// ([`one_flight`]) a read asked on a thread, and a poll's, are waited for as
/// long as they take, as before P2a.
pub(crate) const READ_BOUND: Duration = Duration::from_secs(5);

/// FR-164 — after a read whose probe panicked, the monitor's next read waits
/// this long, so a probe that keeps panicking does not panic at every poll.
/// The row stays a failed probe's meanwhile.
const AFTER_A_PANIC: Duration = Duration::from_secs(30);

/// FR-164 — how the monitor paces its reads.
#[derive(Debug, Clone, Copy)]
struct Pace {
    /// From one read to the next.
    every: Duration,
    /// How long a read may take ([`READ_BOUND`]).
    bound: Duration,
    /// From a read whose probe panicked to the next ([`AFTER_A_PANIC`]).
    after_a_panic: Duration,
    /// How its reads share one read in flight (FR-164 P2a).
    sharing: Sharing,
    /// FR-164 P2a — its reads are a constant, read on the monitor's own task,
    /// with no read in flight and no thread: off Windows, where the monitor
    /// reads nothing (`nothing_observed`).
    inline: bool,
}

/// The monitor's pace on a device.
const PACE: Pace = Pace {
    every: POLL_INTERVAL,
    bound: READ_BOUND,
    after_a_panic: AFTER_A_PANIC,
    sharing: SHARING,
    inline: !cfg!(target_os = "windows"),
};

/// Pure: classify the result of an `OpenInputDesktop`-equivalent
/// probe into a `LockState`. Splitting this out from the polling
/// loop keeps the FFI surface a thin wrapper and the decision logic
/// (which has all the gotchas around desktop names) trivially
/// testable.
///
/// Inputs:
///   - `access_ok`: true when the OS handed us back a desktop
///     handle, false when the call returned ACCESS_DENIED or any
///     other failure. Behaviour treats *any* failure as Locked
///     because the most common cause of failure on a healthy host
///     is the desktop transition; spurious failures (resource
///     exhaustion etc.) are rare and falsely-locked is a softer
///     failure than falsely-unlocked.
///   - `desktop_name`: when access succeeded, the name returned
///     (e.g. `"Default"`). Empty string when access failed.
///
/// Private (FR-164): it answers for the input desktop's probe, which only
/// this module reads, so the compiler holds every path to it.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn classify(access_ok: bool, desktop_name: &str) -> LockState {
    if !access_ok {
        return LockState::Locked;
    }
    // Desktop name comparison is case-sensitive per Win32 docs.
    // `winsta0\Default` is the canonical interactive desktop name
    // every user session has at logon. Anything else (Winlogon,
    // Citrix__1, etc.) is treated as "not visible from here" =
    // Locked, because the user-context capture/input plumbing only
    // works against Default.
    if desktop_name == "Default" {
        LockState::Unlocked
    } else {
        LockState::Locked
    }
}

/// Pure: classify a WTS `SessionFlags` value (from
/// `WTSINFOEX_LEVEL1_W`) into a `LockState`. Split out from the FFI so
/// the decision logic is trivially testable.
///
/// Modern Windows (8 / Server 2012 and later) reports
/// `WTS_SESSIONSTATE_LOCK = 0` and `WTS_SESSIONSTATE_UNLOCK = 1`.
/// `WTS_SESSIONSTATE_UNKNOWN` (-1) and any unexpected value return
/// `None` so the caller can fall back to another probe rather than
/// guessing — this probe is advisory, and a false "locked" is worse
/// than deferring to the desktop probe.
///
/// ⚠️ On **Windows 7 / Server 2008 R2** the LOCK/UNLOCK meanings are
/// REVERSED (a documented Microsoft defect). The fleet is Win10/11; if
/// that ever changes, gate this on the OS build before trusting it.
///
/// Private (FR-164), as [`classify`] is: only this module's WTS probe reads
/// the flags.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn classify_session_flags(flags: i32) -> Option<LockState> {
    match flags {
        0 => Some(LockState::Locked),   // WTS_SESSIONSTATE_LOCK
        1 => Some(LockState::Unlocked), // WTS_SESSIONSTATE_UNLOCK
        _ => None,                      // WTS_SESSIONSTATE_UNKNOWN (-1) / unexpected
    }
}

// ── FR-164: one lock state ──────────────────────────────────────────────────

/// FR-164 — which reading answered "is the console locked".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockSource {
    /// The lock state of the session this device shows, as Windows reports it
    /// for that session (WTS: `WTSSessionInfoEx`'s session flags).
    Wts,
    /// The input desktop's name: read only when the session's own state
    /// cannot answer, or under the kill switch ([`adopt_from_session`]).
    Desktop,
    /// Off Windows, the session's lock hint: a Mac's session dictionary
    /// (FR-97 P2d-1), or logind's `LockedHint` as presence reads it on Linux.
    Hint,
}

impl LockSource {
    /// The word a decision line carries: `source=wts`, `source=desktop`,
    /// `source=hint`.
    pub fn word(self) -> &'static str {
        match self {
            Self::Wts => "wts",
            Self::Desktop => "desktop",
            Self::Hint => "hint",
        }
    }
}

/// What the session's own lock state said: the session this device shows
/// ([`session_to_ask`]), or the console session where a caller's reading
/// before FR-164 asked that one ([`Asked`]).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Session {
    /// The session's own state.
    Is(LockState),
    /// No session is attached to the console.
    NoConsole,
    /// The state could not be read: the query failed, or it is unknown, or
    /// this process's own session could not be read.
    Unread,
}

/// FR-164 — the answer to "is the console locked", with the reading that
/// gave it. Holds no state when nothing could answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ConsoleLock {
    answer: Option<(LockState, LockSource)>,
    /// What the session's own state said; `None` when it was not asked.
    session: Option<Session>,
    /// The session's own state could not answer, so the input desktop's
    /// name was asked in its place.
    fell_back: bool,
}

impl ConsoleLock {
    /// Nothing was read.
    pub const UNREAD: ConsoleLock = ConsoleLock {
        answer: None,
        session: None,
        fell_back: false,
    };

    /// FR-164 P2a — no read answered within the caller's bound, or its probe
    /// did not return: nothing could answer (D3, `source=none`), so
    /// [`Self::neither`] holds.
    pub(crate) const NOTHING: ConsoleLock = ConsoleLock {
        answer: None,
        session: Some(Session::Unread),
        fell_back: true,
    };

    /// The console's state, or `None` when nothing could answer.
    pub fn state(self) -> Option<LockState> {
        self.answer.map(|(s, _)| s)
    }

    /// The reading that answered, or `None` when nothing could.
    pub fn source(self) -> Option<LockSource> {
        self.answer.map(|(_, src)| src)
    }

    /// The console is known to be locked.
    pub fn is_locked(self) -> bool {
        self.state() == Some(LockState::Locked)
    }

    /// FR-164 D3 — neither source could answer: the session's own state
    /// could not be read, and the input desktop's name could not answer in
    /// its place (this process is not on the interactive window station, or
    /// the probe failed).
    pub fn neither(self) -> bool {
        self.answer.is_none() && self.fell_back
    }

    /// WTS says no session is attached to the console.
    pub fn no_console_session(self) -> bool {
        self.session == Some(Session::NoConsole)
    }

    /// The state's word for a decision line: `locked`, `unlocked`, or
    /// `unknown` when nothing answered.
    pub fn state_word(self) -> &'static str {
        match self.state() {
            Some(LockState::Locked) => "locked",
            Some(LockState::Unlocked) => "unlocked",
            None => "unknown",
        }
    }

    /// The source's word for a decision line, `none` when nothing answered.
    pub fn source_word(self) -> &'static str {
        self.source().map_or("none", LockSource::word)
    }
}

/// FR-164 — who asks "is the console locked". Each caller names what it read
/// before FR-164, which the kill switch gives back ([`adopt_from_session`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    /// `lock_on_end`'s `auto` rule, at a session's start (FR-99).
    LockOnEnd,
    /// Keep busy's gate (FR-92).
    KeepBusy,
    /// Presence's sampler, which display match reads (FR-108).
    Presence,
    /// The capture path's monitor ([`spawn_monitor`], M3's Z-path).
    Monitor,
    /// The consent prompt's notice to the controller (FR-34).
    Consent,
    /// The cross-adapter proof's trigger (FR-135 R17).
    GpuCross,
}

/// How the lock question is read: FR-164's reading, or one a caller had
/// before it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Reading {
    /// FR-164: the session's own state, then the input desktop's name where
    /// that can answer.
    SessionFirst,
    /// The consent notice's before FR-164 (FR-34 P3b): the session's own
    /// state, then the input desktop's name as it always answered.
    SessionThenName,
    /// The cross-adapter trigger's before FR-164: the session's own state
    /// alone.
    SessionOnly,
    /// The input desktop's name alone, as it always answered.
    DesktopName,
}

impl Caller {
    /// What this caller read before FR-164.
    fn before(self) -> Reading {
        match self {
            Self::LockOnEnd | Self::KeepBusy | Self::Presence | Self::Monitor => {
                Reading::DesktopName
            }
            Self::Consent => Reading::SessionThenName,
            Self::GpuCross => Reading::SessionOnly,
        }
    }

    /// What this caller reads now, with the kill switch as it stands.
    fn reading(self) -> Reading {
        reading_for(self, from_session())
    }

    /// FR-164 P2a — this caller's kind of read: a joiner takes the answer of
    /// the read in flight, so a kind holds the callers that read the same
    /// thing, and the kill switch gives each caller its own reading.
    fn kind(self) -> usize {
        match self {
            Self::LockOnEnd => 0,
            Self::KeepBusy => 1,
            Self::Presence => 2,
            Self::Monitor => 3,
            Self::Consent => 4,
            Self::GpuCross => 5,
        }
    }
}

/// FR-164 P2a — the kinds of lock read: one per [`Caller`].
const KINDS: usize = 6;

/// Pure: FR-164's reading while the switch is on, else the caller's own.
fn reading_for(caller: Caller, from_session: bool) -> Reading {
    if from_session {
        Reading::SessionFirst
    } else {
        caller.before()
    }
}

/// FR-164 — which session's own lock state a reading asks WTS about.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Asked {
    /// The session this device shows ([`session_to_ask`]).
    Screen,
    /// The console session: what the consent notice and the cross-adapter
    /// trigger asked before FR-164, which the kill switch gives back.
    Console,
}

impl Reading {
    /// The session this reading asks WTS about; `None` for the input
    /// desktop's name alone, which asks none.
    fn asks(self) -> Option<Asked> {
        match self {
            Reading::SessionFirst => Some(Asked::Screen),
            Reading::SessionThenName | Reading::SessionOnly => Some(Asked::Console),
            Reading::DesktopName => None,
        }
    }
}

/// What WTS is asked about, once the sessions are read.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToAsk {
    /// This session's own lock state.
    Session(u32),
    /// This process's own session could not be read: the state reads as
    /// unread, and the input desktop's name answers where D3 lets it.
    Unread,
    /// No session is attached to the console (for a process in session 0).
    NoConsole,
}

/// Pure: the session WTS is asked about, from this process's own session and
/// the console's. `Screen` is the session this device shows, by the daemon's
/// one definition (`localapi::screen_session`): its own session when that is
/// not session 0 (a worker, or a per-user install, over Remote Desktop too,
/// where the console holds someone else's session), else the console's (the
/// service in session 0). `Console` is the console session.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn session_to_ask(asked: Asked, own: Option<u32>, console: Option<u32>) -> ToAsk {
    match asked {
        Asked::Screen => match tunnel_core::localapi::screen_session(own, console) {
            Some(session) => ToAsk::Session(session),
            None if own.is_none() => ToAsk::Unread,
            None => ToAsk::NoConsole,
        },
        Asked::Console => console.map_or(ToAsk::NoConsole, ToAsk::Session),
    }
}

/// FR-164's kill switch (`lock_from_session`): on, the default, every caller
/// reads the session's own state first; off, each reads what it read before
/// ([`Caller`]). Set only by [`adopt_from_session`].
static FROM_SESSION: AtomicBool = AtomicBool::new(true);

/// The kill switch: `true` while the session's own state answers first.
pub fn from_session() -> bool {
    FROM_SESSION.load(Ordering::Relaxed)
}

/// Pure: the kill switch as this process resolves it, in one place:
/// `ROOMLERD_LOCK_FROM_SESSION` when set (`0`, `false`, `no` or `off`
/// switch it off), else the device's `lock_from_session`, else on.
pub fn from_session_setting(env: Option<&str>, device: Option<bool>) -> bool {
    match env {
        Some(v) => tunnel_core::env::flag_value(Some(v), true),
        None => device.unwrap_or(true),
    }
}

/// Seed the kill switch at start, and re-seed it after every local
/// `ConfigSet`, from this process's environment and the device's
/// `lock_from_session` ([`from_session_setting`]). The variable is read
/// directly: it is not on the config bridge, whose values are read once at
/// start, so a set made since would read stale. A change is logged.
pub fn adopt_from_session(device: Option<bool>) {
    let env = tunnel_core::env::node_env("LOCK_FROM_SESSION");
    let on = from_session_setting(env.as_deref(), device);
    if FROM_SESSION.swap(on, Ordering::Relaxed) != on {
        tracing::info!(
            lock_from_session = on,
            from_env = env.is_some(),
            "lock_state: the console's lock is read {}",
            if on {
                "from the session's own state first"
            } else {
                "as each part read it before FR-164 (the kill switch)"
            }
        );
    }
}

/// FR-164 P2a's kill switch (`lock_one_flight`): on, the default, each kind of
/// lock read shares one read in flight ([`Slot`]) on its reader; off, every
/// read is a read of its own, never joined, as before P2a, and no reader
/// starts. A read asked on a thread then runs on that thread, as long as it
/// takes ([`read_here`]); the monitor's, `auto`'s and consent's run on the
/// blocking pool, and their callers wait their bound (the monitor's poll
/// waits on for its read, as long as it takes). Set only by
/// [`adopt_one_flight`].
static ONE_FLIGHT: AtomicBool = AtomicBool::new(true);

/// P2a's kill switch: `true` while each kind shares one read in flight.
pub fn one_flight() -> bool {
    ONE_FLIGHT.load(Ordering::Relaxed)
}

/// Pure: P2a's kill switch as this process resolves it, in one place:
/// `ROOMLERD_LOCK_ONE_FLIGHT` when set (`0`, `false`, `no` or `off` switch it
/// off), else the device's `lock_one_flight`, else on.
pub fn one_flight_setting(env: Option<&str>, device: Option<bool>) -> bool {
    match env {
        Some(v) => tunnel_core::env::flag_value(Some(v), true),
        None => device.unwrap_or(true),
    }
}

/// Seed P2a's kill switch at start, and re-seed it after a local `ConfigSet`
/// of the key, from this process's environment and the device's
/// `lock_one_flight` ([`one_flight_setting`]), read as [`adopt_from_session`]
/// reads its own. A change is logged, so a daemon that starts with the switch
/// off says so once.
pub fn adopt_one_flight(device: Option<bool>) {
    let env = tunnel_core::env::node_env("LOCK_ONE_FLIGHT");
    let on = one_flight_setting(env.as_deref(), device);
    if ONE_FLIGHT.swap(on, Ordering::Relaxed) != on {
        tracing::info!(
            lock_one_flight = on,
            from_env = env.is_some(),
            "lock_state: {}",
            if on {
                "each kind of lock reading shares one reading in flight"
            } else {
                "every lock reading is a reading of its own, as before P2a (the kill switch)"
            }
        );
    }
}

/// Where the session's own state comes from on this OS: WTS on Windows, the
/// lock hint on a Mac.
const SESSION_SOURCE: LockSource = if cfg!(target_os = "windows") {
    LockSource::Wts
} else {
    LockSource::Hint
};

/// What the input desktop's name says to the lock question, from one read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct NameSays {
    /// As FR-164's fallback (D3): `None` where it cannot answer.
    fallback: Option<LockState>,
    /// As every caller read it before FR-164: always an answer.
    before: LockState,
}

/// Pure: the lock question's precedence over stand-ins. `session` is the
/// session's own state, asked about the session the reading names
/// ([`Reading::asks`]); `name` is the input desktop's name, read only when
/// the reading needs it.
fn answer(
    reading: Reading,
    session_source: LockSource,
    session: impl FnOnce(Asked) -> Session,
    name: impl FnOnce() -> NameSays,
) -> ConsoleLock {
    let Some(asked) = reading.asks() else {
        return ConsoleLock {
            answer: Some((name().before, LockSource::Desktop)),
            session: None,
            fell_back: false,
        };
    };
    let said = session(asked);
    if let Session::Is(state) = said {
        return ConsoleLock {
            answer: Some((state, session_source)),
            session: Some(said),
            fell_back: false,
        };
    }
    let by_name = match reading {
        Reading::SessionFirst => name().fallback,
        Reading::SessionThenName => Some(name().before),
        Reading::SessionOnly | Reading::DesktopName => {
            return ConsoleLock {
                answer: None,
                session: Some(said),
                fell_back: false,
            };
        }
    };
    ConsoleLock {
        answer: by_name.map(|s| (s, LockSource::Desktop)),
        session: Some(said),
        fell_back: true,
    }
}

/// FR-164 — THE answer to "is the console locked", for every caller: the
/// lock state of the session this device shows first (WTS on Windows, the
/// lock hint on a Mac), and the input desktop's name only when that cannot
/// answer. Off
/// Windows the input desktop's name never answers (there is no secure
/// desktop to name), and on Linux nothing here does: its callers read
/// logind's hint themselves.
///
/// FR-164 P2a — on this thread, waiting [`READ_BOUND`] at most for its kind's
/// one read in flight ([`read_here`]); past it, when that read's probe
/// panicked, or when none starts (its kind at its cap), nothing answered
/// ([`ConsoleLock::NOTHING`]). Under P2a's kill switch the read runs on this
/// thread, as before P2a.
pub fn console_lock(caller: Caller) -> ConsoleLock {
    let read = move || read_console(caller);
    match read_here(
        &CONSOLE[caller.kind()],
        SHARING,
        caller,
        READ_BOUND,
        Warns::Once,
        read,
    ) {
        Came::Answer(lock) => lock,
        Came::Panicked | Came::Late | Came::Capped => ConsoleLock::NOTHING,
    }
}

/// FR-164 P2a — [`console_lock`] for an async caller (consent's notice): it
/// holds no thread while it waits, [`READ_BOUND`] at most.
pub(crate) async fn console_lock_soon(caller: Caller) -> Came<ConsoleLock> {
    let read = move || read_console(caller);
    read_soon(
        &CONSOLE[caller.kind()],
        SHARING,
        caller,
        READ_BOUND,
        Warns::Once,
        read,
    )
    .await
}

/// One read of the lock question, on whichever thread its read runs
/// ([`read_here`]).
fn read_console(caller: Caller) -> ConsoleLock {
    answer(
        caller.reading(),
        SESSION_SOURCE,
        session_lock_probe,
        name_says_now,
    )
}

/// One read of the input desktop's name, as a lock reading.
fn name_says_now() -> NameSays {
    #[cfg(target_os = "windows")]
    {
        win::input_desktop_probe().says(win::on_interactive_station)
    }
    #[cfg(not(target_os = "windows"))]
    {
        NameSays {
            fallback: None,
            before: LockState::Unlocked,
        }
    }
}

/// What one read of the input desktop gave. The FFI is in `win`; the rest is
/// pure, so its cells run on every OS.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
enum Desktop {
    /// It opened, and this is its name.
    Named(String),
    /// `OpenInputDesktop` refused this process: a desktop it may not open.
    AccessDenied,
    /// `OpenInputDesktop` failed for another reason.
    ProbeError,
    /// It opened, but its name could not be read.
    NameUnread,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl Desktop {
    /// The desktop question, as the monitor always read it: `Unlocked` only
    /// when input is on `Default` ([`classify`]). An unread name reads as
    /// `Default`, so input goes through to whatever desktop is active.
    fn state(&self) -> LockState {
        match self {
            Desktop::Named(name) => classify(true, name),
            Desktop::AccessDenied | Desktop::ProbeError => classify(false, ""),
            Desktop::NameUnread => classify(true, "Default"),
        }
    }

    /// The name a line names: the desktop's own, or what stands for it.
    fn name(&self) -> &str {
        match self {
            Desktop::Named(name) => name,
            Desktop::AccessDenied => "<access-denied>",
            Desktop::ProbeError => "<probe-error>",
            Desktop::NameUnread => "Default",
        }
    }

    /// As a lock reading. FR-164 D3: as the fallback it cannot answer from a
    /// process that is not on the interactive window station, where the read
    /// finds that station's own `Default` whatever the console shows (FR-34
    /// P3b), nor after a failed probe. A refusal still reads `Locked`.
    fn says(&self, on_interactive_station: impl FnOnce() -> bool) -> NameSays {
        let before = self.state();
        let answers = !matches!(self, Desktop::ProbeError) && on_interactive_station();
        NameSays {
            fallback: answers.then_some(before),
            before,
        }
    }
}

/// FR-164 — the answer of [`console_lock_or_secure_desktop`]: the lock
/// question, and the desktop question where it was asked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LockedOrSecure {
    /// The lock question's answer ([`console_lock`]'s).
    pub lock: ConsoleLock,
    /// The console reads unlocked, and input is on a desktop this process
    /// cannot reach: a UAC prompt, Ctrl+Alt+Del, another secure desktop.
    pub secure_desktop: bool,
}

impl LockedOrSecure {
    /// Nothing was read: a decision that did not need it.
    pub const UNREAD: LockedOrSecure = LockedOrSecure {
        lock: ConsoleLock::UNREAD,
        secure_desktop: false,
    };

    /// FR-164 P2a — nothing answered within the caller's bound
    /// ([`ConsoleLock::NOTHING`]).
    pub(crate) const NOTHING: LockedOrSecure = LockedOrSecure {
        lock: ConsoleLock::NOTHING,
        secure_desktop: false,
    };

    /// Off Windows: the session's lock hint (logind's on Linux, a Mac's
    /// session dictionary), as presence and `lock_on_end` read it there.
    pub fn hint(locked: bool) -> LockedOrSecure {
        let state = if locked {
            LockState::Locked
        } else {
            LockState::Unlocked
        };
        LockedOrSecure {
            lock: ConsoleLock {
                answer: Some((state, LockSource::Hint)),
                session: Some(Session::Is(state)),
                fell_back: false,
            },
            secure_desktop: false,
        }
    }

    /// `Some(true)`: locked, or input on a secure desktop. `Some(false)`:
    /// neither. `None`: the lock question had no answer (FR-164 D3; each
    /// caller says what it does then).
    pub fn held(self) -> Option<bool> {
        match self.lock.state() {
            Some(LockState::Locked) => Some(true),
            Some(LockState::Unlocked) => Some(self.secure_desktop),
            None => None,
        }
    }

    /// The reading's word for a decision line: `locked`, `secure_desktop`
    /// (the console reads unlocked and input is on another desktop),
    /// `unlocked`, or `unknown`.
    pub fn state_word(self) -> &'static str {
        if self.secure_desktop {
            "secure_desktop"
        } else {
            self.lock.state_word()
        }
    }

    /// What decided, for a decision line: `desktop` when the desktop
    /// question held it, else the lock's own source.
    pub fn source_word(self) -> &'static str {
        if self.secure_desktop {
            LockSource::Desktop.word()
        } else {
            self.lock.source_word()
        }
    }
}

/// Pure: the lock, and the desktop question only when the console reads
/// unlocked from the session's own state (an unlocked answer from the input
/// desktop's name already says that input is on `Default`).
fn locked_or_secure(lock: ConsoleLock, input_on_default: impl FnOnce() -> bool) -> LockedOrSecure {
    let asks =
        lock.state() == Some(LockState::Unlocked) && lock.source() != Some(LockSource::Desktop);
    LockedOrSecure {
        lock,
        secure_desktop: asks && !input_on_default(),
    }
}

/// FR-164 — "is the console locked, or is input on a desktop this process
/// cannot reach", for the callers that must act on neither: keep busy, which
/// never drives a secure desktop; presence, which display match reads and
/// which cannot switch one; and `lock_on_end`'s `auto`, which counts a
/// session that began on one. The lock is [`console_lock`]'s; the input
/// desktop is read at most once, for both questions.
///
/// FR-164 P2a — waited for as [`console_lock`] is; past [`READ_BOUND`], when
/// the read's probe panicked, or when none starts (its kind at its cap),
/// nothing answered ([`LockedOrSecure::NOTHING`]).
pub fn console_lock_or_secure_desktop(caller: Caller) -> LockedOrSecure {
    let read = move || read_locked_or_secure(caller);
    match read_here(
        &LOCKED_OR_SECURE[caller.kind()],
        SHARING,
        caller,
        READ_BOUND,
        Warns::Once,
        read,
    ) {
        Came::Answer(read) => read,
        Came::Panicked | Came::Late | Came::Capped => LockedOrSecure::NOTHING,
    }
}

/// FR-164 P2a — [`console_lock_or_secure_desktop`] for `lock_on_end`'s `auto`
/// at a session's start, which the signalling loop awaits: it holds no thread
/// while it waits, [`READ_BOUND`] at most, and says in its own words when
/// nothing answered.
#[cfg(target_os = "windows")]
pub(crate) async fn locked_or_secure_soon(caller: Caller) -> Came<LockedOrSecure> {
    let read = move || read_locked_or_secure(caller);
    read_soon(
        &LOCKED_OR_SECURE[caller.kind()],
        SHARING,
        caller,
        READ_BOUND,
        Warns::Caller,
        read,
    )
    .await
}

/// One read of both questions, on whichever thread its read runs
/// ([`read_here`]).
fn read_locked_or_secure(caller: Caller) -> LockedOrSecure {
    #[cfg(target_os = "windows")]
    {
        let read = std::cell::OnceCell::new();
        let desktop = || read.get_or_init(win::input_desktop_probe);
        let lock = answer(
            caller.reading(),
            SESSION_SOURCE,
            win::session_lock_probe,
            || desktop().says(win::on_interactive_station),
        );
        locked_or_secure(lock, || desktop().state() == LockState::Unlocked)
    }
    #[cfg(not(target_os = "windows"))]
    {
        locked_or_secure(read_console(caller), || true)
    }
}

/// FR-164 — what the capture path's monitor read at one poll (D1): the
/// desktop question, as it always read it, and the lock question. Each of
/// its consumers reads the row its own question needs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observed {
    /// The desktop question: `Locked` when input is not on `Default` as this
    /// process reads it, or the probe failed.
    pub desktop: LockState,
    /// The lock question ([`console_lock`]'s answer).
    pub console: ConsoleLock,
    /// This worker is the SystemContext arm.
    system: bool,
}

impl Observed {
    /// The overlay and the input hold: a User worker holds while the console
    /// is locked or input is not on its desktop, a failed probe included. The
    /// SystemContext arm never holds: its capture and its input follow the
    /// input desktop, so the person at the viewer can unlock.
    pub fn holds(self) -> bool {
        !self.system && (self.console.is_locked() || self.desktop_locked())
    }

    /// `rc:host_locked`, the viewer's chip: what holds a User worker; under
    /// SystemContext the lock question alone (a UAC prompt is not a lock, and
    /// the viewer sees the prompt itself).
    pub fn chip(self) -> bool {
        if self.system {
            self.console.is_locked()
        } else {
            self.holds()
        }
    }

    /// The lock question alone (the SystemContext arm's chip).
    pub fn console_locked(self) -> bool {
        self.console.is_locked()
    }

    /// The desktop question, as a bool.
    pub fn desktop_locked(self) -> bool {
        self.desktop == LockState::Locked
    }

    /// The two readings as the keyframe edge compares them: the desktop
    /// question, the console's lock.
    pub fn readings(self) -> [bool; 2] {
        [self.desktop_locked(), self.console_locked()]
    }

    /// A keyframe edge: either reading moved since `before`, in both arms.
    pub fn keyframe_edge(self, before: Observed) -> bool {
        self.readings() != before.readings()
    }

    /// What presence reads, from this poll: the console locked, or input not
    /// on this worker's desktop. A lock nothing could read counts as locked,
    /// as presence decides it.
    pub fn presence_holds(self) -> bool {
        locked_or_secure(self.console, || self.desktop == LockState::Unlocked)
            .held()
            .unwrap_or(true)
    }

    /// Display match decides a request it refused as `locked` again at the
    /// falling edge of what presence reads, in both arms: the request waits
    /// on the question that refused it, never on another one.
    pub fn presence_released_since(self, before: Observed) -> bool {
        before.presence_holds() && !self.presence_holds()
    }

    /// What holds it, for the input line: the lock's source while the console
    /// is locked, else `desktop`.
    pub fn hold_source(self) -> &'static str {
        if self.console.is_locked() {
            self.console.source_word()
        } else {
            LockSource::Desktop.word()
        }
    }
}

/// This worker is the SystemContext arm (SYSTEM in the console session), read
/// as `peer.rs` reads it.
fn system_arm() -> bool {
    #[cfg(all(feature = "system-context", target_os = "windows"))]
    {
        matches!(
            crate::system_context::worker_role::probe_self(),
            Ok(crate::system_context::worker_role::WorkerRole::SystemContext)
        )
    }
    #[cfg(not(all(feature = "system-context", target_os = "windows")))]
    {
        false
    }
}

/// One poll of the monitor: both questions from one read of the input
/// desktop, and the name that read reported.
fn observe(system: bool) -> (Observed, String) {
    #[cfg(target_os = "windows")]
    {
        observed_from(
            system,
            &win::input_desktop_probe(),
            win::session_lock_probe,
            win::on_interactive_station,
        )
    }
    #[cfg(not(target_os = "windows"))]
    {
        nothing_observed(system)
    }
}

/// Pure: one poll's row from one read of the input desktop (`read`) and the
/// session's own state (`session`, asked after the desktop, as the probes
/// always ran), with the name the read reported.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn observed_from(
    system: bool,
    read: &Desktop,
    session: impl FnOnce(Asked) -> Session,
    on_interactive_station: impl FnOnce() -> bool,
) -> (Observed, String) {
    let console = answer(Caller::Monitor.reading(), SESSION_SOURCE, session, || {
        read.says(on_interactive_station)
    });
    let seen = Observed {
        desktop: read.state(),
        console,
        system,
    };
    (seen, read.name().to_string())
}

/// FR-164 — what a poll reads when its read did not return (its probe
/// panicked): D1's row for a failed probe of the input desktop, with nothing
/// read of the session, so a User worker holds, as on a probe error, and the
/// SystemContext arm holds nothing. Off Windows the monitor reads nothing.
fn failed_read(system: bool) -> (Observed, String) {
    #[cfg(target_os = "windows")]
    {
        observed_from(system, &Desktop::ProbeError, |_| Session::Unread, || false)
    }
    #[cfg(not(target_os = "windows"))]
    {
        nothing_observed(system)
    }
}

/// Off Windows the monitor reads nothing: no secure desktop hides the screen,
/// and a Mac's lock hint must never paint the overlay or hold input there.
#[cfg(not(target_os = "windows"))]
fn nothing_observed(system: bool) -> (Observed, String) {
    let seen = Observed {
        desktop: LockState::Unlocked,
        console: ConsoleLock::UNREAD,
        system,
    };
    (seen, "Default".to_string())
}

#[cfg(target_os = "windows")]
mod win {
    use super::{Asked, Desktop, Session, ToAsk, classify_session_flags, session_to_ask};
    use crate::win_service::desktop;

    /// One read of the input desktop from this process: the desktop
    /// question. [`Desktop::state`] is `Locked` when `OpenInputDesktop`
    /// denies access (the input desktop has transitioned to
    /// `winsta0\Winlogon`) OR when the returned desktop name isn't
    /// `"Default"`. Private to `lock_state` (FR-164): a caller asks
    /// [`super::console_lock`] or [`super::console_lock_or_secure_desktop`].
    ///
    /// **rc.24 M3 Change A** — reads the desktop name FROM THE
    /// INPUT-DESKTOP HANDLE we just opened (`d.raw()`), not from
    /// `current_thread_desktop_name()`. The prior implementation
    /// answered "what desktop is this tokio worker thread bound
    /// to?" — which depends on whichever tokio worker the
    /// `spawn_monitor` task happened to land on, NOT on the
    /// actual input-desktop state. Under the SystemContext worker,
    /// tokio threads have heterogeneous desktop bindings (the
    /// SystemContext input thread explicitly sets its own to
    /// `Default`; other tokio workers inherit whatever the process
    /// started with, which may not be `Default` after a session
    /// hand-off). A probe landing on the wrong thread → reads
    /// non-"Default" → classifies as `Locked` → input gets
    /// suppressed by `attach_input_handler` even though the real
    /// input desktop IS `Default` and the operator's clicks
    /// should go through to admin pwsh / elevated apps.
    ///
    /// Field repro on the field-test host between rc.7 (verified working) and
    /// rc.21: mouse stopped responding when the operator hovered
    /// an elevated pwsh window. See
    /// `docs/remote-control.md (§19 appendix)` for the
    /// bisect plan + alternatives (Change B = bind every tokio
    /// worker; Change C = refine suppression policy under
    /// SystemContext) if this fix alone proves insufficient.
    ///
    /// rc.25 — the read carries the name the OS reported, so the monitor's
    /// lines can name it. Diagnostic value: when the field reports "admin
    /// pwsh input doesn't work", the log shows whether the probe
    /// is seeing "Default" (Change A is fine, look elsewhere) or
    /// some other name (the probe IS the bug; identify why the
    /// input desktop transitioned).
    pub(super) fn input_desktop_probe() -> Desktop {
        match desktop::open_input_desktop() {
            Ok(Some(d)) => {
                // Read the desktop NAME from the handle we have,
                // not from the calling thread. `desktop_name_of`
                // calls `GetUserObjectInformationW(h, UOI_NAME,...)`
                // which queries the OS for the actual desktop
                // identity behind the handle. (RustDesk's
                // `inputDesktopSelected` uses the same pattern —
                // see docs/remote-control.md (§19 appendix).)
                match desktop::desktop_name_of(d.raw()) {
                    Ok(name) => Desktop::Named(name),
                    // Fallback: if reading the name from the
                    // handle fails (very rare — typically a
                    // permission glitch on a custom Citrix
                    // desktop), assume Default and let input
                    // through. False-unlocked is the safer side:
                    // input goes through to whatever desktop IS
                    // active. A truly-locked input desktop would
                    // have failed `open_input_desktop` first.
                    Err(e) => {
                        tracing::trace!(error = %e, "lock_state: desktop_name_of failed; defaulting to Unlocked");
                        Desktop::NameUnread
                    }
                }
            }
            Ok(None) => Desktop::AccessDenied,
            Err(e) => {
                // Unexpected — log once at trace level so the field
                // can spot it, but treat as Locked to be safe.
                tracing::trace!(error = %e, "lock_state: OpenInputDesktop probe failed unexpectedly");
                Desktop::ProbeError
            }
        }
    }

    /// FR-164 D3 — this process sits on the interactive window station
    /// (`WinSta0`), whose input desktop is the console's. Read each time:
    /// the SystemContext worker attaches `WinSta0` mid-life.
    pub(super) fn on_interactive_station() -> bool {
        use windows_sys::Win32::System::StationsAndDesktops::GetProcessWindowStation;
        // SAFETY: no arguments. The handle is the process's own station and
        // is never closed here.
        let station = unsafe { GetProcessWindowStation() };
        // `UOI_NAME` reads a window station's name as it reads a desktop's.
        !station.is_null()
            && desktop::desktop_name_of(station)
                .is_ok_and(|name| name.eq_ignore_ascii_case("WinSta0"))
    }

    /// A session's own lock state, via **WTS**, independent of the caller's
    /// window station: the session this device shows, or the console
    /// session for a reading that asked that one before FR-164
    /// ([`session_to_ask`]). [`Session::NoConsole`] when no session is
    /// attached to the console where one is needed; [`Session::Unread`] when
    /// this process's own session cannot be read, the query fails, or the OS
    /// reports `WTS_SESSIONSTATE_UNKNOWN`, so the caller can fall back.
    ///
    /// **FR-34 P3b — why this exists.** The input desktop's probe
    /// ([`input_desktop_probe`]) classifies via `OpenInputDesktop`, whose
    /// result is the input desktop of the
    /// **calling process's window station**. That is correct from the
    /// user-context capture worker / a session that has already run
    /// `attach_to_winsta0()`. But the CONSENT path runs on the SCM
    /// **service** window station (`Service-0x0-…`) — the daemon only
    /// switches to `WinSta0` per-session, when input is wired, *after*
    /// consent — and the service station has its OWN `Default` desktop,
    /// so `OpenInputDesktop` there classifies `Unlocked` no matter what
    /// the interactive session is doing. On a perMachine/SYSTEM host the
    /// old consent probe therefore could NEVER report Locked. WTS asks
    /// the OS about a session directly, from any station.
    /// FR-164 makes it the first reading of every caller, asked about the
    /// session this device shows: for a per-user install used over Remote
    /// Desktop that is its own session, not the one at the console.
    pub(super) fn session_lock_probe(asked: Asked) -> Session {
        use windows_sys::Win32::Foundation::HANDLE;
        use windows_sys::Win32::System::RemoteDesktop::{
            WTS_CURRENT_SERVER_HANDLE, WTSFreeMemory, WTSINFOEXW, WTSQuerySessionInformationW,
            WTSSessionInfoEx,
        };

        let session_id = match session_to_ask(
            asked,
            tunnel_core::localapi::own_session_id(),
            tunnel_core::localapi::console_session_id(),
        ) {
            ToAsk::Session(session) => session,
            ToAsk::Unread => return Session::Unread,
            ToAsk::NoConsole => return Session::NoConsole,
        };

        let mut buffer: *mut u16 = std::ptr::null_mut();
        let mut bytes: u32 = 0;
        // SAFETY: WTS_CURRENT_SERVER_HANDLE is the documented "this
        // server" sentinel; session_id is a u32; WTSSessionInfoEx is a
        // documented info class; `&mut buffer` / `&mut bytes` are stack
        // ptrs the API writes into. On success `buffer` is OS-allocated
        // and released via WTSFreeMemory below.
        let ok = unsafe {
            WTSQuerySessionInformationW(
                WTS_CURRENT_SERVER_HANDLE as HANDLE,
                session_id,
                WTSSessionInfoEx,
                &mut buffer,
                &mut bytes,
            )
        };
        if ok == 0 || buffer.is_null() {
            return Session::Unread;
        }

        // For WTSSessionInfoEx the buffer is a `WTSINFOEXW`, not a
        // string — guard the returned size before reading it as one.
        let result = if (bytes as usize) >= std::mem::size_of::<WTSINFOEXW>() {
            // SAFETY: verified size ≥ WTSINFOEXW and the info class is
            // WTSSessionInfoEx, so the buffer is a valid WTSINFOEXW.
            let info = unsafe { &*(buffer as *const WTSINFOEXW) };
            if info.Level == 1 {
                // SAFETY: Level == 1 selects the Level1 union member.
                let flags = unsafe { info.Data.WTSInfoExLevel1.SessionFlags };
                classify_session_flags(flags)
            } else {
                None
            }
        } else {
            None
        };

        // SAFETY: pair Free with the successful Query above.
        unsafe { WTSFreeMemory(buffer as *mut core::ffi::c_void) };
        result.map_or(Session::Unread, Session::Is)
    }
}

#[cfg(not(target_os = "windows"))]
mod nowin {
    use super::Session;

    /// The session's own lock state off Windows. No WTS session-lock concept
    /// here, and no secure desktop to hide a screen.
    ///
    /// FR-97 P2d-1 — except a Mac's GUI session, which can say: a consent
    /// panel is out of sight behind a locked screen, as Windows' is on the
    /// secure desktop, so the controller is told to unlock first. Nothing
    /// outside a GUI session (the root half) and with `ROOMLERD_LOCK_HINT=0`.
    /// Linux answers nothing here: its callers read logind themselves. A
    /// Mac's daemon reads its own session, whichever one a reading asks.
    pub(super) fn session_lock_probe(_asked: super::Asked) -> Session {
        #[cfg(target_os = "macos")]
        if super::lock_hint_enabled()
            && let Some(locked) = super::mac_locked_hint()
        {
            return Session::Is(if locked {
                super::LockState::Locked
            } else {
                super::LockState::Unlocked
            });
        }
        Session::Unread
    }
}

#[cfg(not(target_os = "windows"))]
use nowin::session_lock_probe;
#[cfg(target_os = "windows")]
use win::session_lock_probe;

/// FR-97 P3b — how often a session asks whether its screen is locked: on
/// Linux logind, one `loginctl` run; on a Mac (P2d-1) the session dictionary,
/// one call. A lock is a person stepping away, so a couple of seconds late is
/// fine.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const HINT_POLL: Duration = Duration::from_secs(2);

/// FR-97 P3b — Linux: logind's `LockedHint` for seat0's active session, the
/// screen a session sees. GNOME, KDE and light-locker set it; a locker that
/// does not (xscreensaver, i3lock) reads as unlocked, as `keep_busy` notes.
///
/// ⚠️ ADVISORY, and deliberately not a [`LockState`]. On Windows a lock moves
/// the input desktop where the worker can neither capture nor inject, so the
/// pump paints an overlay and suppresses input. A Linux lock screen is
/// captured like any other screen, and input reaches it: the person at the
/// viewer unlocks by typing. This feeds only the viewer's chip
/// (`rc:host_locked` with `input: "passes"`), never the overlay or the input
/// path. `ROOMLERD_LOCK_HINT=0` turns it off.
#[cfg(target_os = "linux")]
pub fn linux_locked_hint() -> bool {
    crate::lock_on_end::linux_active_session()
        .is_some_and(|id| crate::lock_on_end::linux_session_hint(&id, "LockedHint"))
}

/// FR-97 P2d-1 — a Mac: this session's screen is locked, or another user has
/// the console (`CGSSessionScreenIsLocked`, `kCGSSessionOnConsoleKey`, read as
/// keep busy reads them). `None` outside a GUI session: the root half has no
/// screen to ask about. Advisory, as on Linux; it never gates input.
#[cfg(target_os = "macos")]
pub fn mac_locked_hint() -> Option<bool> {
    #[cfg(feature = "enigo-input")]
    {
        crate::keep_busy::mac_screen_locked()
    }
    #[cfg(not(feature = "enigo-input"))]
    {
        None
    }
}

/// FR-97 P3b's kill switch for the lock hints (and P2d-1's on a Mac): on
/// unless `ROOMLERD_LOCK_HINT=0`.
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn lock_hint_enabled() -> bool {
    tunnel_core::env::node_env("LOCK_HINT").is_none_or(|v| v.trim() != "0")
}

/// The session's lock hint on this OS: logind's on Linux, the session
/// dictionary's on a Mac (unlocked when there is no session to ask).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub fn locked_hint() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux_locked_hint()
    }
    #[cfg(target_os = "macos")]
    {
        mac_locked_hint().unwrap_or(false)
    }
}

/// What the person at the viewer can do at this OS's lock screen, as the
/// `input` of `rc:host_locked`: a Linux lock screen takes input like any other
/// (`passes`); on a Mac it is not measured yet whether the lock screen's
/// password field takes injected keys, so the hint does not claim either way
/// (`unknown`).
#[cfg(any(target_os = "linux", target_os = "macos"))]
pub const LOCK_SCREEN_INPUT: &str = if cfg!(target_os = "linux") {
    "passes"
} else {
    "unknown"
};

/// Spawn a tokio task that polls the input desktop and the console's lock
/// every `POLL_INTERVAL` and emits transitions on the returned
/// `tokio::sync::watch::Receiver<Observed>`. The watch channel
/// is the right primitive here: late subscribers can read the
/// current value, and the pump only wakes when the value changes
/// (no busy loop on consumers).
///
/// FR-164 (D1) — each poll carries both questions ([`Observed`]): the overlay
/// and the input hold, the viewer's chip, display match's re-decision and the
/// keyframe edges each read the row they need. A transition is either reading
/// moving.
///
/// FR-164 — every read, the first one included, asks WTS, a call into the
/// session manager, which can answer slowly while sessions change (a
/// sign-in, a lock or an unlock, a user switch, a Remote Desktop connect),
/// so no runtime worker thread waits on it. FR-164 P2a — it is the monitor
/// kind's one read in flight ([`Slot`]), on the kind's reader: every
/// session's monitor that reads meanwhile joins it, and keeps its own arm
/// ([`as_arm`]). Under P2a's kill switch each read is its own, on the
/// blocking pool, as before P2a ([`spawn_read`]). Off Windows a read is a
/// constant, read on the monitor's own task ([`Pace::inline`]). A read that
/// does not return (its probe panicked) reads as a failed probe
/// ([`failed_read`]), and the monitor goes on, its next read
/// [`AFTER_A_PANIC`] later. The session's start awaits the first read
/// inside the signalling loop, so that wait is [`READ_BOUND`] at most
/// ([`first_read`]).
///
/// ⚠️ The task ends when `until` is cancelled — the SESSION's end
/// (#1738). Dropping the returned `JoinHandle` does NOT stop it: tokio
/// detaches a task whose handle is dropped, it never aborts one. The
/// receiver-count exit (every `Receiver` gone) is only a backstop, and
/// it cannot fire while a consumer waits on `changed()`: that wait ends
/// only when the SENDER — owned by this task — drops. Before #1738 the
/// host-locked emitter was exactly such a consumer, so every session
/// left its monitor and its emitter polling for the life of the daemon.
/// A read in flight does not hold the end up: the task ends at once, and
/// the read's answer goes to whoever else waits on it.
pub async fn spawn_monitor(
    until: &tokio_util::sync::CancellationToken,
) -> (
    tokio::sync::watch::Receiver<Observed>,
    tokio::task::JoinHandle<()>,
) {
    spawn_monitor_with(PACE, &MONITOR, until.clone(), system_arm(), observe).await
}

/// [`spawn_monitor`] at `pace`, its reads in `slot`, each through `probe`
/// (the tests poll fast, bound a read short, keep a kind of their own and
/// stand a probe in).
async fn spawn_monitor_with<P>(
    pace: Pace,
    slot: &'static Slot<(Observed, String)>,
    until: tokio_util::sync::CancellationToken,
    system: bool,
    probe: P,
) -> (
    tokio::sync::watch::Receiver<Observed>,
    tokio::task::JoinHandle<()>,
)
where
    P: Fn(bool) -> (Observed, String) + Send + Sync + 'static,
{
    let probe = Arc::new(probe);
    // A run of reads whose probe panicked, and a run of polls whose read was
    // in flight past its bound: each WARNs once.
    let (mut failing, mut slow) = (false, false);
    // The session's start waits here, `pace.bound` at most.
    let (initial, initial_name) = first_read(slot, &probe, system, &mut failing, pace).await;
    tracing::info!(
        state = ?initial.desktop,
        desktop = %initial_name,
        console = %initial.console.state_word(),
        source = %initial.console.source_word(),
        "lock_state: monitor starting"
    );
    let (tx, rx) = tokio::sync::watch::channel(initial);
    let handle = tokio::spawn(async move {
        let mut last = initial;
        loop {
            // After a read whose probe panicked the next waits longer, so a
            // probe that keeps panicking does not panic at every poll; the
            // row stays a failed probe's meanwhile.
            let wait = if failing {
                pace.after_a_panic
            } else {
                pace.every
            };
            tokio::select! {
                biased;
                _ = until.cancelled() => return,
                _ = tokio::time::sleep(wait) => {}
            }
            // Receiver-gone-shutdown, the BACKSTOP (the session's
            // `until` is the real end, #1738): when every receiver has
            // been dropped, the watch sender's `is_closed()` flips.
            // Without this check the monitor task can outlive its
            // consumers indefinitely because `tx.send()` only fires on
            // state *change* — a steady-Unlocked session never tries to
            // send, never notices the receivers are gone, and leaks the
            // task until runtime shutdown.
            if tx.is_closed() {
                return;
            }
            // rc.25 — the read carries the observed desktop name, so the
            // transition log can name it. Helps field
            // diagnose "input dropped while admin pwsh focused"
            // bugs by showing whether the probe saw "Default" (so
            // the bug is downstream) or "Winlogon"/other (so the
            // probe IS the bug). FR-164 — and the console's lock, with
            // the reading that gave it, read off the runtime's threads; the
            // session's end does not wait for a read in flight.
            let read = tokio::select! {
                biased;
                _ = until.cancelled() => return,
                read = read_off_runtime(slot, &probe, system, &mut failing, &mut slow, pace) => read,
            };
            // FR-164 P2a — a reading past its ceiling: the row keeps its last
            // value, and the next poll starts or joins another.
            let Some((current, observed_name)) = read else {
                continue;
            };
            if current.desktop != last.desktop || current.console.state() != last.console.state() {
                tracing::info!(
                    from = ?last.desktop,
                    to = ?current.desktop,
                    desktop = %observed_name,
                    console = %current.console.state_word(),
                    source = %current.console.source_word(),
                    "lock_state: transition observed"
                );
                // We just confirmed the channel is open one tick
                // ago; if a race made it close between then and
                // now, the next tick's `is_closed` catches it.
                let _ = tx.send(current);
                last = current;
            }
        }
    });
    (rx, handle)
}

/// FR-164 — the monitor's first read, which the session's start awaits in the
/// signalling loop, so it waits `pace.bound` at most: past it the read
/// finishes on its own, and the monitor starts on a failed probe's row until
/// a poll's reading answers. FR-164 P2a — it is its kind's read in flight,
/// joined or started. At its kind's cap none starts, and the monitor starts
/// on that row with no line of its own: the cap says so, once per run. Under
/// the kill switch it is a read of its own on the blocking pool
/// ([`spawn_read`]), as before P2a; where a read is a constant
/// ([`Pace::inline`]), it is read here.
async fn first_read<P>(
    slot: &'static Slot<(Observed, String)>,
    probe: &Arc<P>,
    system: bool,
    failing: &mut bool,
    pace: Pace,
) -> (Observed, String)
where
    P: Fn(bool) -> (Observed, String) + Send + Sync + 'static,
{
    if pace.inline {
        return probe(system);
    }
    let came = if (pace.sharing.on)() {
        let read = monitor_read(probe, system);
        match slot.join_or_start(pace.sharing, Caller::Monitor, pace.bound, read) {
            Some(flight) => flight.wait(tokio::time::Instant::now() + pace.bound).await,
            None => Came::Capped,
        }
    } else {
        match tokio::time::timeout(pace.bound, spawn_read(probe, system)).await {
            Ok(joined) => joined.map_or(Came::Panicked, Came::Answer),
            Err(_) => Came::Late,
        }
    };
    match came {
        Came::Answer(read) => as_arm(read, system),
        Came::Panicked => panicked(system, failing),
        Came::Late => {
            tracing::warn!(
                bound_ms = pace.bound.as_millis() as u64,
                caller = ?Caller::Monitor,
                "lock_state: the monitor's first lock reading did not return within its bound; \
                 it starts on a failed probe, until a poll's reading answers"
            );
            failed_read(system)
        }
        Came::Capped => failed_read(system),
    }
}

/// FR-164 — one of the monitor's polls, so a slow answer from WTS holds no
/// runtime worker thread. A read in flight longer than `pace.bound` WARNs,
/// once per run of slow reads (`slow`; a read that ends within its bound ends
/// the run, a panicked one too), and the poll waits on for it: it starts no
/// second read. FR-164 P2a (D-a) — the read is its kind's read in flight,
/// joined or started ([`Slot::join_or_start`]), and the poll waits to its
/// ceiling ([`Sharing::stale`]): past it the poll is `None`, the row keeps
/// its last value, and the next poll starts or joins another read; so is a
/// poll whose kind is at its cap of reads past their ceiling. Under the kill
/// switch the read is the poll's own, on the blocking pool ([`spawn_read`]),
/// and the poll waits for it as long as it takes, as before P2a; where a read
/// is a constant ([`Pace::inline`]), it is read here. What a read comes to:
/// its answer, as this worker's arm ([`as_arm`]), or a failed probe's row
/// when its probe panicked ([`panicked`]).
async fn read_off_runtime<P>(
    slot: &'static Slot<(Observed, String)>,
    probe: &Arc<P>,
    system: bool,
    failing: &mut bool,
    slow: &mut bool,
    pace: Pace,
) -> Option<(Observed, String)>
where
    P: Fn(bool) -> (Observed, String) + Send + Sync + 'static,
{
    if pace.inline {
        return Some(probe(system));
    }
    let came = if (pace.sharing.on)() {
        let read = monitor_read(probe, system);
        let flight = slot.join_or_start(pace.sharing, Caller::Monitor, pace.bound, read)?;
        match flight.wait(tokio::time::Instant::now() + pace.bound).await {
            Came::Late => {
                said_slow(slow, pace.bound);
                flight.wait(flight.ceiling(pace.sharing.stale)).await
            }
            came => {
                *slow = false;
                came
            }
        }
    } else {
        let mut read = spawn_read(probe, system);
        match tokio::time::timeout(pace.bound, &mut read).await {
            Ok(joined) => {
                *slow = false;
                joined.map_or(Came::Panicked, Came::Answer)
            }
            Err(_) => {
                said_slow(slow, pace.bound);
                read.await.map_or(Came::Panicked, Came::Answer)
            }
        }
    };
    match came {
        Came::Answer(read) => {
            *failing = false;
            Some(as_arm(read, system))
        }
        Came::Panicked => Some(panicked(system, failing)),
        Came::Late | Came::Capped => None,
    }
}

/// A poll's read past its bound: said once per run of slow reads (`slow`).
fn said_slow(slow: &mut bool, bound: Duration) {
    if !std::mem::replace(slow, true) {
        tracing::warn!(
            bound_ms = bound.as_millis() as u64,
            caller = ?Caller::Monitor,
            "lock_state: a poll's lock reading has been in flight longer than its bound; \
             the poll waits for it, and says so once per run of slow reads"
        );
    }
}

/// One of the monitor's reads, through `probe`, for wherever it runs.
fn monitor_read<P>(
    probe: &Arc<P>,
    system: bool,
) -> impl FnOnce() -> (Observed, String) + Send + 'static
where
    P: Fn(bool) -> (Observed, String) + Send + Sync + 'static,
{
    let probe = Arc::clone(probe);
    move || probe(system)
}

/// FR-164 P2a's kill switch — one of the monitor's reads of its own, on the
/// blocking pool, as before P2a. Dropping its handle leaves the read to
/// finish on its own: nothing waits on it then.
fn spawn_read<P>(probe: &Arc<P>, system: bool) -> tokio::task::JoinHandle<(Observed, String)>
where
    P: Fn(bool) -> (Observed, String) + Send + Sync + 'static,
{
    tokio::task::spawn_blocking(monitor_read(probe, system))
}

/// FR-164 P2a — a read another session's monitor started, as this worker's
/// own: a poll reads WTS and the input desktop's name the same way for either
/// arm ([`observed_from`]), and only [`Observed`]'s `system` differs, so a
/// joiner keeps its own.
fn as_arm((seen, name): (Observed, String), system: bool) -> (Observed, String) {
    (Observed { system, ..seen }, name)
}

/// A read whose probe panicked: [`failed_read`]. `failing` keeps that to one
/// WARN for a run of panics, and a read whose probe answers ends it.
fn panicked(system: bool, failing: &mut bool) -> (Observed, String) {
    if !std::mem::replace(failing, true) {
        tracing::warn!(
            "lock_state: a lock reading did not return; read as a failed probe until one does"
        );
    }
    failed_read(system)
}

// ── FR-164 P2a — one read in flight per kind ────────────────────────────────

/// FR-164 P2a — a read in flight this long takes no more joiners: the next
/// read of its kind starts another, so a call into the session manager that
/// never returns holds its kind up no longer than this.
pub(crate) const STALE: Duration = Duration::from_secs(30);

/// FR-164 P2a — reads past [`STALE`] that a kind leaves in flight, at most:
/// with that many, and its own read past its ceiling too, no read starts
/// until one of them returns ([`Came::Capped`]). Each such read keeps its
/// reader until it returns, so a WTS that never answers holds
/// `1 + STALE_CAP` busy threads per kind at most.
pub(crate) const STALE_CAP: usize = 2;

/// FR-164 P2a — a kind's reader that has had no read this long ends, so a
/// kind that stopped reading holds no thread; its next read starts another.
pub(crate) const IDLE: Duration = Duration::from_secs(30);

/// FR-164 P2a — what runs on a reader's thread: the reader itself
/// ([`Slot::read_on`]), and each read handed to it ([`Job::run`]).
type Run = Box<dyn FnOnce() + Send>;

/// FR-164 P2a — how a kind's reads share one read in flight.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Sharing {
    /// The kill switch, read at each read ([`one_flight`]).
    on: fn() -> bool,
    /// A read in flight this long takes no more joiners ([`STALE`]).
    stale: Duration,
    /// Reads past `stale` a kind leaves in flight, at most ([`STALE_CAP`]).
    cap: usize,
    /// A kind's reader with no read this long ends ([`IDLE`]).
    idle: Duration,
    /// Starts a kind's reader on a thread of its own ([`reader_thread`]). A
    /// cell's can refuse, as an OS that has no thread to give does.
    start: fn(Run) -> std::io::Result<()>,
}

/// How the reads of every kind share on a device.
const SHARING: Sharing = Sharing {
    on: one_flight,
    stale: STALE,
    cap: STALE_CAP,
    idle: IDLE,
    start: reader_thread,
};

/// A kind's reader on a device: a thread of its own, named `lock-read`.
fn reader_thread(reader: Run) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("lock-read".into())
        .spawn(reader)
        .map(drop)
}

/// FR-164 P2a — what a lock read came to, for one caller that waited on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Came<T> {
    /// It answered within the caller's bound.
    Answer(T),
    /// Its probe panicked, or it never ran.
    Panicked,
    /// It did not answer within the caller's bound.
    Late,
    /// None started: its kind was at its cap of reads past their ceiling
    /// ([`STALE_CAP`]), which says so once per run.
    Capped,
}

/// FR-164 P2a — who WARNs when a read is past a caller's bound, or its probe
/// panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Warns {
    /// The kind: once per run of reads past a caller's bound, and once per run
    /// of reads whose probe panicked ([`Slot::say`]).
    Once,
    /// The caller, in its own words (`auto`'s, which names a session's start).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    Caller,
}

/// FR-164 P2a — one read in flight: what it came to once it lands, and its
/// callers waiting on it, on a thread ([`Flight::wait_here`]) or on the
/// runtime ([`Flight::wait`]).
struct Flight<T> {
    came: std::sync::Mutex<Option<Came<T>>>,
    landed: std::sync::Condvar,
    notify: tokio::sync::Notify,
    /// When it started: its ceiling is [`Sharing::stale`] on.
    started: std::time::Instant,
    /// The callers it was handed to: its starter and each joiner.
    #[cfg(test)]
    taken: std::sync::atomic::AtomicUsize,
}

impl<T: Clone> Flight<T> {
    fn new() -> Arc<Flight<T>> {
        Arc::new(Flight {
            came: std::sync::Mutex::new(None),
            landed: std::sync::Condvar::new(),
            notify: tokio::sync::Notify::new(),
            started: std::time::Instant::now(),
            #[cfg(test)]
            taken: std::sync::atomic::AtomicUsize::new(0),
        })
    }

    /// It is handed to one more caller.
    fn handed(self: &Arc<Self>) -> Arc<Flight<T>> {
        #[cfg(test)]
        self.taken.fetch_add(1, Ordering::Relaxed);
        Arc::clone(self)
    }

    /// What it came to, once it has landed.
    fn came(&self) -> Option<Came<T>> {
        self.came
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// It came to `came`: every caller waiting on it hears so.
    fn land(&self, came: Came<T>) {
        *self.came.lock().unwrap_or_else(PoisonError::into_inner) = Some(came);
        self.landed.notify_all();
        self.notify.notify_waiters();
    }

    /// On this thread: what it came to, waiting `bound` at most.
    fn wait_here(&self, bound: Duration) -> Came<T> {
        let until = std::time::Instant::now() + bound;
        let mut came = self.came.lock().unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(landed) = came.as_ref() {
                return landed.clone();
            }
            let left = until.saturating_duration_since(std::time::Instant::now());
            if left.is_zero() {
                return Came::Late;
            }
            came = self
                .landed
                .wait_timeout(came, left)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
    }

    /// On the runtime: what it came to, waiting until `until` at most. No
    /// thread is held while it waits.
    async fn wait(&self, until: tokio::time::Instant) -> Came<T> {
        loop {
            let notified = self.notify.notified();
            let mut notified = std::pin::pin!(notified);
            // Enabled before the read is looked at, so a landing between the
            // two still wakes this wait.
            notified.as_mut().enable();
            if let Some(came) = self.came() {
                return came;
            }
            if tokio::time::timeout_at(until, notified).await.is_err() {
                return self.came().unwrap_or(Came::Late);
            }
        }
    }

    /// FR-164 P2a (D-a) — how long the monitor's poll waits on this read: to
    /// `stale` after it started.
    fn ceiling(&self, stale: Duration) -> tokio::time::Instant {
        tokio::time::Instant::from_std(self.started + stale)
    }
}

/// FR-164 P2a — one kind's reads: the read in flight its callers join, the
/// reader that runs them, and its reads past their ceiling still in flight.
/// A cell keeps its own, so no two cells meet in one.
pub(crate) struct Slot<T> {
    held: std::sync::Mutex<Held<T>>,
    /// Its readers started and not yet ended.
    #[cfg(test)]
    live: std::sync::atomic::AtomicUsize,
    /// What the next of its readers to time out runs, between its timeout and
    /// the kind's lock ([`Slot::next_read`]): there a cell hands a read over.
    #[cfg(test)]
    idle_exit_hook: std::sync::Mutex<Option<Run>>,
    /// Reads its readers found handed over between their timeout and the
    /// kind's lock.
    #[cfg(test)]
    found_at_exit: std::sync::atomic::AtomicUsize,
}

/// What a [`Slot`] holds.
struct Held<T> {
    /// The kind's read in flight, which a read joins while it is fresh.
    flight: Option<Arc<Flight<T>>>,
    /// The kind's reader, which takes its next read ([`Slot::hand_over`]).
    reader: Option<Reader>,
    /// Readers the kind has started: the last one's identity.
    readers: u64,
    /// Reads moved out past their ceiling, still in flight.
    parked: usize,
    /// A run of reads that found the cap reached has said so.
    capped: bool,
    /// A run of reads whose reader could not start has said so.
    unstarted: bool,
    /// A run of reads past a caller's bound has said so ([`Warns::Once`]).
    /// Only a read that answers within the bound of its own start ends it
    /// ([`Slot::returned`]).
    slow: bool,
    /// A run of reads whose probe panicked has said so ([`Warns::Once`]).
    panicking: bool,
}

/// FR-164 P2a — a kind's reader as its slot knows it: which one it is, and
/// where its reads are handed to it.
struct Reader {
    id: u64,
    reads: std::sync::mpsc::Sender<Run>,
}

/// FR-164 P2a — each kind's reads on a device: the monitor's, and each
/// caller's of [`console_lock`] and of [`console_lock_or_secure_desktop`].
static MONITOR: Slot<(Observed, String)> = Slot::new();
static CONSOLE: [Slot<ConsoleLock>; KINDS] = [const { Slot::new() }; KINDS];
static LOCKED_OR_SECURE: [Slot<LockedOrSecure>; KINDS] = [const { Slot::new() }; KINDS];

impl<T> Slot<T> {
    pub(crate) const fn new() -> Slot<T> {
        Slot {
            held: std::sync::Mutex::new(Held {
                flight: None,
                reader: None,
                readers: 0,
                parked: 0,
                capped: false,
                unstarted: false,
                slow: false,
                panicking: false,
            }),
            #[cfg(test)]
            live: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            idle_exit_hook: std::sync::Mutex::new(None),
            #[cfg(test)]
            found_at_exit: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    fn held(&self) -> std::sync::MutexGuard<'_, Held<T>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// FR-164 P2a — the kind's reader `id`: it runs the reads handed to it,
    /// one at a time, and ends once it has had none for `idle`, or once a
    /// park has retired it and its read has returned.
    ///
    /// No read handed to it is lost. It decides to end only under the kind's
    /// lock, after it finds no read waiting, and it clears its own
    /// registration in that same hold, by identity, so a reader started
    /// after it is never cleared. A read is handed over under that lock too
    /// ([`Slot::hand_over`]): it reaches the reader before that decision,
    /// and the reader runs it, or it finds no reader there, and starts one.
    /// A park drops the reader's registration ([`Slot::join_or_start`]): the
    /// reader runs what it was handed, and ends.
    fn read_on(&self, id: u64, reads: std::sync::mpsc::Receiver<Run>, idle: Duration) {
        #[cfg(test)]
        self.live.fetch_add(1, Ordering::Relaxed);
        while let Some(read) = self.next_read(id, &reads, idle) {
            read();
        }
        #[cfg(test)]
        self.live.fetch_sub(1, Ordering::Relaxed);
    }

    /// The reader `id`'s next read, or `None` when it ends ([`Slot::read_on`]).
    fn next_read(
        &self,
        id: u64,
        reads: &std::sync::mpsc::Receiver<Run>,
        idle: Duration,
    ) -> Option<Run> {
        match reads.recv_timeout(idle) {
            Ok(read) => Some(read),
            // Retired by a park, every read it was handed run.
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => None,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                #[cfg(test)]
                self.run_idle_exit_hook();
                let mut held = self.held();
                let read = reads.try_recv().ok();
                #[cfg(test)]
                self.found_at_exit
                    .fetch_add(usize::from(read.is_some()), Ordering::Relaxed);
                if read.is_none() && held.reader.as_ref().is_some_and(|r| r.id == id) {
                    held.reader = None;
                }
                read
            }
        }
    }
}

impl<T: Clone + Send + 'static> Slot<T> {
    /// Join this kind's read in flight while it is fresh, else start one
    /// through `read`, on the kind's reader ([`Slot::hand_over`]). A read in
    /// flight past `sharing.stale` takes no more joiners: it moves out, still
    /// in flight, its reader retired with it, and a new one starts, unless
    /// `sharing.cap` reads past their ceiling are in flight already; then
    /// none starts (`None`, said once per run) until one returns. A read it
    /// starts carries `bound`, its starter's, for [`Slot::returned`]. Only
    /// with the kill switch on: with it off no read comes here.
    fn join_or_start<F>(
        &'static self,
        sharing: Sharing,
        caller: Caller,
        bound: Duration,
        read: F,
    ) -> Option<Arc<Flight<T>>>
    where
        F: FnOnce() -> T + Send + 'static,
    {
        let mut held = self.held();
        if let Some(current) = &held.flight {
            let age = current.started.elapsed();
            if age < sharing.stale {
                return Some(current.handed());
            }
            if held.parked >= sharing.cap {
                if !std::mem::replace(&mut held.capped, true) {
                    tracing::warn!(
                        caller = ?caller,
                        parked = held.parked,
                        stale_ms = sharing.stale.as_millis() as u64,
                        "lock_state: this kind's lock readings past their ceiling are at their cap; \
                         no reading starts, and each reads as nothing answered, until one of them \
                         returns"
                    );
                }
                return None;
            }
            held.parked += 1;
            // Its reader is the kind's: a read is handed over only while none
            // is in flight. Retired, it ends once that read returns.
            held.reader = None;
            tracing::warn!(
                caller = ?caller,
                after_ms = age.as_millis() as u64,
                parked = held.parked,
                "lock_state: a lock reading has been in flight past its ceiling; it takes no more \
                 joiners, its reader ends once it returns, and this reading starts another"
            );
        }
        held.capped = false;
        let flight = Flight::new();
        held.flight = Some(Arc::clone(&flight));
        let job = Job {
            slot: self,
            flight: Arc::clone(&flight),
            caller,
            bound,
            read: Some(read),
        };
        let unhanded = self.hand_over(&mut held, sharing, caller, Box::new(move || job.run()));
        drop(held);
        if let Some(read) = unhanded {
            as_before(read);
        }
        Some(flight.handed())
    }

    /// Under the kind's lock: hand `read` to the kind's reader, and start one
    /// when it has none (its first read, after its reader ended idle, or
    /// after a park retired it). A read that no reader takes comes back, to
    /// run as before P2a once the lock is let go ([`as_before`]); a run of
    /// those says so once, until a reader starts.
    fn hand_over(
        &'static self,
        held: &mut Held<T>,
        sharing: Sharing,
        caller: Caller,
        read: Run,
    ) -> Option<Run> {
        let read = match &held.reader {
            Some(reader) => match reader.reads.send(read) {
                Ok(()) => return None,
                // Gone without clearing itself (it panicked): a new one takes
                // the read.
                Err(std::sync::mpsc::SendError(read)) => read,
            },
            None => read,
        };
        held.reader = None;
        let (reads, inbox) = std::sync::mpsc::channel();
        let (id, idle) = (held.readers + 1, sharing.idle);
        if let Err(error) = (sharing.start)(Box::new(move || self.read_on(id, inbox, idle))) {
            if !std::mem::replace(&mut held.unstarted, true) {
                tracing::warn!(
                    error = %error,
                    caller = ?caller,
                    "lock_state: a lock reading could not start its kind's reader, so it reads as \
                     before P2a, on the blocking pool or on its caller's thread; said once until \
                     a reader starts"
                );
            }
            return Some(read);
        }
        held.readers = id;
        held.unstarted = false;
        match reads.send(read) {
            Ok(()) => {
                held.reader = Some(Reader { id, reads });
                None
            }
            Err(std::sync::mpsc::SendError(read)) => Some(read),
        }
    }

    /// A read returned: it frees its kind's slot or, moved out past its
    /// ceiling, its place under the cap, and lands for the callers still
    /// waiting on it. FR-164 P2a (R8) — its own time, from its start to its
    /// return, read as it returns, decides whether it ends its kind's run of
    /// slow reads: one that answered within `bound`, its starter's, ends it,
    /// and a joiner that takes a slow read's answer within its own bound
    /// ends none. Any read that answered ends a run of panics.
    fn returned(&self, flight: &Arc<Flight<T>>, caller: Caller, bound: Duration, came: Came<T>) {
        let took = flight.started.elapsed();
        {
            let mut held = self.held();
            if matches!(came, Came::Answer(_)) {
                held.panicking = false;
                if took <= bound {
                    held.slow = false;
                }
            }
            if held
                .flight
                .as_ref()
                .is_some_and(|current| Arc::ptr_eq(current, flight))
            {
                held.flight = None;
            } else {
                held.parked = held.parked.saturating_sub(1);
                held.capped = false;
                tracing::info!(
                    caller = ?caller,
                    after_ms = took.as_millis() as u64,
                    parked = held.parked,
                    "lock_state: a lock reading past its ceiling returned; its callers still \
                     waiting take its answer"
                );
            }
        }
        flight.land(came);
    }

    /// [`Warns::Once`]: the kind says once per run that its reads are past a
    /// caller's bound, and once per run that their probe panicked. Only a
    /// read that answered within the bound of its own start ends a run of
    /// slow reads, and any read that answered ends a run of panics, each as
    /// the read returns ([`Slot::returned`]): what one caller took ends no
    /// run here. A read at the cap says nothing here: the cap says so.
    fn say(&self, came: &Came<T>, caller: Caller, bound: Duration) {
        let (slow, panicked) = {
            let mut held = self.held();
            match came {
                Came::Late => (!std::mem::replace(&mut held.slow, true), false),
                Came::Panicked => (false, !std::mem::replace(&mut held.panicking, true)),
                Came::Answer(_) | Came::Capped => (false, false),
            }
        };
        warn_of(slow, panicked, caller, bound);
    }
}

/// The lines a [`Warns::Once`] read says: it was past its caller's bound
/// (`slow`), or its probe panicked (`panicked`).
fn warn_of(slow: bool, panicked: bool, caller: Caller, bound: Duration) {
    if slow {
        tracing::warn!(
            bound_ms = bound.as_millis() as u64,
            caller = ?caller,
            "lock_state: a lock reading has been in flight longer than its caller's bound; \
             read as nothing answered, and the reading finishes on its own"
        );
    }
    if panicked {
        tracing::warn!(
            caller = ?caller,
            "lock_state: a lock reading did not return; read as nothing answered until one does"
        );
    }
}

/// FR-164 P2a — a read, the flight it lands on and its starter's bound, for
/// its kind's reader ([`Job::run`]). Dropped before it runs (its reader gone,
/// or a runtime shutting down under a read that runs as before P2a), it lands
/// as a probe that did not return, so its flight never stays in flight for
/// want of it.
struct Job<T: Clone + Send + 'static, F: FnOnce() -> T> {
    slot: &'static Slot<T>,
    flight: Arc<Flight<T>>,
    caller: Caller,
    /// The bound of the caller that started it ([`Slot::returned`]).
    bound: Duration,
    read: Option<F>,
}

impl<T: Clone + Send + 'static, F: FnOnce() -> T> Job<T, F> {
    /// The read, a probe that panics caught, landed on its flight.
    fn run(mut self) {
        let Some(read) = self.read.take() else {
            return;
        };
        let came = match std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)) {
            Ok(answer) => Came::Answer(answer),
            Err(_) => Came::Panicked,
        };
        self.slot
            .returned(&self.flight, self.caller, self.bound, came);
    }
}

impl<T: Clone + Send + 'static, F: FnOnce() -> T> Drop for Job<T, F> {
    fn drop(&mut self) {
        if self.read.take().is_some() {
            self.slot
                .returned(&self.flight, self.caller, self.bound, Came::Panicked);
        }
    }
}

/// FR-164 P2a — a read whose kind's reader could not start runs as before
/// P2a, that read only: on the blocking pool when a runtime is current, else
/// on its caller's thread, as long as it takes. It still lands on its flight,
/// for every caller that joined it.
fn as_before(read: Run) {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => drop(runtime.spawn_blocking(read)),
        Err(_) => read(),
    }
}

#[cfg(test)]
impl<T> Slot<T> {
    /// Reads of this kind moved out past their ceiling, still in flight.
    pub(crate) fn parked(&self) -> usize {
        self.held().parked
    }

    /// This kind holds a read in flight.
    pub(crate) fn in_flight(&self) -> bool {
        self.held().flight.is_some()
    }

    /// The callers its read in flight was handed to: its starter and each
    /// joiner, each counted as it is handed the read.
    pub(crate) fn callers(&self) -> usize {
        self.held()
            .flight
            .as_ref()
            .map_or(0, |f| f.taken.load(Ordering::Relaxed))
    }

    /// Readers this kind has started.
    pub(crate) fn readers(&self) -> u64 {
        self.held().readers
    }

    /// Its readers started and not yet ended.
    pub(crate) fn live(&self) -> usize {
        self.live.load(Ordering::Relaxed)
    }

    /// It holds a reader that takes its next read.
    pub(crate) fn has_reader(&self) -> bool {
        self.held().reader.is_some()
    }

    /// FR-164 P2a (R10) — `hook` runs on the next of its readers to time out,
    /// between its timeout and the kind's lock, once.
    pub(crate) fn hook_idle_exit(&self, hook: Run) {
        *self
            .idle_exit_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(hook);
    }

    /// The hook a cell set, run once ([`Slot::next_read`]).
    fn run_idle_exit_hook(&self) {
        let hook = self
            .idle_exit_hook
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(hook) = hook {
            hook();
        }
    }

    /// Reads its readers found handed over between their timeout and the
    /// kind's lock.
    pub(crate) fn found_at_exit(&self) -> usize {
        self.found_at_exit.load(Ordering::Relaxed)
    }
}

/// FR-164 P2a — one read of `slot`'s kind, on this thread: its read in flight
/// joined or started, and waited for `bound` at most. The thread waits; the
/// read runs on the kind's reader. At the kind's cap none starts
/// ([`Came::Capped`]). Under the kill switch the read runs on this thread, as
/// long as it takes, as it did before P2a: no reader starts, and the kind's
/// slot is not touched.
fn read_here<T, F>(
    slot: &'static Slot<T>,
    sharing: Sharing,
    caller: Caller,
    bound: Duration,
    warns: Warns,
    read: F,
) -> Came<T>
where
    T: Clone + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if !(sharing.on)() {
        return Came::Answer(read());
    }
    let Some(flight) = slot.join_or_start(sharing, caller, bound, read) else {
        return Came::Capped;
    };
    let came = flight.wait_here(bound);
    if warns == Warns::Once {
        slot.say(&came, caller, bound);
    }
    came
}

/// FR-164 P2a — [`read_here`] for an async caller: no thread is held while it
/// waits. Under the kill switch the read is its own, on the blocking pool, as
/// the monitor's and `auto`'s were before P2a ([`on_the_pool`]): no reader
/// starts, the kind's slot is not touched, and a [`Warns::Once`] caller's
/// read says what it came to itself.
pub(crate) async fn read_soon<T, F>(
    slot: &'static Slot<T>,
    sharing: Sharing,
    caller: Caller,
    bound: Duration,
    warns: Warns,
    read: F,
) -> Came<T>
where
    T: Clone + Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    if !(sharing.on)() {
        let came = on_the_pool(bound, read).await;
        if warns == Warns::Once {
            warn_of(
                matches!(came, Came::Late),
                matches!(came, Came::Panicked),
                caller,
                bound,
            );
        }
        return came;
    }
    let Some(flight) = slot.join_or_start(sharing, caller, bound, read) else {
        return Came::Capped;
    };
    let came = flight.wait(tokio::time::Instant::now() + bound).await;
    if warns == Warns::Once {
        slot.say(&came, caller, bound);
    }
    came
}

/// FR-164 P2a's kill switch — an async caller's read of its own, on the
/// blocking pool, waited for `bound` at most, as the monitor's and `auto`'s
/// were before P2a. One past its bound finishes on its own: its handle drops
/// with the timeout.
async fn on_the_pool<T, F>(bound: Duration, read: F) -> Came<T>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    match tokio::time::timeout(bound, tokio::task::spawn_blocking(read)).await {
        Ok(joined) => joined.map_or(Came::Panicked, Came::Answer),
        Err(_) => Came::Late,
    }
}

/// FR-164 — readings as each source gives them, for the callers' cells.
#[cfg(test)]
pub(crate) mod stand_in {
    use super::*;

    /// The session's own state answered (WTS), and input is on
    /// `Default`.
    pub(crate) fn wts(state: LockState) -> LockedOrSecure {
        let lock = answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| Session::Is(state),
            || unreachable!("the session's own state answered"),
        );
        locked_or_secure(lock, || true)
    }

    /// The console reads unlocked (WTS), and input is on another desktop: a
    /// UAC prompt, Ctrl+Alt+Del.
    pub(crate) fn secure_desktop() -> LockedOrSecure {
        let lock = answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| Session::Is(LockState::Unlocked),
            || unreachable!("the session's own state answered"),
        );
        locked_or_secure(lock, || false)
    }

    /// Nothing answered (D3). `no_console`: WTS said no session is on the
    /// console.
    pub(crate) fn nothing(no_console: bool) -> LockedOrSecure {
        let said = if no_console {
            Session::NoConsole
        } else {
            Session::Unread
        };
        let lock = answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| said,
            || Desktop::ProbeError.says(|| true),
        );
        locked_or_secure(lock, || true)
    }

    /// How long a stand-in probe waits at a [`Gate`].
    pub(crate) const WITHIN: Duration = Duration::from_secs(5);

    fn on() -> bool {
        true
    }

    fn off() -> bool {
        false
    }

    /// FR-164 P2a — a kind's reads shared, whatever the kill switch another
    /// module's cell flips, with a ceiling far past any stand-in's wait, and a
    /// reader that ends idle as long after its last read, started as on a
    /// device.
    pub(crate) const SHARED: Sharing = Sharing {
        on,
        stale: WITHIN.saturating_mul(4),
        cap: STALE_CAP,
        idle: WITHIN.saturating_mul(4),
        start: reader_thread,
    };

    /// FR-164 P2a — the kill switch off: every read its own.
    pub(crate) const OWN: Sharing = Sharing { on: off, ..SHARED };

    /// FR-164 P2a — reads shared, with this ceiling and this cap.
    pub(crate) fn sharing(stale: Duration, cap: usize) -> Sharing {
        Sharing {
            stale,
            cap,
            ..SHARED
        }
    }

    /// FR-164 P2a — reads shared, with a reader that ends after `idle` with
    /// no read, started by `start`.
    pub(crate) fn readers(idle: Duration, start: fn(Run) -> std::io::Result<()>) -> Sharing {
        Sharing {
            idle,
            start,
            ..SHARED
        }
    }

    /// FR-164 P2a — a start that refuses every reader, as an OS that has no
    /// thread to give does.
    pub(crate) fn refuse(_reader: Run) -> std::io::Result<()> {
        Err(std::io::Error::other("a stand-in that starts no reader"))
    }

    /// FR-164 P2a — a kind of a cell's own: no other cell's reads meet it.
    pub(crate) fn fresh<T>() -> &'static Slot<T> {
        Box::leak(Box::new(Slot::new()))
    }

    /// FR-164 — a gate a stand-in probe waits at until a task on the runtime
    /// lets it through. On a current-thread runtime no task can run while a
    /// probe holds the runtime's one thread, so a probe read there is never
    /// let through: the cells that read it fail when a lock reading runs on
    /// a runtime thread instead of the blocking pool.
    pub(crate) struct Gate {
        arrived: tokio::sync::mpsc::UnboundedSender<()>,
        through: std::sync::Mutex<std::sync::mpsc::Receiver<()>>,
    }

    impl Gate {
        /// A gate, and the task on this runtime that lets each probe through
        /// as it arrives.
        pub(crate) fn kept_by_a_task() -> (Gate, tokio::task::JoinHandle<()>) {
            let (arrived, mut arrivals) = tokio::sync::mpsc::unbounded_channel::<()>();
            let (let_through, through) = std::sync::mpsc::channel::<()>();
            let keeper = tokio::spawn(async move {
                while arrivals.recv().await.is_some() {
                    if let_through.send(()).is_err() {
                        return;
                    }
                }
            });
            let gate = Gate {
                arrived,
                through: std::sync::Mutex::new(through),
            };
            (gate, keeper)
        }

        /// The probe's side: arrive, and wait. `true` when a task let it
        /// through within [`WITHIN`].
        pub(crate) fn wait(&self) -> bool {
            let _ = self.arrived.send(());
            self.through
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .recv_timeout(WITHIN)
                .is_ok()
        }
    }

    /// FR-164 — a reading that does not return until its cell lets it go: WTS
    /// when it does not answer. It returns at the latest twice [`WITHIN`] on
    /// (or as long as its cell says), so a cell that fails still ends.
    pub(crate) struct Stuck(std::sync::Mutex<std::sync::mpsc::Receiver<()>>, Duration);

    impl Stuck {
        /// A stuck reading, and what lets it go (dropping that lets it go
        /// too).
        pub(crate) fn new() -> (Stuck, std::sync::mpsc::Sender<()>) {
            Stuck::at_most(WITHIN * 2)
        }

        /// A stuck reading that returns on its own after `hold` at the
        /// latest, for a cell that keeps one stuck longer.
        pub(crate) fn at_most(hold: Duration) -> (Stuck, std::sync::mpsc::Sender<()>) {
            let (let_go, held) = std::sync::mpsc::channel();
            (Stuck(std::sync::Mutex::new(held), hold), let_go)
        }

        /// The probe's side: wait until the cell lets it go.
        pub(crate) fn wait(&self) {
            let _ = self
                .0
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .recv_timeout(self.1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classify_default_with_access_is_unlocked() {
        assert_eq!(classify(true, "Default"), LockState::Unlocked);
    }

    #[test]
    fn classify_no_access_is_locked() {
        // The most common cause: input desktop transitioned to
        // Winlogon and the user-context probe got ACCESS_DENIED.
        assert_eq!(classify(false, ""), LockState::Locked);
        assert_eq!(classify(false, "Default"), LockState::Locked);
    }

    #[test]
    fn session_flags_lock_unlock_unknown() {
        // Modern Windows: 0 = LOCK, 1 = UNLOCK. FR-34 P3b consent probe.
        assert_eq!(classify_session_flags(0), Some(LockState::Locked));
        assert_eq!(classify_session_flags(1), Some(LockState::Unlocked));
        // WTS_SESSIONSTATE_UNKNOWN (-1) and any unexpected value must
        // return None so the emit path falls back rather than guessing
        // — a false "locked" indication is worse than deferring.
        assert_eq!(classify_session_flags(-1), None);
        assert_eq!(classify_session_flags(2), None);
    }

    #[test]
    fn classify_other_desktop_name_is_locked() {
        // Citrix / RDP / custom desktops aren't accessible to our
        // user-context capture either; treat as Locked.
        assert_eq!(classify(true, "Winlogon"), LockState::Locked);
        assert_eq!(classify(true, "Disconnect"), LockState::Locked);
        assert_eq!(classify(true, "Citrix__1"), LockState::Locked);
        assert_eq!(classify(true, ""), LockState::Locked);
    }

    #[test]
    fn classify_is_case_sensitive_on_default() {
        // Win32 documents desktop name compares as case-sensitive.
        // "default" lower-case is NOT the same desktop as "Default";
        // treat as Locked rather than risk a false-unlocked that
        // sends bad capture frames.
        assert_eq!(classify(true, "default"), LockState::Locked);
        assert_eq!(classify(true, "DEFAULT"), LockState::Locked);
    }

    /// #1738 — the monitor ends with its SESSION, even while a consumer
    /// waits on `changed()`. That consumer keeps the channel open, so the
    /// receiver-count exit can never fire: before the fix the pair polled
    /// for the life of the daemon, once per session ever held.
    #[tokio::test]
    async fn the_monitor_ends_with_its_session_even_while_a_consumer_waits() {
        const TICK: Duration = Duration::from_millis(10);
        let until = tokio_util::sync::CancellationToken::new();
        let (rx, monitor) = spawn_monitor_with(
            at(TICK),
            stand_in::fresh(),
            until.clone(),
            system_arm(),
            observe,
        )
        .await;
        // The host-locked emitter's shape: parked on `changed()`, which
        // only ends when the sender (the monitor's) drops.
        let mut waiting = rx.clone();
        let consumer = tokio::spawn(async move { while waiting.changed().await.is_ok() {} });

        // Many polls later, with the handle still held: both alive — the
        // leak's precondition, and proof the monitor is really polling.
        tokio::time::sleep(TICK * 20).await;
        assert!(
            !monitor.is_finished(),
            "the monitor runs while its session lives"
        );
        assert!(!consumer.is_finished());

        until.cancel();
        tokio::time::timeout(TICK * 50, monitor)
            .await
            .expect("the monitor ends when its session does")
            .unwrap();
        tokio::time::timeout(TICK * 50, consumer)
            .await
            .expect("the consumer's wait ends once the sender is gone")
            .unwrap();
        // A late reader still reads the last state, never a panic.
        let _last = *rx.borrow();
    }

    /// The backstop still holds: with every receiver gone, the monitor
    /// ends on its own even if nobody cancels it.
    #[tokio::test]
    async fn the_monitor_also_ends_when_every_receiver_is_gone() {
        const TICK: Duration = Duration::from_millis(10);
        let until = tokio_util::sync::CancellationToken::new();
        let (rx, monitor) =
            spawn_monitor_with(at(TICK), stand_in::fresh(), until, system_arm(), observe).await;
        drop(rx);
        tokio::time::timeout(TICK * 50, monitor)
            .await
            .expect("no receiver left ⇒ the monitor ends")
            .unwrap();
    }

    #[test]
    fn poll_interval_is_500ms() {
        // Lock the cadence: too-fast burns CPU on every host with
        // an installed agent (forever); too-slow leaves a visible
        // freeze on lock that confuses operators.
        assert_eq!(POLL_INTERVAL, Duration::from_millis(500));
    }

    #[test]
    fn lock_state_round_trip() {
        // The PartialEq derive lets us compare LockState values in
        // the watch-channel send-only-on-change path. Pin the
        // contract: equal variants must compare equal.
        assert_eq!(LockState::Locked, LockState::Locked);
        assert_eq!(LockState::Unlocked, LockState::Unlocked);
        assert_ne!(LockState::Locked, LockState::Unlocked);
    }

    /// FR-97 P2d-1 — what each OS's lock hint tells the viewer about input:
    /// a Linux lock screen takes it (P3b's chip, unchanged); a Mac's is not
    /// measured, so it claims neither way.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[test]
    fn lock_screen_input_per_os() {
        let want = if cfg!(target_os = "linux") {
            "passes"
        } else {
            "unknown"
        };
        assert_eq!(LOCK_SCREEN_INPUT, want);
        assert_eq!(HINT_POLL, Duration::from_secs(2));
    }

    // ── FR-164: one lock state ──────────────────────────────────────────

    /// A stand-in for the input desktop's name where it must not be read.
    fn name_not_asked() -> NameSays {
        panic!("the input desktop's name was read where the session's own state answers")
    }

    /// The lock question as the session's own state answers it.
    fn session_says(state: LockState) -> ConsoleLock {
        answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| Session::Is(state),
            name_not_asked,
        )
    }

    /// The lock question when nothing can answer it.
    fn nothing_answers() -> ConsoleLock {
        answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| Session::Unread,
            || Desktop::ProbeError.says(|| true),
        )
    }

    fn seen(system: bool, desktop: LockState, console: ConsoleLock) -> Observed {
        Observed {
            desktop,
            console,
            system,
        }
    }

    /// AC1 — the session's own state answers first, whatever the
    /// input desktop's name would say, and the answer names its source.
    #[test]
    fn the_session_s_own_state_answers_before_the_desktop_name() {
        let locked = session_says(LockState::Locked);
        assert_eq!(locked.state(), Some(LockState::Locked));
        assert_eq!(locked.source(), Some(LockSource::Wts));
        assert_eq!(
            (locked.state_word(), locked.source_word()),
            ("locked", "wts")
        );
        assert!(locked.is_locked() && !locked.neither());
        let unlocked = session_says(LockState::Unlocked);
        assert_eq!(unlocked.state(), Some(LockState::Unlocked));
        assert_eq!(
            (unlocked.state_word(), unlocked.source_word()),
            ("unlocked", "wts")
        );
        assert!(!unlocked.is_locked() && !unlocked.neither());
        // A Mac's session states its own lock through its hint.
        let hint = answer(
            Reading::SessionFirst,
            LockSource::Hint,
            |_| Session::Is(LockState::Locked),
            name_not_asked,
        );
        assert_eq!(hint.source_word(), "hint");
    }

    /// AC1 — the input desktop's name answers only when the session's own
    /// state cannot: no session on the console, or a state WTS could not
    /// read. Each fallback names `source=desktop`.
    #[test]
    fn the_desktop_name_answers_only_when_the_session_s_state_cannot() {
        for said in [Session::NoConsole, Session::Unread] {
            for (desktop, want) in [
                (Desktop::Named("Default".into()), LockState::Unlocked),
                (Desktop::Named("Winlogon".into()), LockState::Locked),
                (Desktop::AccessDenied, LockState::Locked),
                (Desktop::NameUnread, LockState::Unlocked),
            ] {
                let got = answer(
                    Reading::SessionFirst,
                    LockSource::Wts,
                    |_| said,
                    || desktop.says(|| true),
                );
                assert_eq!(got.state(), Some(want), "{said:?} {desktop:?}");
                assert_eq!(got.source_word(), "desktop", "{said:?} {desktop:?}");
                assert_eq!(got.no_console_session(), said == Session::NoConsole);
                assert!(!got.neither());
            }
        }
    }

    /// AC1, D3 — neither answers: the session's own state cannot be read,
    /// and the input desktop's name cannot answer in its place, from a
    /// process off the interactive window station or after a failed probe.
    #[test]
    fn neither_answers_off_the_interactive_station_or_after_a_failed_probe() {
        for said in [Session::NoConsole, Session::Unread] {
            for (desktop, on_station) in [
                (Desktop::Named("Default".into()), false),
                (Desktop::Named("Winlogon".into()), false),
                (Desktop::AccessDenied, false),
                (Desktop::ProbeError, true),
            ] {
                let got = answer(
                    Reading::SessionFirst,
                    LockSource::Wts,
                    |_| said,
                    || desktop.says(|| on_station),
                );
                assert_eq!(got.state(), None, "{said:?} {desktop:?} {on_station}");
                assert!(got.neither() && !got.is_locked());
                assert_eq!((got.state_word(), got.source_word()), ("unknown", "none"));
                assert_eq!(got.no_console_session(), said == Session::NoConsole);
            }
        }
    }

    /// The input desktop's name reads as it always did: a refusal and a
    /// failed probe are `Locked`, an unread name is `Default`, wherever this
    /// process sits; and each read names what a line shows.
    #[test]
    fn the_desktop_name_reads_as_it_always_did() {
        for (desktop, state, name) in [
            (
                Desktop::Named("Default".into()),
                LockState::Unlocked,
                "Default",
            ),
            (
                Desktop::Named("Winlogon".into()),
                LockState::Locked,
                "Winlogon",
            ),
            (Desktop::AccessDenied, LockState::Locked, "<access-denied>"),
            (Desktop::ProbeError, LockState::Locked, "<probe-error>"),
            (Desktop::NameUnread, LockState::Unlocked, "Default"),
        ] {
            assert_eq!(desktop.state(), state, "{desktop:?}");
            assert_eq!(desktop.name(), name);
            for on_station in [false, true] {
                assert_eq!(desktop.says(|| on_station).before, state, "{desktop:?}");
            }
        }
    }

    /// AC5's unit half — the kill switch gives each caller exactly the
    /// reading it had before FR-164; on, every caller reads FR-164's.
    #[test]
    fn the_kill_switch_gives_each_caller_the_reading_it_had() {
        let all = [
            Caller::LockOnEnd,
            Caller::KeepBusy,
            Caller::Presence,
            Caller::Monitor,
            Caller::Consent,
            Caller::GpuCross,
        ];
        for caller in all {
            assert_eq!(
                reading_for(caller, true),
                Reading::SessionFirst,
                "{caller:?}"
            );
        }
        for caller in [
            Caller::LockOnEnd,
            Caller::KeepBusy,
            Caller::Presence,
            Caller::Monitor,
        ] {
            assert_eq!(
                reading_for(caller, false),
                Reading::DesktopName,
                "{caller:?}"
            );
        }
        assert_eq!(
            reading_for(Caller::Consent, false),
            Reading::SessionThenName
        );
        assert_eq!(reading_for(Caller::GpuCross, false), Reading::SessionOnly);
    }

    const ALL_CALLERS: [Caller; 6] = [
        Caller::LockOnEnd,
        Caller::KeepBusy,
        Caller::Presence,
        Caller::Monitor,
        Caller::Consent,
        Caller::GpuCross,
    ];

    /// FR-164 — WTS is asked about the session this device shows, by the
    /// daemon's one definition (`localapi::screen_session`): a per-user
    /// install used over Remote Desktop asks its own session, not the one at
    /// the console; the service in session 0 asks the console's. No session
    /// to ask reads as no console, and an own session that cannot be read as
    /// unread, so the input desktop's name answers where it can (D3).
    #[test]
    fn wts_is_asked_about_the_session_the_device_shows() {
        for (own, console, want) in [
            (Some(3), Some(1), ToAsk::Session(3)),
            (Some(1), Some(1), ToAsk::Session(1)),
            (Some(0), Some(1), ToAsk::Session(1)),
            (Some(0), None, ToAsk::NoConsole),
            (None, Some(1), ToAsk::Unread),
            (None, None, ToAsk::Unread),
        ] {
            assert_eq!(
                session_to_ask(Asked::Screen, own, console),
                want,
                "own {own:?}, console {console:?}"
            );
        }
        // Every caller's FR-164 reading hands the probe the screen's session:
        // with its own session 3 and the console's 1, WTS is asked about 3.
        for caller in ALL_CALLERS {
            let mut asked = None;
            let got = answer(
                reading_for(caller, true),
                LockSource::Wts,
                |a| {
                    asked = Some(a);
                    Session::Is(LockState::Locked)
                },
                name_not_asked,
            );
            assert_eq!(asked, Some(Asked::Screen), "{caller:?}");
            assert_eq!(
                asked.map(|a| session_to_ask(a, Some(3), Some(1))),
                Some(ToAsk::Session(3)),
                "{caller:?}"
            );
            assert_eq!(got.source_word(), "wts", "{caller:?}");
        }
    }

    /// FR-164 — under the kill switch each caller asks what it asked before:
    /// the consent notice and the cross-adapter trigger ask WTS about the
    /// console session, as before FR-164, whatever session this device
    /// shows; the others do not ask WTS.
    #[test]
    fn under_the_switch_consent_asks_about_the_console_session() {
        for caller in [Caller::Consent, Caller::GpuCross] {
            let mut asked = None;
            answer(
                reading_for(caller, false),
                LockSource::Wts,
                |a| {
                    asked = Some(a);
                    Session::Unread
                },
                || Desktop::Named("Default".into()).says(|| true),
            );
            assert_eq!(asked, Some(Asked::Console), "{caller:?}");
        }
        for (own, console, want) in [
            (Some(3), Some(1), ToAsk::Session(1)),
            (Some(0), Some(1), ToAsk::Session(1)),
            (None, Some(1), ToAsk::Session(1)),
            (Some(3), None, ToAsk::NoConsole),
        ] {
            assert_eq!(
                session_to_ask(Asked::Console, own, console),
                want,
                "own {own:?}, console {console:?}"
            );
        }
        for caller in [
            Caller::LockOnEnd,
            Caller::KeepBusy,
            Caller::Presence,
            Caller::Monitor,
        ] {
            assert_eq!(reading_for(caller, false).asks(), None, "{caller:?}");
        }
    }

    /// The kill switch resolves in one place: the environment when set, then
    /// the device's `lock_from_session`, then on. Every row of the table: the
    /// variable unset, on and off, against the key true, false and unset.
    /// FR-164 P2a — and its own switch, `lock_one_flight`, the same way.
    #[test]
    fn the_switch_reads_the_environment_then_the_device_then_on() {
        type Setting = fn(Option<&str>, Option<bool>) -> bool;
        let settings: [(&str, Setting); 2] = [
            ("lock_from_session", from_session_setting),
            ("lock_one_flight", one_flight_setting),
        ];
        for (key, setting) in settings {
            for (env, device, want) in [
                (None, None, true),
                (None, Some(true), true),
                (None, Some(false), false),
                (Some("1"), None, true),
                (Some("1"), Some(true), true),
                (Some("1"), Some(false), true),
                (Some("0"), None, false),
                (Some("0"), Some(true), false),
                (Some("0"), Some(false), false),
            ] {
                assert_eq!(
                    setting(env, device),
                    want,
                    "{key}: env {env:?}, device {device:?}"
                );
            }
            // Each spelling of off turns it off; anything else set reads on.
            for off in ["0", "false", " OFF ", "no", "off"] {
                assert!(!setting(Some(off), Some(true)), "{key}: {off:?}");
            }
            for on in ["1", "true", "yes", "on"] {
                assert!(setting(Some(on), Some(false)), "{key}: {on:?}");
            }
        }
    }

    /// Under the kill switch the input desktop's name answers as it always
    /// did, wherever this process sits, and WTS is not asked; the consent
    /// notice and the cross-adapter trigger read what each read before.
    #[test]
    fn under_the_switch_each_caller_reads_as_it_did_before() {
        let wts_not_asked = |_: Asked| -> Session { panic!("WTS was asked under the kill switch") };
        for (desktop, want) in [
            (Desktop::Named("Default".into()), LockState::Unlocked),
            (Desktop::Named("Winlogon".into()), LockState::Locked),
            (Desktop::ProbeError, LockState::Locked),
        ] {
            let got = answer(Reading::DesktopName, LockSource::Wts, wts_not_asked, || {
                desktop.says(|| false)
            });
            assert_eq!(got.state(), Some(want), "{desktop:?}");
            assert_eq!(got.source_word(), "desktop");
        }
        // The consent notice: WTS, then the name as it always read.
        let got = answer(
            Reading::SessionThenName,
            LockSource::Wts,
            |_| Session::Unread,
            || Desktop::ProbeError.says(|| false),
        );
        assert_eq!(got.state(), Some(LockState::Locked));
        // The cross-adapter trigger: WTS alone, so no answer is not
        // "neither", and it goes on to its own desktop question.
        let got = answer(
            Reading::SessionOnly,
            LockSource::Wts,
            |_| Session::Unread,
            name_not_asked,
        );
        assert_eq!(got.state(), None);
        assert!(!got.neither());
    }

    /// D5 — the callers whose question includes a secure desktop: the
    /// console unlocked with input on another desktop reads held, and the
    /// desktop decided.
    #[test]
    fn the_console_unlocked_with_input_on_another_desktop_reads_held_by_the_desktop() {
        let got = locked_or_secure(session_says(LockState::Unlocked), || false);
        assert_eq!(got.held(), Some(true));
        assert_eq!(
            (got.state_word(), got.source_word()),
            ("secure_desktop", "desktop")
        );
        let free = locked_or_secure(session_says(LockState::Unlocked), || true);
        assert_eq!(free.held(), Some(false));
        assert_eq!((free.state_word(), free.source_word()), ("unlocked", "wts"));
    }

    /// A lock the session reports holds whatever the input desktop says, and
    /// the desktop is not asked; an answer the desktop's name gave is not
    /// asked again; nothing answering reads `None`.
    #[test]
    fn a_lock_the_session_reports_holds_whatever_the_desktop_says() {
        let not_asked = || -> bool { panic!("the desktop question was asked") };
        let got = locked_or_secure(session_says(LockState::Locked), not_asked);
        assert_eq!(got.held(), Some(true));
        assert_eq!((got.state_word(), got.source_word()), ("locked", "wts"));
        let by_name = answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| Session::Unread,
            || Desktop::Named("Default".into()).says(|| true),
        );
        assert_eq!(locked_or_secure(by_name, not_asked).held(), Some(false));
        let got = locked_or_secure(nothing_answers(), not_asked);
        assert_eq!(got.held(), None);
        assert_eq!((got.state_word(), got.source_word()), ("unknown", "none"));
        // Off Windows, the session's hint.
        assert_eq!(LockedOrSecure::hint(true).held(), Some(true));
        assert_eq!(LockedOrSecure::hint(false).held(), Some(false));
        assert_eq!(LockedOrSecure::hint(false).source_word(), "hint");
        assert_eq!(LockedOrSecure::UNREAD.state_word(), "unknown");
    }

    /// The stand-ins the callers' cells read say what they name.
    #[test]
    fn the_stand_ins_read_as_their_sources_give_them() {
        assert_eq!(stand_in::wts(LockState::Locked).held(), Some(true));
        assert_eq!(stand_in::wts(LockState::Unlocked).held(), Some(false));
        assert_eq!(stand_in::secure_desktop().held(), Some(true));
        assert_eq!(stand_in::secure_desktop().source_word(), "desktop");
        assert_eq!(stand_in::nothing(true).held(), None);
        assert!(stand_in::nothing(true).lock.no_console_session());
        assert!(!stand_in::nothing(false).lock.no_console_session());
    }

    /// D1 — a User worker holds (the overlay, the input hold) while the
    /// console is locked or input is not on its desktop, a failed probe
    /// included; its chip is what holds it.
    #[test]
    fn a_user_worker_holds_on_a_lock_or_a_desktop_it_cannot_reach() {
        use LockState::{Locked, Unlocked};
        for (desktop, console, holds, source) in [
            (Unlocked, session_says(Locked), true, "wts"),
            (Locked, session_says(Unlocked), true, "desktop"),
            (Locked, session_says(Locked), true, "wts"),
            (Unlocked, session_says(Unlocked), false, ""),
            (Locked, nothing_answers(), true, "desktop"),
            (Unlocked, nothing_answers(), false, ""),
        ] {
            let s = seen(false, desktop, console);
            assert_eq!(s.holds(), holds, "{s:?}");
            assert_eq!(s.chip(), holds, "{s:?}");
            if holds {
                assert_eq!(s.hold_source(), source, "{s:?}");
            }
        }
    }

    /// D1 — the SystemContext arm never holds, and its chip reads the lock
    /// question alone: a UAC prompt is not a lock.
    #[test]
    fn the_system_arm_never_holds_and_its_chip_reads_the_lock_alone() {
        use LockState::{Locked, Unlocked};
        for (desktop, console, chip) in [
            (Unlocked, session_says(Locked), true),
            (Locked, session_says(Locked), true),
            (Locked, session_says(Unlocked), false),
            (Locked, nothing_answers(), false),
            (Unlocked, session_says(Unlocked), false),
        ] {
            let s = seen(true, desktop, console);
            assert!(!s.holds(), "{s:?}");
            assert_eq!(s.chip(), chip, "{s:?}");
        }
    }

    /// D1 — an edge of either reading keyframes, in both arms: the desktop's
    /// alone (under SystemContext, a UAC prompt), and the lock question's
    /// alone. A source that changes under the same state is no edge.
    #[test]
    fn an_edge_of_either_reading_keyframes_in_both_arms() {
        use LockState::{Locked, Unlocked};
        let by_name = answer(
            Reading::SessionFirst,
            LockSource::Wts,
            |_| Session::Unread,
            || Desktop::Named("Default".into()).says(|| true),
        );
        for system in [false, true] {
            let calm = seen(system, Unlocked, session_says(Unlocked));
            let desktop_only = seen(system, Locked, session_says(Unlocked));
            let lock_only = seen(system, Unlocked, session_says(Locked));
            assert!(desktop_only.keyframe_edge(calm), "system={system}");
            assert!(calm.keyframe_edge(desktop_only), "system={system}");
            assert!(lock_only.keyframe_edge(calm), "system={system}");
            assert!(calm.keyframe_edge(lock_only), "system={system}");
            assert!(!calm.keyframe_edge(calm));
            assert!(!seen(system, Unlocked, by_name).keyframe_edge(calm));
        }
    }

    /// D1 — a display-match request refused as `locked` while input was on a
    /// secure desktop over an unlocked console is decided again when input
    /// is back on the desktop, in both arms; and at a lock's own end. A
    /// request still held is not.
    #[test]
    fn a_request_refused_on_a_secure_desktop_is_decided_again_when_it_is_gone() {
        use LockState::{Locked, Unlocked};
        for system in [false, true] {
            let secure = seen(system, Locked, session_says(Unlocked));
            let locked = seen(system, Locked, session_says(Locked));
            let back = seen(system, Unlocked, session_says(Unlocked));
            assert!(secure.presence_holds() && locked.presence_holds());
            assert!(!back.presence_holds());
            assert!(back.presence_released_since(secure), "system={system}");
            assert!(back.presence_released_since(locked), "system={system}");
            assert!(!secure.presence_released_since(locked), "still held");
            assert!(!back.presence_released_since(back));
            assert!(!secure.presence_released_since(back), "a rising edge");
        }
    }

    /// D1, D3 — what presence reads, from the monitor's poll, is what it
    /// decides on: a lock nothing could read holds, and so does a failed
    /// probe; under the kill switch, the input desktop's name alone.
    #[test]
    fn the_monitor_reads_what_presence_reads() {
        use LockState::{Locked, Unlocked};
        for system in [false, true] {
            assert!(seen(system, Unlocked, nothing_answers()).presence_holds());
            assert!(seen(system, Unlocked, session_says(Locked)).presence_holds());
            for (desktop, holds) in [
                (Desktop::Named("Winlogon".into()), true),
                (Desktop::Named("Default".into()), false),
            ] {
                let console = answer(
                    Reading::DesktopName,
                    LockSource::Wts,
                    |_| unreachable!("WTS is not asked under the kill switch"),
                    || desktop.says(|| false),
                );
                assert_eq!(
                    seen(system, desktop.state(), console).presence_holds(),
                    holds
                );
            }
        }
    }

    /// D1 — under the kill switch every row reads the input desktop's name,
    /// in both arms, as before FR-164.
    #[test]
    fn under_the_switch_every_row_reads_the_desktop_name() {
        let wts_not_asked = |_: Asked| -> Session { panic!("WTS was asked under the kill switch") };
        for (desktop, want) in [
            (Desktop::Named("Winlogon".into()), true),
            (Desktop::AccessDenied, true),
            (Desktop::Named("Default".into()), false),
        ] {
            let console = answer(Reading::DesktopName, LockSource::Wts, wts_not_asked, || {
                desktop.says(|| false)
            });
            let user = seen(false, desktop.state(), console);
            assert_eq!(
                (user.holds(), user.chip(), user.console_locked()),
                (want, want, want),
                "{desktop:?}"
            );
            let system = seen(true, desktop.state(), console);
            assert_eq!((system.chip(), system.console_locked()), (want, want));
            assert!(!system.holds());
        }
    }

    /// Off Windows the monitor reads nothing: nothing holds and no chip shows,
    /// whatever a Mac's lock hint says (`docs/remote-control.md` §5.1d).
    #[cfg(not(target_os = "windows"))]
    #[test]
    fn off_windows_the_monitor_reads_nothing() {
        let (s, name) = observe(system_arm());
        assert!(!s.holds() && !s.chip() && !s.console_locked() && !s.desktop_locked());
        assert_eq!(s.console, ConsoleLock::UNREAD);
        assert_eq!(name, "Default");
    }

    /// A stand-in probe's calm reading: input on `Default`, the session
    /// unlocked.
    fn calm(system: bool) -> (Observed, String) {
        let row = seen(
            system,
            LockState::Unlocked,
            session_says(LockState::Unlocked),
        );
        (row, "Default".to_string())
    }

    /// The cells' pace: a read `every` so often, bounded far past any
    /// stand-in's wait, no longer wait after a read that panicked, and each
    /// read on its kind's reader, on every OS.
    fn at(every: Duration) -> Pace {
        Pace {
            every,
            bound: stand_in::WITHIN * 2,
            after_a_panic: every,
            sharing: stand_in::SHARED,
            inline: false,
        }
    }

    /// A capture of this cell's log lines, kept while the cell reads. On a
    /// current-thread runtime the monitor's task logs on the cell's thread.
    fn hear() -> (roomler_log_capture::Captured, roomler_log_capture::Scope) {
        let heard = roomler_log_capture::Captured::default();
        let scope = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        (heard, scope)
    }

    /// The monitor on a stand-in probe whose read `n` (0: the first read, 1:
    /// the first poll) waits at a gate that only a task on this runtime
    /// opens: whether that read was let through.
    async fn the_gated_read_is_let_through(n: usize) -> bool {
        const TICK: Duration = Duration::from_millis(10);
        let (gate, keeper) = stand_in::Gate::kept_by_a_task();
        let (said, mut heard) = tokio::sync::mpsc::unbounded_channel();
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let probe = move |system: bool| {
            if reads.fetch_add(1, Ordering::Relaxed) == n {
                let _ = said.send(gate.wait());
            }
            calm(system)
        };
        let until = tokio_util::sync::CancellationToken::new();
        let (_rx, monitor) =
            spawn_monitor_with(at(TICK), stand_in::fresh(), until.clone(), false, probe).await;
        let through = tokio::time::timeout(stand_in::WITHIN * 2, heard.recv())
            .await
            .expect("the gated read ran")
            .expect("it says whether it was let through");
        until.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
        keeper.abort();
        through
    }

    /// FR-164 — the monitor's first read runs off the runtime's threads: it
    /// asks WTS, a call into the session manager, and a slow answer must
    /// park no runtime worker thread.
    #[tokio::test(flavor = "current_thread")]
    async fn the_monitor_s_first_read_runs_off_the_runtime_s_threads() {
        assert!(
            the_gated_read_is_let_through(0).await,
            "the monitor's first read ran on a runtime thread: no other task could run while it waited"
        );
    }

    /// FR-164 — and so does each poll's reading.
    #[tokio::test(flavor = "current_thread")]
    async fn a_poll_s_reading_runs_off_the_runtime_s_threads() {
        assert!(
            the_gated_read_is_let_through(1).await,
            "a poll's reading ran on a runtime thread: no other task could run while it waited"
        );
    }

    /// FR-164 — a reading whose probe panicked is a failed probe's (D1), and
    /// the monitor goes on: the next reading that returns is sent as usual.
    #[tokio::test(flavor = "current_thread")]
    async fn a_reading_that_panics_is_a_failed_probe_and_the_monitor_goes_on() {
        const TICK: Duration = Duration::from_millis(20);
        let reads = std::sync::atomic::AtomicUsize::new(0);
        let probe = move |system: bool| {
            if reads.fetch_add(1, Ordering::Relaxed) == 1 {
                panic!("a stand-in probe that panics");
            }
            calm(system)
        };
        let until = tokio_util::sync::CancellationToken::new();
        let (mut rx, monitor) =
            spawn_monitor_with(at(TICK), stand_in::fresh(), until.clone(), false, probe).await;
        assert_eq!(*rx.borrow(), calm(false).0);
        tokio::time::timeout(stand_in::WITHIN, rx.changed())
            .await
            .expect("the failed reading is a transition")
            .unwrap();
        let failed = *rx.borrow();
        assert_eq!(failed.desktop, failed_read(false).0.desktop, "{failed:?}");
        assert_eq!(failed.holds(), cfg!(target_os = "windows"), "{failed:?}");
        tokio::time::timeout(stand_in::WITHIN, rx.changed())
            .await
            .expect("the monitor polls on after it")
            .unwrap();
        assert_eq!(*rx.borrow(), calm(false).0);
        assert!(!monitor.is_finished());
        until.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
    }

    /// FR-164 — a failed reading is D1's row for a failed probe on Windows: a
    /// User worker holds on its desktop reading, and the SystemContext arm
    /// holds nothing. Off Windows the monitor reads nothing.
    #[test]
    fn a_failed_reading_is_the_probe_error_row() {
        let (user, name) = failed_read(false);
        let (system, _) = failed_read(true);
        assert!(!system.holds(), "{system:?}");
        if cfg!(target_os = "windows") {
            assert!(
                user.holds() && user.chip() && user.desktop_locked(),
                "{user:?}"
            );
            assert_eq!(user.hold_source(), "desktop");
            assert_eq!(name, "<probe-error>");
        } else {
            assert!(!user.holds() && !user.chip(), "{user:?}");
            assert_eq!(name, "Default");
        }
    }

    /// FR-164 — the session's start awaits the monitor's first read inside
    /// the signalling loop, so that wait is bounded: a first read that does
    /// not return within its bound starts the monitor on a failed probe's row,
    /// with one WARN that names the bound and the caller, and is left to
    /// finish on its own. FR-164 P2a — so with P2a's kill switch on or off:
    /// on, its polls wait on that read, and take its answer once it returns;
    /// off, each poll reads its own, as before P2a.
    #[tokio::test(flavor = "current_thread")]
    async fn a_first_read_past_its_bound_starts_the_monitor_on_a_failed_probe() {
        const TICK: Duration = Duration::from_millis(20);
        for sharing in [stand_in::SHARED, stand_in::OWN] {
            let (heard, _log) = hear();
            let (stuck, let_go) = stand_in::Stuck::new();
            let reads = std::sync::atomic::AtomicUsize::new(0);
            let probe = move |system: bool| {
                if reads.fetch_add(1, Ordering::Relaxed) == 0 {
                    stuck.wait();
                }
                calm(system)
            };
            let pace = Pace {
                bound: Duration::from_millis(100),
                sharing,
                ..at(TICK)
            };
            let until = tokio_util::sync::CancellationToken::new();
            let (mut rx, monitor) = tokio::time::timeout(
                stand_in::WITHIN,
                spawn_monitor_with(pace, stand_in::fresh(), until.clone(), false, probe),
            )
            .await
            .expect("the monitor started within its bound, though its first read did not return");
            // What the switch another module's cell flips leaves alone: the
            // desktop reading, and what holds.
            let started = *rx.borrow();
            assert_eq!(started.desktop, failed_read(false).0.desktop, "{started:?}");
            assert_eq!(started.holds(), cfg!(target_os = "windows"), "{started:?}");
            let text = heard.text();
            assert_eq!(
                text.matches("first lock reading did not return within its bound")
                    .count(),
                1,
                "{text}"
            );
            assert!(
                text.contains("bound_ms=100") && text.contains("caller=Monitor"),
                "{text}"
            );
            let_go.send(()).expect("the first read waits");
            tokio::time::timeout(stand_in::WITHIN, rx.changed())
                .await
                .expect("a poll's reading answers")
                .unwrap();
            assert_eq!(*rx.borrow(), calm(false).0);
            until.cancel();
            tokio::time::timeout(stand_in::WITHIN, monitor)
                .await
                .expect("the monitor ends with its session")
                .unwrap();
        }
    }

    /// FR-164 — a poll's read in flight longer than its bound WARNs once, and
    /// the poll waits on for it: it starts no second read, and goes on when
    /// the read returns.
    #[tokio::test(flavor = "current_thread")]
    async fn a_poll_s_read_past_its_bound_warns_once_and_the_poll_waits_for_it() {
        const TICK: Duration = Duration::from_millis(10);
        const BOUND: Duration = Duration::from_millis(50);
        const SAID: &str = "has been in flight longer than its bound";
        let (heard, _log) = hear();
        let (stuck, let_go) = stand_in::Stuck::new();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&reads);
        let probe = move |system: bool| {
            if counted.fetch_add(1, Ordering::Relaxed) == 1 {
                stuck.wait();
            }
            calm(system)
        };
        let pace = Pace {
            bound: BOUND,
            ..at(TICK)
        };
        let until = tokio_util::sync::CancellationToken::new();
        let (_rx, monitor) =
            spawn_monitor_with(pace, stand_in::fresh(), until.clone(), false, probe).await;
        tokio::time::timeout(stand_in::WITHIN, async {
            while !heard.text().contains(SAID) {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("a poll's read past its bound WARNs");
        tokio::time::timeout(stand_in::WITHIN, async {
            while reads.load(Ordering::Relaxed) < 2 {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("the poll's read enters the probe");
        // Several bounds on, the read is still in flight.
        tokio::time::sleep(BOUND * 4).await;
        let text = heard.text();
        assert_eq!(text.matches(SAID).count(), 1, "{text}");
        assert!(
            text.contains("bound_ms=50") && text.contains("caller=Monitor"),
            "{text}"
        );
        assert_eq!(
            reads.load(Ordering::Relaxed),
            2,
            "the poll started a second read while one was in flight"
        );
        let_go.send(()).expect("the stuck read waits");
        tokio::time::timeout(stand_in::WITHIN, async {
            while reads.load(Ordering::Relaxed) < 3 {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("the poll goes on once the read returns");
        until.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
    }

    /// FR-164 — the slow-read WARN is said once per run of slow reads: a
    /// second poll in a row whose read is past its bound says nothing, and a
    /// read that returns within its bound ends the run, so the next slow one
    /// says it again.
    #[tokio::test(flavor = "current_thread")]
    async fn slow_reads_in_a_row_warn_once_and_a_read_in_time_ends_the_run() {
        const TICK: Duration = Duration::from_millis(10);
        // A read that returns at once is within it, however busy the host.
        const BOUND: Duration = Duration::from_secs(1);
        const SAID: &str = "has been in flight longer than its bound";
        let (heard, _log) = hear();
        let (stuck, let_go) = stand_in::Stuck::new();
        let reads = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = std::sync::Arc::clone(&reads);
        // Read 0 is the first, before the polls. Polls 1 and 2 are a run of
        // slow reads, 3 to 5 return at once, and 6 is slow again.
        let probe = move |system: bool| {
            if matches!(counted.fetch_add(1, Ordering::Relaxed), 1 | 2 | 6) {
                stuck.wait();
            }
            calm(system)
        };
        let pace = Pace {
            bound: BOUND,
            ..at(TICK)
        };
        let until = tokio_util::sync::CancellationToken::new();
        let (_rx, monitor) =
            spawn_monitor_with(pace, stand_in::fresh(), until.clone(), false, probe).await;
        let said = || heard.text().matches(SAID).count();
        async fn by(done: impl Fn() -> bool, what: &str) {
            tokio::time::timeout(stand_in::WITHIN, async {
                while !done() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap_or_else(|_| panic!("{what}"));
        }
        by(|| said() == 1, "the first slow read WARNs").await;
        let_go.send(()).expect("the first slow read waits");
        by(|| reads.load(Ordering::Relaxed) == 3, "the next poll reads").await;
        // The second slow read in a row, two bounds on: no second WARN.
        tokio::time::sleep(BOUND * 2).await;
        assert_eq!(said(), 1, "{}", heard.text());
        let_go.send(()).expect("the second slow read waits");
        by(
            || said() == 2,
            "a slow read after a read within its bound WARNs again",
        )
        .await;
        let_go.send(()).expect("the third slow read waits");
        until.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
    }

    /// FR-164 — a probe that keeps panicking does not panic at every poll:
    /// after a read whose probe panicked the next waits its own while, the
    /// row stays a failed probe's, and the run of them WARNs once.
    #[tokio::test(flavor = "current_thread")]
    async fn a_probe_that_keeps_panicking_is_read_again_only_after_a_wait() {
        const TICK: Duration = Duration::from_millis(5);
        const AFTER: Duration = Duration::from_millis(150);
        let (heard, _log) = hear();
        let reads = std::sync::Arc::new(std::sync::Mutex::new(Vec::<std::time::Instant>::new()));
        let stamped = std::sync::Arc::clone(&reads);
        let probe = move |_system: bool| -> (Observed, String) {
            stamped
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push(std::time::Instant::now());
            panic!("a stand-in probe that keeps panicking")
        };
        let pace = Pace {
            after_a_panic: AFTER,
            ..at(TICK)
        };
        let until = tokio_util::sync::CancellationToken::new();
        let (rx, monitor) =
            spawn_monitor_with(pace, stand_in::fresh(), until.clone(), false, probe).await;
        tokio::time::timeout(stand_in::WITHIN, async {
            while reads.lock().unwrap_or_else(|p| p.into_inner()).len() < 3 {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("the monitor reads again after its wait");
        let times = reads.lock().unwrap_or_else(|p| p.into_inner()).clone();
        for pair in times.windows(2) {
            assert!(
                pair[1] - pair[0] >= AFTER,
                "a probe that panicked was read again {:?} after",
                pair[1] - pair[0]
            );
        }
        let held = *rx.borrow();
        assert_eq!(held.desktop, failed_read(false).0.desktop, "{held:?}");
        assert_eq!(held.holds(), cfg!(target_os = "windows"), "{held:?}");
        let text = heard.text();
        assert_eq!(
            text.matches("a lock reading did not return").count(),
            1,
            "{text}"
        );
        until.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
    }

    /// FR-164 P2a — a stand-in read that counts each time it is entered, and
    /// does not return until its cell lets `stuck` go.
    fn held_up<T: Send + 'static>(
        entered: &Arc<std::sync::atomic::AtomicUsize>,
        stuck: &Arc<stand_in::Stuck>,
        answer: T,
    ) -> impl FnOnce() -> T + Send + 'static {
        let (entered, stuck) = (Arc::clone(entered), Arc::clone(stuck));
        move || {
            entered.fetch_add(1, Ordering::Relaxed);
            stuck.wait();
            answer
        }
    }

    /// Wait until `done`, [`stand_in::WITHIN`] at most.
    async fn until(done: impl Fn() -> bool, what: &str) {
        tokio::time::timeout(stand_in::WITHIN, async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{what}"));
    }

    /// [`until`], for a cell on a thread of its own.
    fn until_here(done: impl Fn() -> bool, what: &str) {
        let deadline = std::time::Instant::now() + stand_in::WITHIN;
        while !done() {
            assert!(std::time::Instant::now() < deadline, "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// FR-164 P2a — each caller is a kind of its own.
    #[test]
    fn each_caller_is_a_kind_of_its_own() {
        let mut kinds = [
            Caller::LockOnEnd,
            Caller::KeepBusy,
            Caller::Presence,
            Caller::Monitor,
            Caller::Consent,
            Caller::GpuCross,
        ]
        .map(Caller::kind);
        kinds.sort_unstable();
        assert_eq!(kinds, [0, 1, 2, 3, 4, 5]);
        assert_eq!(kinds.len(), KINDS);
    }

    /// FR-164 P2a — a caller past its bound, or whose read's probe panicked,
    /// reads nothing answered: D3's `source=none`, which the cross-adapter
    /// trigger reads as a wait and keep busy, presence and `auto` as locked.
    #[test]
    fn a_read_past_its_bound_reads_as_nothing_answered() {
        let lock = ConsoleLock::NOTHING;
        assert!(lock.neither() && !lock.is_locked() && !lock.no_console_session());
        assert_eq!((lock.state_word(), lock.source_word()), ("unknown", "none"));
        let read = LockedOrSecure::NOTHING;
        assert_eq!(read.held(), None);
        assert_eq!((read.state_word(), read.source_word()), ("unknown", "none"));
    }

    /// FR-164 P2a (AC8) — a WTS that does not answer leaves one read in flight
    /// per kind, whatever the number of callers: eight sessions' monitors,
    /// eight callers on threads of their own and eight on the runtime enter
    /// their kind's probe once per kind, on one reader per kind, and each
    /// caller answers within its bound as nothing answered. Let go, each read
    /// finishes on its own and frees its kind.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_wts_that_does_not_answer_leaves_one_read_in_flight_per_kind() {
        const N: usize = 8;
        const BOUND: Duration = Duration::from_millis(200);
        // Far inside what a caller would wait without its bound.
        const SLACK: Duration = Duration::from_secs(2);
        let (stuck, let_go) = stand_in::Stuck::new();
        let stuck = Arc::new(stuck);
        let entered: [Arc<std::sync::atomic::AtomicUsize>; 3] = Default::default();
        let monitors = stand_in::fresh::<(Observed, String)>();
        let threads = stand_in::fresh::<ConsoleLock>();
        let tasks = stand_in::fresh::<ConsoleLock>();
        let probe = {
            let (entered, stuck) = (Arc::clone(&entered[0]), Arc::clone(&stuck));
            move |system: bool| {
                entered.fetch_add(1, Ordering::Relaxed);
                stuck.wait();
                calm(system)
            }
        };
        let pace = Pace {
            bound: BOUND,
            ..at(Duration::from_millis(20))
        };
        let until_end = tokio_util::sync::CancellationToken::new();
        let mut sessions = tokio::task::JoinSet::new();
        for _ in 0..N {
            let (probe, until_end) = (probe.clone(), until_end.clone());
            sessions.spawn(async move {
                let began = std::time::Instant::now();
                let started = spawn_monitor_with(pace, monitors, until_end, false, probe).await;
                (started, began.elapsed())
            });
        }
        let on_threads: Vec<_> = (0..N)
            .map(|_| {
                let read = held_up(&entered[1], &stuck, session_says(LockState::Unlocked));
                std::thread::spawn(move || {
                    let began = std::time::Instant::now();
                    let came = read_here(
                        threads,
                        stand_in::SHARED,
                        Caller::Presence,
                        BOUND,
                        Warns::Once,
                        read,
                    );
                    (came, began.elapsed())
                })
            })
            .collect();
        let mut on_runtime = tokio::task::JoinSet::new();
        for _ in 0..N {
            let read = held_up(&entered[2], &stuck, session_says(LockState::Unlocked));
            on_runtime.spawn(async move {
                let began = std::time::Instant::now();
                let came = read_soon(
                    tasks,
                    stand_in::SHARED,
                    Caller::Consent,
                    BOUND,
                    Warns::Once,
                    read,
                )
                .await;
                (came, began.elapsed())
            });
        }
        let mut handles = Vec::new();
        while let Some(joined) = sessions.join_next().await {
            let ((rx, monitor), took) = joined.unwrap();
            let started = *rx.borrow();
            assert_eq!(started.desktop, failed_read(false).0.desktop, "{started:?}");
            assert!(took < BOUND + SLACK, "a monitor started {took:?} on");
            handles.push((rx, monitor));
        }
        for thread in on_threads {
            let (came, took) = thread.join().unwrap();
            assert_eq!(came, Came::Late);
            assert!(
                took < BOUND + SLACK,
                "a caller on a thread answered {took:?} on"
            );
        }
        while let Some(joined) = on_runtime.join_next().await {
            let (came, took) = joined.unwrap();
            assert_eq!(came, Came::Late);
            assert!(
                took < BOUND + SLACK,
                "a caller on the runtime answered {took:?} on"
            );
        }
        // Each kind's reader entered its probe...
        until(
            || entered.iter().all(|e| e.load(Ordering::Relaxed) >= 1),
            "each kind's reader enters its probe",
        )
        .await;
        // ...and the monitors' polls joined the read in flight too.
        tokio::time::sleep(BOUND * 2).await;
        let counts = entered.each_ref().map(|e| e.load(Ordering::Relaxed));
        assert_eq!(counts, [1, 1, 1], "one read in flight per kind");
        assert_eq!(
            [monitors.readers(), threads.readers(), tasks.readers()],
            [1, 1, 1],
            "one reader per kind"
        );
        assert!(monitors.in_flight() && threads.in_flight() && tasks.in_flight());
        assert_eq!(
            [monitors.parked(), threads.parked(), tasks.parked()],
            [0, 0, 0]
        );
        until_end.cancel();
        drop(let_go);
        until(
            || !monitors.in_flight() && !threads.in_flight() && !tasks.in_flight(),
            "each read, let go, frees its kind",
        )
        .await;
        for (_rx, monitor) in handles {
            tokio::time::timeout(stand_in::WITHIN, monitor)
                .await
                .expect("the monitor ends with its session")
                .unwrap();
        }
    }

    /// FR-164 P2a — the callers that join a read in flight take its answer:
    /// eight on threads of their own and eight on the runtime enter the probe
    /// once and all read what it answered, none of them failed. Two monitors
    /// of different arms that join one read each read it as their own arm: a
    /// User worker holds on a locked reading, the SystemContext arm never
    /// does. The read is let go only once every caller holds it: each is
    /// counted as it is handed the read ([`Slot::callers`]).
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn joiners_take_the_answer_of_the_one_read_in_flight() {
        const N: usize = 8;
        let (stuck, let_go) = stand_in::Stuck::new();
        let stuck = Arc::new(stuck);
        let entered: [Arc<std::sync::atomic::AtomicUsize>; 2] = Default::default();
        let slot = stand_in::fresh::<ConsoleLock>();
        let monitors = stand_in::fresh::<(Observed, String)>();
        let locked = session_says(LockState::Locked);
        let on_threads: Vec<_> = (0..N)
            .map(|_| {
                let read = held_up(&entered[0], &stuck, locked);
                std::thread::spawn(move || {
                    read_here(
                        slot,
                        stand_in::SHARED,
                        Caller::Presence,
                        stand_in::WITHIN * 2,
                        Warns::Once,
                        read,
                    )
                })
            })
            .collect();
        let mut on_runtime = tokio::task::JoinSet::new();
        for _ in 0..N {
            let read = held_up(&entered[0], &stuck, locked);
            on_runtime.spawn(read_soon(
                slot,
                stand_in::SHARED,
                Caller::Presence,
                stand_in::WITHIN * 2,
                Warns::Once,
                read,
            ));
        }
        let probe = {
            let (entered, stuck) = (Arc::clone(&entered[1]), Arc::clone(&stuck));
            move |system: bool| {
                entered.fetch_add(1, Ordering::Relaxed);
                stuck.wait();
                let row = seen(system, LockState::Locked, session_says(LockState::Locked));
                (row, "Winlogon".to_string())
            }
        };
        let until_end = tokio_util::sync::CancellationToken::new();
        let mut arms = tokio::task::JoinSet::new();
        // No poll within the cell: only the first reads read.
        let pace = at(stand_in::WITHIN * 4);
        for system in [false, true] {
            let (probe, until_end) = (probe.clone(), until_end.clone());
            arms.spawn(async move {
                let started = spawn_monitor_with(pace, monitors, until_end, system, probe).await;
                (system, started)
            });
        }
        until(
            || slot.callers() == 2 * N && monitors.callers() == 2,
            "every caller joins the read in flight",
        )
        .await;
        // The stuck reads wait on one receiver in turn: each send lets one go.
        let_go.send(()).expect("a read waits");
        let_go.send(()).expect("the other read waits");
        for thread in on_threads {
            assert_eq!(thread.join().unwrap(), Came::Answer(locked));
        }
        while let Some(came) = on_runtime.join_next().await {
            assert_eq!(came.unwrap(), Came::Answer(locked));
        }
        let mut ends = Vec::new();
        while let Some(joined) = arms.join_next().await {
            let (system, (rx, monitor)) = joined.unwrap();
            let row = *rx.borrow();
            assert_eq!(row.system, system, "{row:?}");
            assert_eq!(row.holds(), !system, "{row:?}");
            assert!(row.console_locked(), "{row:?}");
            ends.push(monitor);
        }
        let counts = entered.each_ref().map(|e| e.load(Ordering::Relaxed));
        assert_eq!(counts, [1, 1], "the joiners entered no probe of their own");
        assert_eq!([slot.readers(), monitors.readers()], [1, 1]);
        until_end.cancel();
        for monitor in ends {
            tokio::time::timeout(stand_in::WITHIN, monitor)
                .await
                .expect("the monitor ends with its session")
                .unwrap();
        }
    }

    /// FR-164 P2a — a read whose probe panics answers failed to every caller
    /// that joined it, on a thread or on the runtime, and frees its kind: the
    /// next read starts a new one, which answers, on the same reader.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_read_that_panics_answers_failed_to_every_joiner_and_frees_its_slot() {
        const N: usize = 4;
        let (stuck, let_go) = stand_in::Stuck::new();
        let stuck = Arc::new(stuck);
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let slot = stand_in::fresh::<ConsoleLock>();
        let panics = || {
            let (entered, stuck) = (Arc::clone(&entered), Arc::clone(&stuck));
            move || -> ConsoleLock {
                entered.fetch_add(1, Ordering::Relaxed);
                stuck.wait();
                panic!("a stand-in probe that panics")
            }
        };
        let on_threads: Vec<_> = (0..N)
            .map(|_| {
                let read = panics();
                std::thread::spawn(move || {
                    read_here(
                        slot,
                        stand_in::SHARED,
                        Caller::KeepBusy,
                        stand_in::WITHIN * 2,
                        Warns::Once,
                        read,
                    )
                })
            })
            .collect();
        let mut on_runtime = tokio::task::JoinSet::new();
        for _ in 0..N {
            on_runtime.spawn(read_soon(
                slot,
                stand_in::SHARED,
                Caller::KeepBusy,
                stand_in::WITHIN * 2,
                Warns::Once,
                panics(),
            ));
        }
        until(|| slot.callers() == 2 * N, "every caller joins the read").await;
        let_go.send(()).expect("the read waits");
        for thread in on_threads {
            assert_eq!(thread.join().unwrap(), Came::Panicked);
        }
        while let Some(came) = on_runtime.join_next().await {
            assert_eq!(came.unwrap(), Came::Panicked);
        }
        assert!(!slot.in_flight(), "a read that panicked frees its kind");
        assert_eq!(entered.load(Ordering::Relaxed), 1);
        let next = read_soon(
            slot,
            stand_in::SHARED,
            Caller::KeepBusy,
            stand_in::WITHIN,
            Warns::Once,
            held_up(&entered, &stuck, session_says(LockState::Unlocked)),
        );
        let next = tokio::spawn(next);
        until(
            || entered.load(Ordering::Relaxed) == 2,
            "the next read starts a new one",
        )
        .await;
        let_go.send(()).expect("the next read waits");
        assert_eq!(
            next.await.unwrap(),
            Came::Answer(session_says(LockState::Unlocked))
        );
        assert_eq!(slot.readers(), 1, "a read that panicked keeps its reader");
    }

    /// FR-164 P2a (Change 1) — a read that never returns does not wedge its
    /// kind. The first call never returns, and later calls answer: past the
    /// ceiling a read answers again, with the stuck read parked and the probe
    /// entered twice, and a monitor whose first read never returned has its
    /// polls move again. Let go, a parked read lands for whoever still waits
    /// on it, and frees its place. The ceiling is twenty bounds, so a read
    /// that joins comes well inside it.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn a_read_that_never_returns_does_not_wedge_its_kind() {
        const BOUND: Duration = Duration::from_millis(100);
        const CEILING: Duration = Duration::from_secs(2);
        let sharing = stand_in::sharing(CEILING, STALE_CAP);
        let (stuck, let_go) = stand_in::Stuck::new();
        let stuck = Arc::new(stuck);
        // Reads on this thread; the monitor's on the runtime's.
        let reads = stand_in::fresh::<ConsoleLock>();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read = || {
            let (calls, stuck) = (Arc::clone(&calls), Arc::clone(&stuck));
            move || {
                if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    stuck.wait();
                }
                session_says(LockState::Unlocked)
            }
        };
        let here =
            |bound, read| read_here(reads, sharing, Caller::Presence, bound, Warns::Once, read);
        assert_eq!(here(BOUND, read()), Came::Late);
        assert_eq!(
            here(BOUND, read()),
            Came::Late,
            "a fresh read in flight is joined"
        );
        until(
            || calls.load(Ordering::Relaxed) >= 1,
            "the kind's reader enters the probe",
        )
        .await;
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        std::thread::sleep(CEILING);
        assert_eq!(
            here(stand_in::WITHIN, read()),
            Came::Answer(session_says(LockState::Unlocked)),
            "past the ceiling, a read answers again"
        );
        assert_eq!(reads.parked(), 1, "the stuck read is parked");
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(reads.readers(), 2, "the next read ran on a new reader");
        // A monitor whose first read never returns.
        let monitors = stand_in::fresh::<(Observed, String)>();
        let probe = {
            let (polls, stuck) = (
                Arc::new(std::sync::atomic::AtomicUsize::new(0)),
                Arc::clone(&stuck),
            );
            move |system: bool| {
                if polls.fetch_add(1, Ordering::Relaxed) == 0 {
                    stuck.wait();
                }
                calm(system)
            }
        };
        let pace = Pace {
            bound: BOUND,
            sharing,
            ..at(Duration::from_millis(20))
        };
        let until_end = tokio_util::sync::CancellationToken::new();
        let (mut rx, monitor) =
            spawn_monitor_with(pace, monitors, until_end.clone(), false, probe).await;
        assert_eq!(
            rx.borrow().desktop,
            failed_read(false).0.desktop,
            "the first read never returned"
        );
        tokio::time::timeout(stand_in::WITHIN * 2, rx.changed())
            .await
            .expect("a poll moves again past the ceiling")
            .unwrap();
        assert_eq!(*rx.borrow(), calm(false).0);
        assert_eq!(monitors.parked(), 1, "the monitor's stuck read is parked");
        drop(let_go);
        until(
            || reads.parked() == 0 && monitors.parked() == 0,
            "a parked read that returns frees its place",
        )
        .await;
        until(
            || reads.live() == 1 && monitors.live() == 1,
            "a parked read's reader ends once it returns, and the new one goes on",
        )
        .await;
        until_end.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
    }

    /// FR-164 P2a (Change 1) — with [`STALE_CAP`] reads past their ceiling
    /// parked and its own read past its ceiling too, a kind starts nothing: a
    /// read answers at once that none started ([`Came::Capped`]), and the run
    /// says so once. When one stuck read returns, the next read starts one
    /// again. With a bound of a second and a ceiling of three, no step needs
    /// another thread to run within a short window.
    #[test]
    fn stale_reads_stop_at_the_cap() {
        const BOUND: Duration = Duration::from_secs(1);
        const CEILING: Duration = Duration::from_secs(3);
        const SAID: &str = "are at their cap";
        let (heard, _log) = hear();
        let slot = stand_in::fresh::<ConsoleLock>();
        let sharing = stand_in::sharing(CEILING, STALE_CAP);
        // Each call waits on a receiver of its own, so the cell lets one go,
        // and stays stuck past the cell's own length unless let go.
        let mut let_go = Vec::new();
        let mut stuck = Vec::new();
        for _ in 0..8 {
            let (one, go) = stand_in::Stuck::at_most(stand_in::WITHIN * 8);
            stuck.push(one);
            let_go.push(go);
        }
        let stuck = Arc::new(stuck);
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let read = || {
            let (stuck, calls) = (Arc::clone(&stuck), Arc::clone(&calls));
            move || {
                stuck[calls.fetch_add(1, Ordering::Relaxed)].wait();
                session_says(LockState::Unlocked)
            }
        };
        let once = || {
            let began = std::time::Instant::now();
            let came = read_here(slot, sharing, Caller::Presence, BOUND, Warns::Once, read());
            (came, began.elapsed())
        };
        let entered = || calls.load(Ordering::Relaxed);
        // Three reads, each started past the ceiling of the one before: two
        // parked, and the kind's own past its ceiling. A read's caller is
        // back a bound after the read started, so this wait puts the read
        // past its ceiling.
        for n in 1..=3 {
            assert_eq!(once().0, Came::Late);
            until_here(|| entered() == n, "the read started enters its probe");
            std::thread::sleep(CEILING - BOUND + Duration::from_millis(200));
        }
        assert_eq!(slot.parked(), STALE_CAP);
        for _ in 0..2 {
            let (came, took) = once();
            assert_eq!(came, Came::Capped);
            assert!(took < BOUND, "a read at the cap answered {took:?} on");
            assert_eq!(entered(), 3, "a read at the cap started one");
        }
        assert_eq!(heard.text().matches(SAID).count(), 1, "{}", heard.text());
        // The first stuck read returns: it frees its place.
        let_go[0].send(()).expect("the first read waits");
        until_here(|| slot.parked() < STALE_CAP, "the parked read returned");
        assert_eq!(once().0, Came::Late);
        until_here(|| entered() == 4, "the next read started one");
        assert_eq!(slot.parked(), STALE_CAP);
        drop(let_go);
    }

    /// FR-164 P2a (Change 2, R1) — with the kill switch off the reads are as
    /// they were before P2a. A read asked on a thread runs on that thread, as
    /// long as it takes, and makes none. Concurrent reads on the runtime each
    /// enter the probe on the blocking pool, none joins another, and each
    /// caller waits its bound only. No reader starts, and the kind's slot is
    /// not touched, either way.
    #[test]
    fn with_the_switch_off_every_read_is_its_own() {
        const N: usize = 6;
        const BOUND: Duration = Duration::from_millis(100);
        const SLACK: Duration = Duration::from_secs(2);
        // On a thread: the read runs on its caller's thread, past the bound,
        // and answers.
        let ran_on = stand_in::fresh::<(std::thread::ThreadId, Option<String>)>();
        let began = std::time::Instant::now();
        let came = read_here(
            ran_on,
            stand_in::OWN,
            Caller::Presence,
            BOUND,
            Warns::Once,
            || {
                std::thread::sleep(BOUND * 2);
                let here = std::thread::current();
                (here.id(), here.name().map(str::to_owned))
            },
        );
        let caller = std::thread::current();
        let (id, name) = match came {
            Came::Answer(ran) => ran,
            other => panic!("a read on a thread answers, as long as it takes: {other:?}"),
        };
        assert_eq!(id, caller.id(), "the read ran on its caller's thread");
        assert_eq!(name.as_deref(), caller.name());
        assert_ne!(name.as_deref(), Some("lock-read"), "it made no thread");
        assert!(began.elapsed() >= BOUND * 2, "its caller waited it out");
        assert!(!ran_on.in_flight() && ran_on.parked() == 0 && ran_on.readers() == 0);
        // On the runtime: each read its own, on the blocking pool, bounded.
        let (stuck, let_go) = stand_in::Stuck::new();
        let stuck = Arc::new(stuck);
        let entered = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let names = Arc::new(std::sync::Mutex::new(Vec::<Option<String>>::new()));
        let slot = stand_in::fresh::<ConsoleLock>();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let reads: Vec<_> = (0..N)
                .map(|_| {
                    let held = held_up(&entered, &stuck, session_says(LockState::Unlocked));
                    let names = Arc::clone(&names);
                    let read = move || {
                        let here = std::thread::current().name().map(str::to_owned);
                        names.lock().unwrap_or_else(|p| p.into_inner()).push(here);
                        held()
                    };
                    tokio::spawn(async move {
                        let began = tokio::time::Instant::now();
                        let came = read_soon(
                            slot,
                            stand_in::OWN,
                            Caller::Consent,
                            BOUND,
                            Warns::Once,
                            read,
                        )
                        .await;
                        (came, began.elapsed())
                    })
                })
                .collect();
            for read in reads {
                let (came, took) = read.await.unwrap();
                assert_eq!(came, Came::Late);
                assert!(took < BOUND + SLACK, "a caller answered {took:?} on");
            }
            until(
                || entered.load(Ordering::Relaxed) == N,
                "each read entered the probe",
            )
            .await;
        });
        assert_eq!(entered.load(Ordering::Relaxed), N, "no read joined another");
        assert!(
            !slot.in_flight() && slot.parked() == 0 && slot.readers() == 0,
            "the kind holds no read, and started no reader"
        );
        let names = names.lock().unwrap_or_else(|p| p.into_inner()).clone();
        assert_eq!(names.len(), N);
        assert!(
            names
                .iter()
                .all(|name| name.as_deref() != Some("lock-read")),
            "a read ran on a reader: {names:?}"
        );
        drop(let_go);
    }

    /// FR-164 P2a (R1) — a kind's reads run on one reader, reused: reads in a
    /// row against a stand-in that answers at once, on a thread and on the
    /// runtime, all run on one thread that is not their caller's, and the
    /// kind starts one reader for all of them.
    #[test]
    fn a_kind_s_reads_in_a_row_run_on_one_reader() {
        const N: usize = 20;
        let slot = stand_in::fresh::<std::thread::ThreadId>();
        let here = || std::thread::current().id();
        let answered = |came| match came {
            Came::Answer(id) => id,
            other => panic!("a read that answers at once: {other:?}"),
        };
        let mut ran_on = Vec::new();
        for _ in 0..N {
            let came = read_here(
                slot,
                stand_in::SHARED,
                Caller::Presence,
                stand_in::WITHIN,
                Warns::Once,
                here,
            );
            ran_on.push(answered(came));
        }
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            for _ in 0..N {
                let came = read_soon(
                    slot,
                    stand_in::SHARED,
                    Caller::Presence,
                    stand_in::WITHIN,
                    Warns::Once,
                    here,
                )
                .await;
                ran_on.push(answered(came));
            }
        });
        let threads: std::collections::HashSet<_> = ran_on.iter().collect();
        assert_eq!(
            threads.len(),
            1,
            "{} reads ran on {} threads",
            ran_on.len(),
            threads.len()
        );
        assert_ne!(
            ran_on[0],
            std::thread::current().id(),
            "a read ran on its caller's thread"
        );
        assert_eq!(
            (slot.readers(), slot.live()),
            (1, 1),
            "one reader for every read"
        );
    }

    /// FR-164 P2a (R1) — a reader with no read for its idle while ends, so a
    /// kind that stopped reading holds no thread: the next read starts
    /// exactly one new reader, and the read after it reuses that one.
    #[test]
    fn a_reader_with_no_read_for_its_idle_while_ends() {
        const IDLE: Duration = Duration::from_secs(1);
        let slot = stand_in::fresh::<std::thread::ThreadId>();
        let sharing = stand_in::readers(IDLE, reader_thread);
        let read = || match read_here(
            slot,
            sharing,
            Caller::GpuCross,
            stand_in::WITHIN,
            Warns::Once,
            || std::thread::current().id(),
        ) {
            Came::Answer(id) => id,
            other => panic!("a read that answers at once: {other:?}"),
        };
        let first = read();
        assert_eq!(slot.readers(), 1);
        until_here(
            || slot.live() == 0,
            "a reader with no read for its idle while ends",
        );
        assert!(
            !slot.has_reader(),
            "the reader cleared its own registration as it ended"
        );
        let next = read();
        assert_ne!(next, first, "the next read runs on a new reader");
        assert_eq!(
            slot.readers(),
            2,
            "the next read started exactly one reader"
        );
        assert_eq!(read(), next, "the read after it reuses that one");
        assert_eq!((slot.readers(), slot.live()), (2, 1));
    }

    /// FR-164 P2a (R1) — hand-overs that race the idle exit lose no read.
    /// Reads come at pauses around a short idle while, so a reader often
    /// decides to end just as a read is handed to it, and every hundredth
    /// read a pause past it ends one for sure: every read answers, with its
    /// own answer, well inside a bound of seconds. Then (R10) a hook hands a
    /// read over at the race's own point, between a reader's timeout and the
    /// kind's lock: the reader finds it there and runs it, on every OS.
    #[test]
    fn hand_overs_racing_the_idle_exit_lose_no_read() {
        const IDLE: Duration = Duration::from_millis(2);
        const READS: usize = 1000;
        const ENDS_EVERY: usize = 100;
        let slot = stand_in::fresh::<usize>();
        let sharing = stand_in::readers(IDLE, reader_thread);
        for n in 0..READS {
            // A pause of 0 to 4 ms, spun, so it is as long as it says,
            // whatever the OS's timer.
            let pause = IDLE * (n % 5) as u32 / 2;
            let until = std::time::Instant::now() + pause;
            while std::time::Instant::now() < until {
                std::hint::spin_loop();
            }
            let came = read_here(
                slot,
                sharing,
                Caller::Presence,
                stand_in::WITHIN,
                Warns::Once,
                move || n,
            );
            assert_eq!(
                came,
                Came::Answer(n),
                "read {n}, with {} readers started",
                slot.readers()
            );
            if n % ENDS_EVERY == ENDS_EVERY - 1 {
                until_here(
                    || slot.live() == 0,
                    "a pause past the idle while ends the reader",
                );
            }
        }
        assert!(
            slot.readers() >= (READS / ENDS_EVERY) as u64,
            "{} readers started",
            slot.readers()
        );
        assert!(!slot.in_flight());
        // R10 — the hook hands a read over from the reader's own thread, once
        // it has timed out and before it takes the kind's lock.
        let by_chance = slot.found_at_exit();
        let (handed, flights) = std::sync::mpsc::channel();
        slot.hook_idle_exit(Box::new(move || {
            let read = || READS;
            let flight = slot.join_or_start(sharing, Caller::Presence, stand_in::WITHIN, read);
            let _ = handed.send(flight);
        }));
        let came = read_here(
            slot,
            sharing,
            Caller::Presence,
            stand_in::WITHIN,
            Warns::Once,
            || READS + 1,
        );
        assert_eq!(came, Came::Answer(READS + 1));
        if let Ok(Some(flight)) = flights.recv_timeout(stand_in::WITHIN) {
            assert_eq!(
                flight.wait_here(stand_in::WITHIN),
                Came::Answer(READS),
                "the read handed over at the idle exit"
            );
        }
        let hooked = slot.found_at_exit() - by_chance;
        println!(
            "found at an idle exit: {by_chance} of {READS} reads by chance, {hooked} by the hook"
        );
        assert!(
            hooked > 0,
            "no reader found a read handed over between its timeout and the kind's lock"
        );
    }

    /// FR-164 P2a (R1) — a park retires its read's reader: the next read
    /// runs on a new reader, which takes the reads after it, and the stuck
    /// one ends once its read returns.
    #[test]
    fn a_park_retires_its_reader_and_the_next_read_starts_another() {
        const CEILING: Duration = Duration::from_secs(1);
        let slot = stand_in::fresh::<std::thread::ThreadId>();
        let sharing = stand_in::sharing(CEILING, STALE_CAP);
        let (stuck, let_go) = stand_in::Stuck::new();
        let entered = Arc::new(AtomicBool::new(false));
        let stuck_read = {
            let entered = Arc::clone(&entered);
            move || {
                entered.store(true, Ordering::Relaxed);
                stuck.wait();
                std::thread::current().id()
            }
        };
        let here = || std::thread::current().id();
        let came = read_here(
            slot,
            sharing,
            Caller::Presence,
            Duration::from_millis(100),
            Warns::Once,
            stuck_read,
        );
        assert_eq!(came, Came::Late);
        until_here(
            || entered.load(Ordering::Relaxed),
            "the first reader enters the stuck read",
        );
        std::thread::sleep(CEILING);
        let next = match read_here(
            slot,
            sharing,
            Caller::Presence,
            stand_in::WITHIN,
            Warns::Once,
            here,
        ) {
            Came::Answer(id) => id,
            other => panic!("past the ceiling a read answers: {other:?}"),
        };
        assert_eq!(
            (slot.parked(), slot.readers(), slot.live()),
            (1, 2, 2),
            "the stuck read's reader is retired, and a new one answers"
        );
        assert_eq!(
            read_here(
                slot,
                sharing,
                Caller::Presence,
                stand_in::WITHIN,
                Warns::Once,
                here,
            ),
            Came::Answer(next),
            "the new reader takes the read after it"
        );
        drop(let_go);
        until_here(
            || slot.parked() == 0 && slot.live() == 1,
            "the stuck reader ends once its read returns",
        );
        assert_eq!(slot.readers(), 2);
    }

    /// FR-164 P2a (R1) — a read whose kind's reader cannot start still
    /// answers, as before P2a: on its caller's thread when no runtime is
    /// current, on the blocking pool when one is. A run of such reads says so
    /// once, and a reader that starts ends the run.
    #[test]
    fn a_read_whose_reader_cannot_start_reads_as_before() {
        const SAID: &str = "could not start its kind's reader";
        const IDLE: Duration = Duration::from_millis(200);
        let (heard, _log) = hear();
        let slot = stand_in::fresh::<(std::thread::ThreadId, Option<String>)>();
        let refused = stand_in::readers(IDLE, stand_in::refuse);
        let started = stand_in::readers(IDLE, reader_thread);
        let here = || {
            let here = std::thread::current();
            (here.id(), here.name().map(str::to_owned))
        };
        let caller = std::thread::current().id();
        // No runtime here: the read runs on this thread.
        for _ in 0..2 {
            match read_here(
                slot,
                refused,
                Caller::KeepBusy,
                stand_in::WITHIN,
                Warns::Once,
                here,
            ) {
                Came::Answer((id, _)) => {
                    assert_eq!(id, caller, "the read ran on its caller's thread")
                }
                other => panic!("a read whose reader cannot start answers: {other:?}"),
            }
        }
        // On a runtime: on its blocking pool.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let came = runtime.block_on(read_soon(
            slot,
            refused,
            Caller::KeepBusy,
            stand_in::WITHIN,
            Warns::Once,
            here,
        ));
        match came {
            Came::Answer((id, name)) => {
                assert_ne!(id, caller, "the read ran on the runtime's own thread");
                assert_ne!(
                    name.as_deref(),
                    Some("lock-read"),
                    "the read ran on a reader"
                );
            }
            other => panic!("a read whose reader cannot start answers: {other:?}"),
        }
        assert_eq!(slot.readers(), 0, "no reader started");
        assert_eq!(
            heard.saw(SAID).matches(SAID).count(),
            1,
            "said once for the run"
        );
        // A reader that starts ends the run: once it has ended idle, the next
        // read that cannot start one says so again.
        let came = read_here(
            slot,
            started,
            Caller::KeepBusy,
            stand_in::WITHIN,
            Warns::Once,
            here,
        );
        assert!(matches!(came, Came::Answer(_)), "{came:?}");
        assert_eq!(slot.readers(), 1);
        until_here(|| slot.live() == 0, "the reader ends idle");
        let came = read_here(
            slot,
            refused,
            Caller::KeepBusy,
            stand_in::WITHIN,
            Warns::Once,
            here,
        );
        assert!(matches!(came, Came::Answer(_)), "{came:?}");
        let text = heard.text();
        assert_eq!(text.matches(SAID).count(), 2, "{text}");
    }

    /// FR-164 P2a (R3) — a parked read still lands for its own joiners: one
    /// that joined it before the park, with a bound past its ceiling, takes
    /// its answer when it returns, while a new read answers the callers
    /// after the park.
    #[test]
    fn a_parked_read_that_returns_lands_for_its_own_joiners() {
        const CEILING: Duration = Duration::from_secs(3);
        let slot = stand_in::fresh::<ConsoleLock>();
        let sharing = stand_in::sharing(CEILING, STALE_CAP);
        let (stuck, let_go) = stand_in::Stuck::new();
        let (locked, unlocked) = (
            session_says(LockState::Locked),
            session_says(LockState::Unlocked),
        );
        let started = read_here(
            slot,
            sharing,
            Caller::LockOnEnd,
            Duration::from_millis(100),
            Warns::Once,
            move || {
                stuck.wait();
                locked
            },
        );
        assert_eq!(started, Came::Late);
        let joiner = std::thread::spawn(move || {
            read_here(
                slot,
                sharing,
                Caller::LockOnEnd,
                stand_in::WITHIN * 2,
                Warns::Once,
                || -> ConsoleLock { unreachable!("a joiner starts no read") },
            )
        });
        until_here(
            || slot.callers() == 2,
            "the joiner joins the read in flight",
        );
        std::thread::sleep(CEILING);
        assert_eq!(
            read_here(
                slot,
                sharing,
                Caller::LockOnEnd,
                stand_in::WITHIN,
                Warns::Once,
                move || unlocked,
            ),
            Came::Answer(unlocked),
            "past the ceiling a new read answers"
        );
        assert_eq!(slot.parked(), 1);
        let_go.send(()).expect("the parked read waits");
        assert_eq!(
            joiner.join().unwrap(),
            Came::Answer(locked),
            "the joiner takes the parked read's answer"
        );
        until_here(|| slot.parked() == 0, "the parked read frees its place");
    }

    /// FR-164 P2a (R6) — a kind's reads past their caller's bound say so once
    /// per run, across reads in flight: a slow read after another slow one
    /// says nothing, and a read that answers within the bound of its own start
    /// ends the run, so the next slow one says so again.
    #[test]
    fn slow_reads_of_a_kind_say_so_once_per_run() {
        const SAID: &str = "longer than its caller's bound";
        const BOUND: Duration = Duration::from_millis(100);
        let (heard, _log) = hear();
        let slot = stand_in::fresh::<ConsoleLock>();
        let unlocked = session_says(LockState::Unlocked);
        let slow = || {
            let (stuck, let_go) = stand_in::Stuck::new();
            let came = read_here(
                slot,
                stand_in::SHARED,
                Caller::KeepBusy,
                BOUND,
                Warns::Once,
                move || {
                    stuck.wait();
                    unlocked
                },
            );
            assert_eq!(came, Came::Late);
            drop(let_go);
            until_here(|| !slot.in_flight(), "the slow read, let go, lands");
        };
        slow();
        assert_eq!(heard.saw(SAID).matches(SAID).count(), 1);
        slow();
        let text = heard.text();
        assert_eq!(
            text.matches(SAID).count(),
            1,
            "a second slow read in the run said so: {text}"
        );
        let came = read_here(
            slot,
            stand_in::SHARED,
            Caller::KeepBusy,
            stand_in::WITHIN,
            Warns::Once,
            move || unlocked,
        );
        assert_eq!(came, Came::Answer(unlocked));
        slow();
        let text = heard.text();
        assert_eq!(
            text.matches(SAID).count(),
            2,
            "a read within its bound ends the run: {text}"
        );
    }

    /// FR-164 P2a (R8) — a run of slow reads ends only on a read that answered
    /// within the bound of its own start. A joiner that joins a slow read late
    /// takes its answer within its own bound, and that ends no run: the next
    /// slow read of the kind says nothing. Every caller waits the same bound,
    /// as every caller of a kind does on a device.
    #[test]
    fn a_joiner_s_answer_does_not_end_a_run_of_slow_reads() {
        const SAID: &str = "longer than its caller's bound";
        // The joiner's answer, let go once it has joined, is within it however
        // busy the host is.
        const BOUND: Duration = Duration::from_secs(1);
        let (heard, _log) = hear();
        let slot = stand_in::fresh::<ConsoleLock>();
        let unlocked = session_says(LockState::Unlocked);
        let slow = |stuck: stand_in::Stuck| {
            read_here(
                slot,
                stand_in::SHARED,
                Caller::Presence,
                BOUND,
                Warns::Once,
                move || {
                    stuck.wait();
                    unlocked
                },
            )
        };
        let (stuck, let_go) = stand_in::Stuck::new();
        assert_eq!(slow(stuck), Came::Late, "the starter goes past its bound");
        assert_eq!(heard.saw(SAID).matches(SAID).count(), 1);
        let joiner = std::thread::spawn(move || {
            read_here(
                slot,
                stand_in::SHARED,
                Caller::Presence,
                BOUND,
                Warns::Once,
                || -> ConsoleLock { unreachable!("a joiner starts no read") },
            )
        });
        until_here(|| slot.callers() == 2, "the joiner joins the slow read");
        let_go.send(()).expect("the slow read waits");
        assert_eq!(
            joiner.join().unwrap(),
            Came::Answer(unlocked),
            "the joiner takes the slow read's answer within its own bound"
        );
        until_here(|| !slot.in_flight(), "the slow read lands");
        let (stuck, let_go) = stand_in::Stuck::new();
        assert_eq!(slow(stuck), Came::Late, "the second slow read");
        drop(let_go);
        let text = heard.text();
        assert_eq!(
            text.matches(SAID).count(),
            1,
            "a joiner's answer ended the run of slow reads: {text}"
        );
    }

    /// FR-164 P2a (R5) — at its kind's cap, a monitor's first read starts
    /// none and waits for nothing: the monitor starts on a failed probe's
    /// row, with no line that says a bound was missed; the cap says so, once.
    #[tokio::test(flavor = "current_thread")]
    async fn at_the_cap_a_monitor_starts_on_a_failed_probe_with_no_line_of_its_own() {
        const BOUND: Duration = Duration::from_millis(100);
        const CEILING: Duration = Duration::from_millis(500);
        const MISSED: &str = "first lock reading did not return within its bound";
        const CAPPED: &str = "are at their cap";
        let (heard, _log) = hear();
        let (stuck, let_go) = stand_in::Stuck::new();
        let stuck = Arc::new(stuck);
        let probe = move |system: bool| {
            stuck.wait();
            calm(system)
        };
        let monitors = stand_in::fresh::<(Observed, String)>();
        // A cap of none: one read past its ceiling holds the kind at its cap.
        // No poll within the cell.
        let pace = Pace {
            bound: BOUND,
            sharing: stand_in::sharing(CEILING, 0),
            ..at(stand_in::WITHIN * 4)
        };
        let until_end = tokio_util::sync::CancellationToken::new();
        let (first, first_monitor) =
            spawn_monitor_with(pace, monitors, until_end.clone(), false, probe.clone()).await;
        assert_eq!(first.borrow().desktop, failed_read(false).0.desktop);
        assert_eq!(heard.saw(MISSED).matches(MISSED).count(), 1);
        tokio::time::sleep(CEILING).await;
        let (second, second_monitor) =
            spawn_monitor_with(pace, monitors, until_end.clone(), false, probe).await;
        let row = *second.borrow();
        assert_eq!(row.desktop, failed_read(false).0.desktop, "{row:?}");
        assert_eq!(row.holds(), cfg!(target_os = "windows"), "{row:?}");
        let text = heard.text();
        assert_eq!(
            text.matches(MISSED).count(),
            1,
            "a first read at the cap said it missed its bound: {text}"
        );
        let capped: Vec<_> = text.lines().filter(|line| line.contains(CAPPED)).collect();
        assert_eq!(capped.len(), 1, "{text}");
        assert!(capped[0].contains("caller=Monitor"), "{text}");
        until_end.cancel();
        drop(let_go);
        for monitor in [first_monitor, second_monitor] {
            tokio::time::timeout(stand_in::WITHIN, monitor)
                .await
                .expect("the monitor ends with its session")
                .unwrap();
        }
    }

    /// FR-164 P2a (R7) — with the kill switch off, the monitor's poll waits
    /// on its read as long as it takes, as before P2a: past any ceiling it
    /// starts no other read, and it takes its read's answer when that
    /// returns. No reader starts, and the kind's slot is not touched.
    #[tokio::test(flavor = "current_thread")]
    async fn with_the_switch_off_a_poll_waits_on_its_read_past_any_ceiling() {
        const TICK: Duration = Duration::from_millis(10);
        // The first read, which answers at once, is within it however busy
        // the host is.
        const BOUND: Duration = Duration::from_secs(1);
        const CEILING: Duration = Duration::from_millis(1500);
        const SAID: &str = "has been in flight longer than its bound";
        let (heard, _log) = hear();
        let (stuck, let_go) = stand_in::Stuck::new();
        let reads = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        // Read 0 is the first, before the polls; the first poll's is stuck,
        // and every poll's reads locked.
        let probe = {
            let reads = Arc::clone(&reads);
            move |system: bool| {
                let n = reads.fetch_add(1, Ordering::Relaxed);
                if n == 1 {
                    stuck.wait();
                }
                if n == 0 {
                    return calm(system);
                }
                let row = seen(system, LockState::Locked, session_says(LockState::Locked));
                (row, "Winlogon".to_string())
            }
        };
        let slot = stand_in::fresh::<(Observed, String)>();
        // A ceiling that a poll with the switch on would stop at.
        let pace = Pace {
            bound: BOUND,
            sharing: Sharing {
                stale: CEILING,
                ..stand_in::OWN
            },
            ..at(TICK)
        };
        let until = tokio_util::sync::CancellationToken::new();
        let (mut rx, monitor) = spawn_monitor_with(pace, slot, until.clone(), false, probe).await;
        assert_eq!(*rx.borrow(), calm(false).0);
        tokio::time::timeout(stand_in::WITHIN, async {
            while !heard.text().contains(SAID) {
                tokio::time::sleep(TICK).await;
            }
        })
        .await
        .expect("the poll's read past its bound WARNs");
        // Well past the read's ceiling: the WARN came a bound after it began.
        tokio::time::sleep(CEILING * 2).await;
        assert_eq!(
            reads.load(Ordering::Relaxed),
            2,
            "a poll started another read past the ceiling"
        );
        assert_eq!(heard.text().matches(SAID).count(), 1);
        assert!(
            !slot.in_flight() && slot.readers() == 0,
            "the switch off touched the kind's slot"
        );
        let_go.send(()).expect("the poll's read waits");
        tokio::time::timeout(stand_in::WITHIN, rx.changed())
            .await
            .expect("the poll takes its read's answer")
            .unwrap();
        let row = *rx.borrow();
        assert!(row.console_locked(), "{row:?}");
        until.cancel();
        tokio::time::timeout(stand_in::WITHIN, monitor)
            .await
            .expect("the monitor ends with its session")
            .unwrap();
    }

    /// FR-164 P2a (R1) — where the monitor's reads are a constant (off
    /// Windows), it reads them on its own task, with the switch on or off: no
    /// read in flight, no reader, no thread.
    #[tokio::test(flavor = "current_thread")]
    async fn where_a_read_is_a_constant_the_monitor_reads_it_on_its_own_task() {
        assert_eq!(PACE.inline, !cfg!(target_os = "windows"));
        for sharing in [stand_in::SHARED, stand_in::OWN] {
            let ran_on = Arc::new(std::sync::Mutex::new(Vec::new()));
            let probe = {
                let ran_on = Arc::clone(&ran_on);
                move |system: bool| {
                    ran_on
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(std::thread::current().id());
                    calm(system)
                }
            };
            let slot = stand_in::fresh::<(Observed, String)>();
            let pace = Pace {
                inline: true,
                sharing,
                ..at(Duration::from_millis(5))
            };
            let until = tokio_util::sync::CancellationToken::new();
            let (_rx, monitor) = spawn_monitor_with(pace, slot, until.clone(), false, probe).await;
            tokio::time::timeout(stand_in::WITHIN, async {
                while ran_on.lock().unwrap_or_else(|p| p.into_inner()).len() < 3 {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the monitor polls");
            until.cancel();
            tokio::time::timeout(stand_in::WITHIN, monitor)
                .await
                .expect("the monitor ends with its session")
                .unwrap();
            let here = std::thread::current().id();
            let ran_on = ran_on.lock().unwrap_or_else(|p| p.into_inner()).clone();
            assert!(
                ran_on.iter().all(|id| *id == here),
                "a read ran off the monitor's task: {ran_on:?}"
            );
            assert!(!slot.in_flight() && slot.readers() == 0 && slot.live() == 0);
        }
    }

    /// Each line of a Rust source with its comments left out: `//` to the end
    /// of the line, and `/* */` (nested, across lines), but only outside a
    /// string, a raw string or a character literal, which are kept as code
    /// is. A lifetime or a label is code.
    fn code_lines(text: &str) -> Vec<String> {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum In {
            Code,
            Str,
            Raw(usize),
            Block(usize),
            Line,
        }
        let c: Vec<char> = text.chars().collect();
        let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
        let before = |k: usize| k.checked_sub(1).map(|j| c[j]);
        // An `r` that opens a raw string: no identifier ends at it, or only
        // a `b` or a `c` prefix does.
        let raw_prefix = |k: usize| match before(k) {
            None => true,
            Some('b' | 'c') => before(k - 1).is_none_or(|p| !ident(p)),
            Some(p) => !ident(p),
        };
        let mut lines = vec![String::new()];
        let mut state = In::Code;
        let mut i = 0;
        while i < c.len() {
            let ch = c[i];
            let next = c.get(i + 1).copied();
            if ch == '\n' {
                lines.push(String::new());
                if state == In::Line {
                    state = In::Code;
                }
                i += 1;
                continue;
            }
            let out = lines.last_mut().expect("a line");
            match state {
                In::Line => {}
                In::Block(depth) => {
                    if ch == '/' && next == Some('*') {
                        state = In::Block(depth + 1);
                        i += 1;
                    } else if ch == '*' && next == Some('/') {
                        state = if depth == 1 {
                            In::Code
                        } else {
                            In::Block(depth - 1)
                        };
                        i += 1;
                    }
                }
                In::Str => {
                    out.push(ch);
                    if ch == '\\' {
                        // The escaped character, unless the escape ends the
                        // line (a continuation): the line break stays one.
                        if let Some(n) = next.filter(|&n| n != '\n') {
                            out.push(n);
                            i += 1;
                        }
                    } else if ch == '"' {
                        state = In::Code;
                    }
                }
                In::Raw(hashes) => {
                    out.push(ch);
                    let closes = ch == '"'
                        && c.get(i + 1..i + 1 + hashes)
                            .is_some_and(|s| s.iter().all(|&h| h == '#'));
                    if closes {
                        out.extend(&c[i + 1..i + 1 + hashes]);
                        i += hashes;
                        state = In::Code;
                    }
                }
                In::Code => {
                    if ch == '/' && next == Some('/') {
                        state = In::Line;
                        i += 1;
                    } else if ch == '/' && next == Some('*') {
                        state = In::Block(1);
                        i += 1;
                    } else if ch == '"' {
                        out.push(ch);
                        state = In::Str;
                    } else if ch == 'r' && raw_prefix(i) {
                        let hashes = c[i + 1..].iter().take_while(|&&h| h == '#').count();
                        if c.get(i + 1 + hashes) == Some(&'"') {
                            out.extend(&c[i..i + 2 + hashes]);
                            i += 1 + hashes;
                            state = In::Raw(hashes);
                        } else {
                            out.push(ch);
                        }
                    } else if ch == '\'' {
                        // A character literal is kept whole, so a quote or a
                        // slash inside it is no delimiter; a lifetime or a
                        // label has no closing quote.
                        let len = if next == Some('\\') {
                            c.get(i + 3..)
                                .and_then(|s| s.iter().position(|&q| q == '\'' || q == '\n'))
                                .map(|p| p + 4)
                        } else if next.is_some_and(|n| n != '\n') && c.get(i + 2) == Some(&'\'') {
                            Some(3)
                        } else {
                            None
                        };
                        match len {
                            Some(n) if c.get(i + n - 1) == Some(&'\'') => {
                                out.extend(&c[i..i + n]);
                                i += n - 1;
                            }
                            _ => out.push(ch),
                        }
                    } else {
                        out.push(ch);
                    }
                }
            }
            i += 1;
        }
        lines
    }

    /// The path of a `#[path = "…"]` on a line of code.
    fn path_attribute(code: &str) -> Option<&str> {
        let rest = code.split_once("#[path")?.1.trim_start();
        let rest = rest.strip_prefix('=')?.trim_start().strip_prefix('"')?;
        rest.split_once('"').map(|(path, _)| path)
    }

    /// The lines of code as the guard reads what they pull in, each with the
    /// index of the line it starts on: an attribute a line leaves open
    /// (`cargo fmt` wraps a long one) is read on to the line that closes it,
    /// as one text. An attribute's brackets count from its `#[` or `#![`
    /// (with any whitespace between `#`, `!` and `[`, as rustc reads them) to
    /// the `]` that closes it, outside a string, a raw string or a character
    /// literal, which span lines as [`code_lines`] keeps them. With the lines
    /// comes the depth still open at the end: not 0 is an attribute the text
    /// never closes, which stops the guard.
    fn logical_lines(lines: &[String]) -> (Vec<(usize, String)>, usize) {
        #[derive(Clone, Copy, PartialEq, Eq)]
        enum In {
            Code,
            Str,
            Raw(usize),
        }
        let ident = |ch: char| ch.is_alphanumeric() || ch == '_';
        let mut out: Vec<(usize, String)> = Vec::new();
        let (mut state, mut depth) = (In::Code, 0usize);
        for (n, line) in lines.iter().enumerate() {
            match out.last_mut() {
                Some((_, text)) if depth > 0 => {
                    text.push(' ');
                    text.push_str(line.trim());
                }
                _ => out.push((n, line.clone())),
            }
            let c: Vec<char> = line.chars().collect();
            let before = |k: usize| k.checked_sub(1).map(|j| c[j]);
            // An `r` that opens a raw string, as [`code_lines`] reads one.
            let raw_prefix = |k: usize| match before(k) {
                None => true,
                Some('b' | 'c') => before(k - 1).is_none_or(|p| !ident(p)),
                Some(p) => !ident(p),
            };
            let after_ws = |k: usize| (k..c.len()).find(|&j| !c[j].is_whitespace());
            // The `[` of an attribute whose `#` is at `k`: `#[`, or `#![` for
            // an inner one, with any whitespace between them.
            let bracket = |k: usize, inner: bool| -> Option<usize> {
                let mut j = after_ws(k + 1)?;
                if inner {
                    if c[j] != '!' {
                        return None;
                    }
                    j = after_ws(j + 1)?;
                }
                (c[j] == '[').then_some(j)
            };
            let mut i = 0;
            while i < c.len() {
                let ch = c[i];
                match state {
                    In::Str if ch == '\\' => i += 1,
                    In::Str if ch == '"' => state = In::Code,
                    In::Raw(hashes)
                        if ch == '"'
                            && c.get(i + 1..i + 1 + hashes)
                                .is_some_and(|s| s.iter().all(|&h| h == '#')) =>
                    {
                        i += hashes;
                        state = In::Code;
                    }
                    In::Str | In::Raw(_) => {}
                    In::Code => match ch {
                        '"' => state = In::Str,
                        'r' if raw_prefix(i) => {
                            let hashes = c[i + 1..].iter().take_while(|&&h| h == '#').count();
                            if c.get(i + 1 + hashes) == Some(&'"') {
                                i += 1 + hashes;
                                state = In::Raw(hashes);
                            }
                        }
                        // A character literal is skipped whole; a lifetime
                        // or a label has no closing quote.
                        '\'' => {
                            let len = if c.get(i + 1) == Some(&'\\') {
                                c.get(i + 3..)
                                    .and_then(|s| s.iter().position(|&q| q == '\''))
                                    .map(|p| p + 4)
                            } else if c.get(i + 2) == Some(&'\'') {
                                Some(3)
                            } else {
                                None
                            };
                            if let Some(len) = len {
                                i += len - 1;
                            }
                        }
                        '#' if depth == 0 => {
                            if let Some(j) = bracket(i, false).or_else(|| bracket(i, true)) {
                                depth = 1;
                                i = j;
                            }
                        }
                        '[' if depth > 0 => depth += 1,
                        ']' if depth > 0 => depth -= 1,
                        _ => {}
                    },
                }
                i += 1;
            }
        }
        (out, depth)
    }

    /// The guard's stop for an attribute still open at the end of a file
    /// ([`logical_lines`]'s depth).
    const OPEN_AT_THE_END: &str = "an attribute still open at the end of the file";

    /// What a line of code pulls into the crate, for the guard to read too.
    #[derive(Debug, PartialEq, Eq)]
    enum Pulls<'a> {
        /// Nothing.
        Nothing,
        /// The file at this path, from the line's own folder: a
        /// `#[path = "…"]`'s, or a literal `include!("…")`'s.
        File(&'a str),
        /// A generated file, `include!(concat!(env!("OUT_DIR"), …))`: none in
        /// the tree to read.
        Generated,
    }

    /// What `code` pulls in. A line the guard cannot read that way is an
    /// error, so no file escapes it unread: an attribute that names a
    /// `path =` other than `#[path = "…"]`, or an `include!` of anything but
    /// a literal path or a generated one. An attribute comes whole
    /// ([`logical_lines`]), whatever whitespace stands between its `#`, `!`
    /// and `[`, and an `include!` with any of its brackets.
    fn pulls(code: &str) -> Result<Pulls<'_>, &'static str> {
        if let Some((_, after)) = code.split_once("include!") {
            let rest = after
                .trim_start()
                .strip_prefix(|c: char| matches!(c, '(' | '[' | '{'))
                .ok_or("an include! whose path the guard cannot read")?
                .trim_start();
            if let Some(literal) = rest.strip_prefix('"') {
                return literal
                    .split_once('"')
                    .map(|(path, _)| Pulls::File(path))
                    .ok_or("an include! whose path the guard cannot read");
            }
            if rest.starts_with(r#"concat!(env!("OUT_DIR")"#) {
                return Ok(Pulls::Generated);
            }
            return Err("an include! whose path the guard cannot read");
        }
        let attribute = code.match_indices('#').any(|(k, _)| {
            let rest = code[k + 1..].trim_start();
            rest.strip_prefix('!')
                .map_or(rest, str::trim_start)
                .starts_with('[')
        });
        if attribute && (code.contains("path =") || code.contains("path=")) {
            return path_attribute(code)
                .map(Pulls::File)
                .ok_or("a path attribute the guard cannot read");
        }
        Ok(Pulls::Nothing)
    }

    /// FR-164 — the guard reads each file a line pulls into the crate, and
    /// stops at a line it cannot read that way: an attribute that names a
    /// `path =` other than `#[path = "…"]`, read whole across the lines
    /// `cargo fmt` wraps it on, or an `include!` (with any of its brackets)
    /// of anything but a literal path or a generated one.
    #[test]
    fn the_guard_reads_each_file_a_line_pulls_in_or_stops() {
        let mut wrong = Vec::new();
        for (code, read) in [
            (
                r#"#[path = "../../x/src/y.rs"]"#,
                Some(Pulls::File("../../x/src/y.rs")),
            ),
            (r#"#[path="y.rs"] mod y;"#, Some(Pulls::File("y.rs"))),
            (r#"include!("y.rs");"#, Some(Pulls::File("y.rs"))),
            (
                r#"include!(concat!(env!("OUT_DIR"), "/y.rs"));"#,
                Some(Pulls::Generated),
            ),
            ("mod y;", Some(Pulls::Nothing)),
            ("let path = dir.join(name);", Some(Pulls::Nothing)),
            ("path = %path.display(),", Some(Pulls::Nothing)),
            (r#"#[cfg_attr(test, path = "y.rs")]"#, None),
            ("#[path =", None),
            (r#"#[ path = "y.rs"]"#, None),
            ("include!(y!());", None),
            ("include!(", None),
            // `cargo fmt` wraps a long attribute: read whole, its `path =`
            // stops the guard.
            (
                "#[cfg_attr(\n    windows,\n    path = \"../../x/src/y.rs\"\n)]\nmod y;",
                None,
            ),
            // A wrapped attribute is read to the `]` that closes it, and a
            // bracket inside a string closes nothing.
            (
                "#[doc = \"a [b\"]\n#[cfg(all(\n    windows,\n    test\n))]\nlet path = 1;",
                Some(Pulls::Nothing),
            ),
            (r#"include! ["y.rs"];"#, Some(Pulls::File("y.rs"))),
            ("include!{y!()}", None),
            // Whitespace between `#`, `!` and `[` leaves an attribute one:
            // `# [path = …]` is not `#[path = "…"]`, so it stops the guard, and
            // a wrapped one is read whole.
            (r#"# [path = "../../x/src/y.rs"]"#, None),
            (
                "# [cfg_attr(\n    windows,\n    path = \"../../x/src/y.rs\"\n)]\nmod y;",
                None,
            ),
            (
                "# ! [cfg_attr(\n    windows,\n    path = \"../../x/src/y.rs\"\n)]",
                None,
            ),
            // An attribute still open at the end of the text stops the guard.
            ("#[cfg(test)\nmod y;", None),
        ] {
            // What the text pulls in as the guard reads it: the first of its
            // lines that pulls a file in or stops the guard.
            let (lines, open) = logical_lines(&code_lines(code));
            let got = if open > 0 {
                Err(OPEN_AT_THE_END)
            } else {
                lines
                    .iter()
                    .map(|(_, line)| pulls(line))
                    .find(|p| *p != Ok(Pulls::Nothing))
                    .unwrap_or(Ok(Pulls::Nothing))
            };
            if got.as_ref().ok() != read.as_ref() {
                wrong.push(format!("{code:?}: {got:?}, not {read:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    /// The guard's reader: a `//` or a `/*` starts a comment only outside a
    /// string, a raw string or a character literal; block comments nest and
    /// span lines, and so does a string; a `#[path]` names its file.
    #[test]
    fn the_guard_reads_a_comment_only_outside_a_literal() {
        let text = r##"let a = "//"; b(); // c
x /* d /* e */ f */ y
let r = r#"// ""#; z; '"'; '\''; w // v
let s = "one
two // "; t(); // u
fn f<'a>(_: &'a str) {} /* open
still */ g();"##;
        assert_eq!(
            code_lines(text),
            [
                r#"let a = "//"; b(); "#,
                "x  y",
                r##"let r = r#"// ""#; z; '"'; '\''; w "##,
                r#"let s = "one"#,
                r#"two // "; t(); "#,
                "fn f<'a>(_: &'a str) {} ",
                " g();",
            ]
        );
        assert_eq!(
            path_attribute(r#"#[path = "../../x/src/y.rs"]"#),
            Some("../../x/src/y.rs")
        );
        assert_eq!(path_attribute("mod y;"), None);
    }

    /// FR-164 AC2 — the guard: no code outside this module names a raw probe
    /// of the console's lock, the WTS session query or its session flags.
    /// Every caller asks [`console_lock`] or [`console_lock_or_secure_desktop`],
    /// or reads the monitor, so they all get one answer. The probes and the
    /// pure classifiers are private, so the compiler holds every path to them,
    /// a brace or a glob import included; this holds the names. It reads every
    /// source of the crate but this file, and each file a `#[path]` or an
    /// `include!` pulls in from outside `src` (an attribute read whole,
    /// [`logical_lines`]; it stops at a line it cannot read that way,
    /// [`pulls`]), with comments left out: a `//` or a `/*` inside a
    /// string or a character literal starts no comment ([`code_lines`]). A
    /// name planted anywhere else turns this red with its file and line. The
    /// names are assembled at run time, so this file's own text cannot match.
    #[test]
    fn no_code_outside_lock_state_reads_a_raw_probe() {
        let banned: Vec<String> = [
            ["probe_lock", "_state"],
            ["session_lock", "_probe"],
            ["input_desktop", "_probe"],
            ["on_interactive", "_station"],
            ["lock_state::", "classify"],
            ["classify_session", "_flags"],
            ["WTSSession", "InfoEx"],
            ["WTSINFO", "EXW"],
            ["WTSINFOEX_", "LEVEL1_W"],
            ["Session", "Flags"],
        ]
        .iter()
        .map(|p| p.concat())
        .collect();
        let src = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let own = src.join("lock_state.rs");
        let mut files = Vec::new();
        let mut dirs = vec![src.clone()];
        while let Some(dir) = dirs.pop() {
            for entry in std::fs::read_dir(&dir).expect("the crate's sources") {
                let path = entry.expect("a source entry").path();
                if path.is_dir() {
                    dirs.push(path);
                } else if path.extension().is_some_and(|e| e == "rs") && path != own {
                    files.push(path);
                }
            }
        }
        assert!(files.len() > 100, "the scan reached the crate's sources");
        let inside = src.canonicalize().expect("the crate's sources");
        let mut found = Vec::new();
        let mut i = 0;
        while i < files.len() {
            let path = files[i].clone();
            i += 1;
            let text = std::fs::read_to_string(&path).expect("a readable source");
            let lines = code_lines(&text);
            for (n, line) in lines.iter().enumerate() {
                for b in &banned {
                    if line.contains(b.as_str()) {
                        let rel = path.strip_prefix(&src).unwrap_or(&path);
                        found.push(format!("{}:{}: {b}", rel.display(), n + 1));
                    }
                }
            }
            // A file a `#[path]` or an `include!` pulls in from outside `src`
            // is compiled into this crate too (FR-150's launcher ends, in the
            // tests), so it is read as one of its own. An attribute is read
            // whole, on every line it is wrapped on ([`logical_lines`]), and a
            // line the guard cannot read that way stops it ([`pulls`]), as an
            // attribute still open at the end of the file does.
            let (logical, open) = logical_lines(&lines);
            if open > 0 {
                let n = logical.last().map_or(0, |(n, _)| n + 1);
                panic!("{}:{n}: {OPEN_AT_THE_END}", path.display());
            }
            for (n, code) in logical {
                match pulls(&code) {
                    Ok(Pulls::File(to)) => {
                        let target = path.parent().expect("a source's folder").join(to);
                        let target = target.canonicalize().unwrap_or_else(|e| {
                            panic!("{}:{}: {to:?}: {e}", path.display(), n + 1)
                        });
                        if !target.starts_with(&inside) && !files.contains(&target) {
                            files.push(target);
                        }
                    }
                    Ok(Pulls::Nothing | Pulls::Generated) => {}
                    Err(why) => panic!("{}:{}: {why}: {code}", path.display(), n + 1),
                }
            }
        }
        assert!(
            found.is_empty(),
            "a raw probe of the console's lock outside lock_state; ask \
             lock_state::console_lock or console_lock_or_secure_desktop:\n{}",
            found.join("\n")
        );
    }
}
