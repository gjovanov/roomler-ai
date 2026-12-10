// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-99 P3 — lock this computer when the last remote session ends.
//!
//! The owner's `lock_on_end` (`never` by default, `auto`, `always`; a fresh
//! Windows service install is written with `auto`, FR-99 decision 3) is read at
//! each session's START, together with what `auto` needs from that moment: was
//! the screen locked, and was anybody at the computer. The decision is kept per
//! session and applied when the LAST live session ends, whatever ended it (the
//! viewer's hangup, the person's Disconnect, a limit, a dropped connection).
//! Locking under a second controller who is still working would be a fault,
//! not a policy.
//!
//! | policy | the session began… | when the last session ends |
//! |---|---|---|
//! | `never` | — | nothing |
//! | `auto` | on a locked screen, or with nobody at the computer | lock |
//! | `auto` | unlocked, with someone at it | nothing |
//! | `always` | — | lock |
//!
//! `auto` restores what was found at the start. A person who unlocked the
//! computer during the session is locked out at its end and signs in again:
//! nothing here can tell their input from the controller's without the hooks
//! FR-92 bans.
//!
//! The mechanisms, from this process (the console worker):
//! - Windows: `LockWorkStation()`. For a service install the worker is SYSTEM
//!   in the console session; FR-99's P0 showed the call locks from there
//!   (2026-10-15). For a per-user install it is the person's own process.
//! - Linux: `loginctl lock-session` on seat0's active session.
//! - macOS: none yet. The setting is accepted, and an end that should lock
//!   says it could not.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use bson::oid::ObjectId;
use roomler_ai_remote_control::models::LockOnEnd;
use tracing::{info, warn};

/// No local input for this long reads as nobody at the computer.
pub const UNATTENDED_AFTER: Duration = Duration::from_secs(5 * 60);

/// What `auto` reads at a session's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Found {
    /// The screen was locked (or on the secure desktop).
    pub locked: bool,
    /// Nobody had used the computer for [`UNATTENDED_AFTER`].
    pub unattended: bool,
    /// FR-108 P1d — how long ago a person last touched it, as presence's
    /// tracker read it: for the decision's line, never the decision.
    pub person: crate::presence::PersonAgo,
}

/// Should this session's end lock the computer?
pub fn wants_lock(policy: LockOnEnd, found: Found) -> bool {
    match policy {
        LockOnEnd::Never => false,
        LockOnEnd::Always => true,
        LockOnEnd::Auto => found.locked || found.unattended,
    }
}

// ── The owner's policy ──────────────────────────────────────────────────────

static POLICY: AtomicU8 = AtomicU8::new(0);

fn to_u8(p: LockOnEnd) -> u8 {
    match p {
        LockOnEnd::Never => 0,
        LockOnEnd::Auto => 1,
        LockOnEnd::Always => 2,
    }
}

/// Seed (at start-up) or re-seed (after a LOCAL `ConfigSet`) the owner's
/// `lock_on_end`. The next session's start reads it; a session already live
/// keeps the decision taken at its own start.
pub fn set_device_policy(p: LockOnEnd) {
    POLICY.store(to_u8(p), Ordering::Release);
}

/// The owner's policy, as it is now.
pub fn device_policy() -> LockOnEnd {
    match POLICY.load(Ordering::Acquire) {
        1 => LockOnEnd::Auto,
        2 => LockOnEnd::Always,
        _ => LockOnEnd::Never,
    }
}

// ── The server's ask (P3b) ──────────────────────────────────────────────────

/// Whether a server's ask may reach this install, so whether it advertises
/// `lock-on-end`: it has a way to lock, AND the lock can be lifted remotely
/// afterwards. That is the Windows service (its worker is SYSTEM in the
/// console session and reaches the secure desktop) and the Linux root daemon.
/// A per-user install's worker cannot reach the secure desktop, so a lock an
/// admin asked for would leave every later session at a padlock nobody can
/// lift remotely: such an install never advertises it, and the audit records
/// the ask as not enforced. The owner's own `lock_on_end` stays theirs on any
/// install. Read once per process.
pub fn can_honour_ask() -> bool {
    static CAN: OnceLock<bool> = OnceLock::new();
    *CAN.get_or_init(system_install)
}

#[cfg(all(target_os = "windows", feature = "system-context"))]
fn system_install() -> bool {
    use crate::system_context::worker_role::{WorkerRole, probe_self};
    matches!(probe_self(), Ok(WorkerRole::SystemContext))
}

#[cfg(all(target_os = "windows", not(feature = "system-context")))]
fn system_install() -> bool {
    false
}

#[cfg(target_os = "linux")]
fn system_install() -> bool {
    // SAFETY: geteuid has no preconditions and cannot fail.
    unsafe { libc::geteuid() == 0 }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn system_install() -> bool {
    false
}

/// The policy a session runs under: the owner's own, or stricter where the
/// device's access policy asked for stricter (`Request.lock_on_end`). Never
/// looser: the owner's setting is the floor.
pub fn effective_policy(device: LockOnEnd, ask: Option<LockOnEnd>) -> LockOnEnd {
    ask.map_or(device, |a| device.stricter(a))
}

// ── The session's start (FR-164) ────────────────────────────────────────────

/// What a session's start decides with, read before it goes live: the policy
/// it runs under, its ask (P3b) and, under `auto`, what was found then, with
/// the lock reading's words: what was read (`locked`, `secure_desktop`,
/// `unlocked`, `unknown`) and which reading answered (`wts`, `desktop`,
/// `hint`, `none`); `-` when nothing was read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Start {
    policy: LockOnEnd,
    ask: Option<LockOnEnd>,
    found: Found,
    lock: &'static str,
    source: &'static str,
}

/// Nothing read: only `auto` reads anything at a session's start.
const NOT_READ: (Found, &str, &str) = (
    Found {
        locked: false,
        unattended: false,
        person: crate::presence::PersonAgo::NotRead,
    },
    "-",
    "-",
);

impl Start {
    /// Read on this thread, for a session that went live with nothing read
    /// before it (the curtain's field check and the tests show a session
    /// directly); it carries no ask.
    fn read_here() -> Start {
        let policy = device_policy();
        let (found, lock, source) = if policy == LockOnEnd::Auto {
            probe_found()
        } else {
            NOT_READ
        };
        Start {
            policy,
            ask: None,
            found,
            lock,
            source,
        }
    }

    /// Read for an async caller, off the runtime's threads ([`read_auto`]).
    async fn read(ask: Option<LockOnEnd>) -> Start {
        let policy = effective_policy(device_policy(), ask);
        let (found, lock, source) = read_auto(policy).await;
        Start {
            policy,
            ask,
            found,
            lock,
            source,
        }
    }
}

/// What `auto` needs at a session's start, under `policy`. FR-164 P2a — on
/// Windows the lock is `auto`'s kind's one read in flight in `lock_state`
/// ([`read_in_flight`]), and presence's tracker reads who is at the computer
/// from it; elsewhere the reading runs through `spawn_blocking`
/// ([`read_off_runtime`]): logind's hint on Linux, a Mac's own, not WTS.
async fn read_auto(policy: LockOnEnd) -> (Found, &'static str, &'static str) {
    #[cfg(target_os = "windows")]
    {
        read_in_flight(
            policy,
            crate::lock_state::READ_BOUND,
            crate::lock_state::locked_or_secure_soon(crate::lock_state::Caller::LockOnEnd),
            found_with,
        )
        .await
    }
    #[cfg(not(target_os = "windows"))]
    {
        read_off_runtime(policy, crate::lock_state::READ_BOUND, probe_found).await
    }
}

/// FR-164 P2a — `auto`'s reading at a session's start on Windows: the lock
/// through `read`, `auto`'s kind's one read in flight, joined by every start
/// that reads meanwhile, which waits `bound` at most and holds no thread while
/// it waits; then what was found from that lock (`found`). Nothing is read
/// under `never` or `always`: `read` is never polled. A reading past its
/// bound, or whose probe panicked, is nothing answered (D3): read as locked,
/// so `auto` locks at the end, and each start says so, as
/// [`read_off_runtime`] does. So is a start whose kind is at its cap of
/// readings past their ceiling, which starts none: the cap says so, once per
/// run, and the start adds no line of its own.
#[cfg(any(target_os = "windows", test))]
async fn read_in_flight<R>(
    policy: LockOnEnd,
    bound: Duration,
    read: R,
    found: impl FnOnce(crate::lock_state::LockedOrSecure) -> (Found, &'static str, &'static str),
) -> (Found, &'static str, &'static str)
where
    R: std::future::Future<Output = crate::lock_state::Came<crate::lock_state::LockedOrSecure>>,
{
    use crate::lock_state::Came;
    if policy != LockOnEnd::Auto {
        return NOT_READ;
    }
    match read.await {
        Came::Answer(lock) => found(lock),
        Came::Panicked => {
            warn!(
                "lock_on_end: the lock reading at a session's start did not return; read as nothing answered"
            );
            nothing_answered()
        }
        Came::Late => {
            warn!(
                bound_ms = bound.as_millis() as u64,
                caller = ?crate::lock_state::Caller::LockOnEnd,
                "lock_on_end: the lock reading at a session's start did not return within its bound; read as nothing answered"
            );
            nothing_answered()
        }
        Came::Capped => nothing_answered(),
    }
}

/// What `auto` needs at a session's start, read under `policy` through
/// `probe`: nothing under `never` or `always`, and under `auto` through
/// `spawn_blocking`, waited for `bound` at most. The reading asks WTS
/// (loginctl on Linux), which can answer slowly while sessions change: a
/// runtime worker thread must not wait on it, and the signalling loop that
/// awaits this waits no longer than `bound`. A reading that did not return in
/// time, or at all (its probe panicked), is nothing answered (D3): read as
/// locked, so `auto` locks at the end. One past the bound is left to finish
/// on its own: its handle drops with the timeout. FR-164 P2a — off Windows;
/// Windows reads through [`read_in_flight`].
#[cfg(any(not(target_os = "windows"), test))]
async fn read_off_runtime<F>(
    policy: LockOnEnd,
    bound: Duration,
    probe: F,
) -> (Found, &'static str, &'static str)
where
    F: FnOnce() -> (Found, &'static str, &'static str) + Send + 'static,
{
    if policy != LockOnEnd::Auto {
        return NOT_READ;
    }
    match tokio::time::timeout(bound, tokio::task::spawn_blocking(probe)).await {
        Ok(Ok(read)) => read,
        Ok(Err(e)) => {
            warn!(error = %e, "lock_on_end: the lock reading at a session's start did not return; read as nothing answered");
            nothing_answered()
        }
        Err(_) => {
            warn!(
                bound_ms = bound.as_millis() as u64,
                caller = ?crate::lock_state::Caller::LockOnEnd,
                "lock_on_end: the lock reading at a session's start did not return within its bound; read as nothing answered"
            );
            nothing_answered()
        }
    }
}

/// Nothing answered at a session's start (D3), as `auto` reads it: locked, so
/// the end locks.
fn nothing_answered() -> (Found, &'static str, &'static str) {
    let lock = crate::lock_state::LockedOrSecure::UNREAD;
    (
        found_from(lock, None),
        lock.state_word(),
        lock.source_word(),
    )
}

/// Each session's start, from its request until it goes live.
fn starts() -> &'static Mutex<HashMap<ObjectId, Start>> {
    static STARTS: OnceLock<Mutex<HashMap<ObjectId, Start>>> = OnceLock::new();
    STARTS.get_or_init(Default::default)
}

/// Read a session's start before it goes live, with its ask (`None` asks
/// nothing). The async caller awaits the reading here, and the session's
/// start ([`session_started`]) takes what it found, synchronously with the
/// session going live, so no end can come between the two. A second read for
/// the same session replaces the first; an end before the session went live
/// drops it.
pub async fn read_start(session: ObjectId, ask: Option<LockOnEnd>) {
    let start = Start::read(ask).await;
    stash(session, start);
}

fn stash(session: ObjectId, start: Start) {
    starts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .insert(session, start);
}

fn take_start(session: &ObjectId) -> Option<Start> {
    starts()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(session)
}

// ── Which end locks ─────────────────────────────────────────────────────────

/// The live sessions and their decisions, and whether an end since the last
/// lock asked for one. The decisions live here, not on the screen, so they are
/// tested without locking anything.
#[derive(Default)]
pub struct Tracker {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    live: HashMap<ObjectId, bool>,
    pending: bool,
}

impl Tracker {
    pub fn new() -> Self {
        Self::default()
    }

    /// A session went live. A second start for the same session (a re-offer
    /// builds a new peer under the same id) keeps the FIRST decision: what
    /// `auto` found then is what it must restore, not what the session has
    /// made of the screen since.
    pub fn started(&self, session: ObjectId, policy: LockOnEnd, found: Found) {
        let wants = wants_lock(policy, found);
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.live.entry(session).or_insert(wants);
    }

    /// A session ended. `true` when this end should lock now: it was the last
    /// live session, and it or an earlier one since the last lock asked for
    /// it. An end for a session never started here changes nothing.
    pub fn ended(&self, session: &ObjectId) -> bool {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let Some(wants) = s.live.remove(session) else {
            return false;
        };
        s.pending |= wants;
        if s.live.is_empty() && s.pending {
            s.pending = false;
            return true;
        }
        false
    }

    /// A session that never went live after all (its answer never left): it
    /// leaves without a say.
    pub fn forget(&self, session: &ObjectId) {
        let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        s.live.remove(session);
    }
}

fn tracker() -> &'static Tracker {
    static TRACKER: OnceLock<Tracker> = OnceLock::new();
    TRACKER.get_or_init(Tracker::new)
}

// ── The production hooks (the indicator's show and hide) ────────────────────

/// The session went live: its policy (the owner's, made stricter by the
/// session's ask, if any) and what `auto` needs, as read before it went live
/// ([`read_start`]), or read now when nothing was. The decision is recorded
/// here, synchronously with the session going live.
pub fn session_started(session: ObjectId) {
    let Start {
        policy,
        ask,
        found,
        lock,
        source,
    } = take_start(&session).unwrap_or_else(Start::read_here);
    // FR-164 — with the lock reading's words (`lock=`, `source=`; [`Start`]).
    if policy != LockOnEnd::Never {
        info!(%session, ?policy, ?ask, locked = found.locked, unattended = found.unattended,
            lock = %lock, source = %source, person_ms_ago = %found.person,
            locks_at_end = wants_lock(policy, found), "lock_on_end: decided at the session's start");
    }
    tracker().started(session, policy, found);
}

/// FR-164 — what `auto` found, from one lock reading and presence's tracker.
/// The lock as every caller reads it: locked, or input on a secure desktop
/// (`lock_state::console_lock_or_secure_desktop`); when nothing could answer
/// (D3), as locked, so the end locks. Nobody at the computer: no PERSON's
/// input for [`UNATTENDED_AFTER`] ([`unattended`]).
fn found_from(lock: crate::lock_state::LockedOrSecure, person_ms_ago: Option<u64>) -> Found {
    Found {
        locked: lock.held().unwrap_or(true),
        unattended: unattended(person_ms_ago),
        person: crate::presence::PersonAgo::known(person_ms_ago),
    }
}

/// FR-164 AC3 — nobody at the computer: presence's tracker last saw a
/// person's input at least [`UNATTENDED_AFTER`] ago. The session's idle clock
/// moves for the controller's injections and for keep busy's own moves too;
/// the tracker explains those, so neither is a person here. No person's input
/// known (the idle clock could not be read) is never an empty chair.
fn unattended(person_ms_ago: Option<u64>) -> bool {
    person_ms_ago.is_some_and(|ago| ago >= UNATTENDED_AFTER.as_millis() as u64)
}

/// The session ended, by whatever path. Locks when this was the last live
/// session and the decisions say so, on a thread of its own: the OS call may
/// take a moment, and the session's teardown must not wait on it.
pub fn session_ended(session: ObjectId) {
    // A start read for a session that ended before it went live goes with it.
    let _ = take_start(&session);
    if tracker().ended(&session) {
        std::thread::spawn(move || match lock_now() {
            Ok(()) => {
                info!(%session, "lock_on_end: the last session ended; the computer is locked")
            }
            Err(e) => {
                warn!(%session, error = %e, "lock_on_end: the last session ended, but the computer could not be locked")
            }
        });
    }
}

/// A session that never went live (its answer never left).
pub fn session_aborted(session: ObjectId) {
    let _ = take_start(&session);
    tracker().forget(&session);
}

// ── The platform ────────────────────────────────────────────────────────────

/// What `auto` found at the start, with the lock reading's words. FR-164 —
/// one reading through presence: the lock as every caller reads it, and the
/// idle from presence's tracker, which tells a person's input from the
/// machine's (AC3).
#[cfg(target_os = "windows")]
fn probe_found() -> (Found, &'static str, &'static str) {
    match crate::presence::read_as(crate::lock_state::Caller::LockOnEnd) {
        Some(r) => (
            found_from(r.lock, r.person_ms_ago),
            r.lock.state_word(),
            r.lock.source_word(),
        ),
        // Presence samples on every Windows host; nothing read is nothing
        // found.
        None => (Found::default(), "-", "-"),
    }
}

/// FR-164 P2a — Windows: what `auto` found from a lock read in flight
/// ([`read_in_flight`]), with presence's tracker, which tells a person's
/// input from the machine's (AC3).
#[cfg(target_os = "windows")]
fn found_with(lock: crate::lock_state::LockedOrSecure) -> (Found, &'static str, &'static str) {
    let r = crate::presence::read_with(lock);
    (
        found_from(r.lock, r.person_ms_ago),
        r.lock.state_word(),
        r.lock.source_word(),
    )
}

#[cfg(all(target_os = "windows", not(test)))]
fn lock_now() -> Result<(), String> {
    use windows_sys::Win32::System::Shutdown::LockWorkStation;
    // SAFETY: no arguments; fails (FALSE) where there is no interactive
    // session to lock, which is reported, never retried.
    if unsafe { LockWorkStation() } != 0 {
        Ok(())
    } else {
        Err(format!(
            "LockWorkStation failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// seat0's active session, as logind names it.
#[cfg(target_os = "linux")]
pub(crate) fn linux_active_session() -> Option<String> {
    let out = std::process::Command::new("loginctl")
        .args(["show-seat", "seat0", "--property=ActiveSession", "--value"])
        .output()
        .ok()?;
    let id = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (out.status.success() && !id.is_empty()).then_some(id)
}

#[cfg(target_os = "linux")]
pub(crate) fn linux_session_hint(id: &str, property: &str) -> bool {
    std::process::Command::new("loginctl")
        .args([
            "show-session",
            id,
            &format!("--property={property}"),
            "--value",
        ])
        .output()
        .ok()
        .is_some_and(|o| o.status.success() && String::from_utf8_lossy(&o.stdout).trim() == "yes")
}

#[cfg(target_os = "linux")]
fn probe_found() -> (Found, &'static str, &'static str) {
    let found = match linux_active_session() {
        // FR-108 P1d — logind's hints, not presence's tracker: no person time.
        Some(id) => Found {
            locked: linux_session_hint(&id, "LockedHint"),
            unattended: linux_session_hint(&id, "IdleHint"),
            person: crate::presence::PersonAgo::NotRead,
        },
        // No active graphical session: nobody is at it.
        None => Found {
            locked: false,
            unattended: true,
            person: crate::presence::PersonAgo::NotRead,
        },
    };
    // FR-164 — logind's hint answered.
    let lock = crate::lock_state::LockedOrSecure::hint(found.locked);
    (found, lock.state_word(), lock.source_word())
}

#[cfg(all(target_os = "linux", not(test)))]
fn lock_now() -> Result<(), String> {
    let id = linux_active_session().ok_or("seat0 has no active session to lock")?;
    let out = std::process::Command::new("loginctl")
        .args(["lock-session", &id])
        .output()
        .map_err(|e| format!("loginctl: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "loginctl lock-session {id}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn probe_found() -> (Found, &'static str, &'static str) {
    (Found::default(), "-", "-")
}

#[cfg(not(any(target_os = "windows", target_os = "linux", test)))]
fn lock_now() -> Result<(), String> {
    Err("locking the screen is not supported on this platform yet".into())
}

/// A cell never locks the machine it runs on: a session's end in a cell (the
/// indicator's cells end theirs) takes this stand-in, which locks nothing,
/// whatever the owner's policy reads while it runs (another cell sets it).
#[cfg(test)]
fn lock_now() -> Result<(), String> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::presence::PersonAgo;

    const LOCKED: Found = Found {
        locked: true,
        unattended: false,
        person: PersonAgo::NotRead,
    };
    const AWAY: Found = Found {
        locked: false,
        unattended: true,
        person: PersonAgo::NotRead,
    };
    const HERE: Found = Found {
        locked: false,
        unattended: false,
        person: PersonAgo::NotRead,
    };

    /// The table in this module's documentation, cell by cell.
    #[test]
    fn the_policy_and_what_was_found_decide() {
        use LockOnEnd::*;
        for found in [LOCKED, AWAY, HERE] {
            assert!(!wants_lock(Never, found), "{found:?}");
            assert!(wants_lock(Always, found), "{found:?}");
        }
        assert!(wants_lock(Auto, LOCKED));
        assert!(wants_lock(Auto, AWAY));
        assert!(!wants_lock(Auto, HERE));
    }

    /// FR-164 (D5) — `auto` finds the screen locked when the session this device
    /// shows reports a lock, and when input is on a secure desktop while it reads
    /// unlocked; when nothing could answer (D3), as locked, so the end locks.
    #[test]
    fn auto_finds_a_lock_a_secure_desktop_or_a_lock_it_cannot_read() {
        use crate::lock_state::{LockState, stand_in};
        let recent = Some(1_000);
        for (read, locked) in [
            (stand_in::wts(LockState::Locked), true),
            (stand_in::secure_desktop(), true),
            (stand_in::nothing(false), true),
            (stand_in::nothing(true), true),
            (stand_in::wts(LockState::Unlocked), false),
        ] {
            let found = found_from(read, recent);
            assert_eq!(found.locked, locked, "{read:?}");
            assert_eq!(wants_lock(LockOnEnd::Auto, found), locked, "{read:?}");
        }
    }

    /// FR-164 AC3 — `auto`'s idle is presence's: keep busy's own moves keep
    /// the session's idle clock moving, and still leave the console
    /// unattended; a person's input inside the window does not.
    #[test]
    fn keep_busy_s_moves_alone_leave_the_console_unattended() {
        use crate::lock_state::{LockState, stand_in};
        use crate::presence::Tracker;
        let minute = 60_000u32;
        let mut t = Tracker::default();
        // The first reading is a person's.
        t.observe(1_000, &[]);
        // Keep busy moves the pointer once a minute for six minutes.
        let mut tick = 1_000;
        for _ in 0..6 {
            tick += minute;
            t.observe(tick, &[None, Some(tick)]);
        }
        let now = tick + 10;
        let unlocked = stand_in::wts(LockState::Unlocked);
        let found = found_from(unlocked, t.person_ms_ago(now));
        assert!(found.unattended && !found.locked, "{found:?}");
        assert!(wants_lock(LockOnEnd::Auto, found));
        // Half a minute later a person touches the input: no machine input
        // explains it. A minute after that, someone is at the computer.
        t.observe(tick + minute / 2, &[None, Some(tick)]);
        let found = found_from(unlocked, t.person_ms_ago(tick + minute / 2 + minute));
        assert!(!found.unattended, "{found:?}");
        assert!(!wants_lock(LockOnEnd::Auto, found));
    }

    /// FR-164 AC3 — the window's edge, and no person's input known: never an
    /// empty chair.
    #[test]
    fn unattended_is_a_persons_input_older_than_the_window() {
        let window = UNATTENDED_AFTER.as_millis() as u64;
        assert!(unattended(Some(window)));
        assert!(unattended(Some(window + 1)));
        assert!(!unattended(Some(window - 1)));
        assert!(!unattended(None));
    }

    #[test]
    fn one_session_locks_at_its_end_only_when_it_asked() {
        let t = Tracker::new();
        let (a, b) = (ObjectId::new(), ObjectId::new());
        t.started(a, LockOnEnd::Auto, HERE);
        assert!(
            !t.ended(&a),
            "found unlocked with someone there: left as it was"
        );
        t.started(b, LockOnEnd::Auto, LOCKED);
        assert!(t.ended(&b), "found locked: locked again");
    }

    /// A session that ends while another is live waits: the lock comes at the
    /// last end, and only once.
    #[test]
    fn the_lock_waits_for_the_last_session() {
        let t = Tracker::new();
        let (a, b, c) = (ObjectId::new(), ObjectId::new(), ObjectId::new());
        t.started(a, LockOnEnd::Always, HERE);
        t.started(b, LockOnEnd::Never, HERE);
        assert!(!t.ended(&a), "b is still live");
        assert!(t.ended(&b), "the last end locks, for a's sake");
        t.started(c, LockOnEnd::Never, HERE);
        assert!(
            !t.ended(&c),
            "the lock was taken; nothing is pending any more"
        );
    }

    /// A re-offer starts the same session again: the first decision stands.
    #[test]
    fn a_re_offer_keeps_the_first_decision() {
        let t = Tracker::new();
        let a = ObjectId::new();
        t.started(a, LockOnEnd::Auto, LOCKED);
        // The controller unlocked the screen, then the viewer re-offered.
        t.started(a, LockOnEnd::Auto, HERE);
        assert!(t.ended(&a), "found locked at the start: locked again");
    }

    #[test]
    fn an_unknown_end_or_an_aborted_session_never_locks() {
        let t = Tracker::new();
        assert!(!t.ended(&ObjectId::new()));
        let a = ObjectId::new();
        t.started(a, LockOnEnd::Always, HERE);
        t.forget(&a);
        assert!(!t.ended(&a), "a session that never went live has no say");
        let b = ObjectId::new();
        t.started(b, LockOnEnd::Never, HERE);
        assert!(!t.ended(&b));
    }

    #[test]
    fn the_owner_policy_is_live() {
        set_device_policy(LockOnEnd::Always);
        assert_eq!(device_policy(), LockOnEnd::Always);
        set_device_policy(LockOnEnd::Auto);
        assert_eq!(device_policy(), LockOnEnd::Auto);
        set_device_policy(LockOnEnd::Never);
        assert_eq!(device_policy(), LockOnEnd::Never);
    }

    /// P3b — the server's ask tightens the owner's policy and never loosens
    /// it: the owner's setting is the floor.
    #[test]
    fn an_ask_can_only_tighten_the_owners_policy() {
        use LockOnEnd::*;
        for (device, ask, want) in [
            (Never, None, Never),
            (Never, Some(Auto), Auto),
            (Never, Some(Always), Always),
            (Auto, None, Auto),
            (Auto, Some(Never), Auto),
            (Auto, Some(Always), Always),
            (Always, Some(Never), Always),
            (Always, Some(Auto), Always),
        ] {
            assert_eq!(
                effective_policy(device, ask),
                want,
                "device {device:?}, ask {ask:?}"
            );
        }
    }

    /// P3b — a session's start, with its ask, waits for the session to go
    /// live and is taken there once; a later one replaces an earlier one, and
    /// an end before the session went live drops it. Each start is stashed as
    /// built here, so the cell never reads the owner's policy, which another
    /// cell sets while this one runs.
    #[test]
    fn a_sessions_start_is_taken_once() {
        let asked = |ask: Option<LockOnEnd>| Start {
            policy: effective_policy(LockOnEnd::Never, ask),
            ask,
            found: NOT_READ.0,
            lock: NOT_READ.1,
            source: NOT_READ.2,
        };
        let always = Some(LockOnEnd::Always);
        let s = ObjectId::new();
        stash(s, asked(always));
        let start = take_start(&s).expect("stashed before the session went live");
        assert_eq!((start.policy, start.ask), (LockOnEnd::Always, always));
        assert_eq!((start.found, start.lock, start.source), NOT_READ);
        assert_eq!(take_start(&s), None, "taken once");
        stash(s, asked(always));
        stash(s, asked(None));
        assert_eq!(take_start(&s).map(|st| st.ask), Some(None), "replaced");
        stash(s, asked(always));
        session_aborted(s);
        assert_eq!(take_start(&s), None, "an aborted session's start goes");
        // Never started here, so this end has nothing to lock.
        stash(s, asked(always));
        session_ended(s);
        assert_eq!(take_start(&s), None, "an end before it went live drops it");
        // Another session's start is its own.
        let t = ObjectId::new();
        stash(t, asked(always));
        assert_eq!(take_start(&s), None);
        assert!(take_start(&t).is_some());
        // The session's start takes it (`never`: it wants no lock).
        let never = Start {
            policy: LockOnEnd::Never,
            ask: Some(LockOnEnd::Never),
            found: HERE,
            lock: "-",
            source: "-",
        };
        stash(s, never);
        session_started(s);
        assert_eq!(take_start(&s), None, "the session's start took it");
        session_aborted(s);
    }

    /// FR-164 — `auto`'s start reads the lock off the runtime's threads: the
    /// reading asks WTS, and a slow answer must park no runtime worker
    /// thread. A stand-in probe waits at a gate only a task on this
    /// one-thread runtime opens, so a reading on the runtime's thread is
    /// never let through. Nothing is read under `never` or `always`, and a
    /// reading that panicked is nothing answered: `auto` locks (D3).
    #[tokio::test(flavor = "current_thread")]
    async fn auto_s_start_reads_the_lock_off_the_runtime_s_threads() {
        use crate::lock_state::stand_in::{Gate, WITHIN};
        for policy in [LockOnEnd::Never, LockOnEnd::Always] {
            let read = read_off_runtime(
                policy,
                WITHIN,
                move || -> (Found, &'static str, &'static str) { panic!("read under {policy:?}") },
            )
            .await;
            assert_eq!(read, NOT_READ, "{policy:?}");
        }
        let (gate, keeper) = Gate::kept_by_a_task();
        let (found, _, _) = read_off_runtime(LockOnEnd::Auto, WITHIN * 2, move || {
            let through = gate.wait();
            (
                Found {
                    locked: through,
                    unattended: false,
                    person: PersonAgo::NotRead,
                },
                "locked",
                "wts",
            )
        })
        .await;
        keeper.abort();
        assert!(
            found.locked,
            "auto's reading ran on a runtime thread: no other task could run while it waited"
        );
        let (found, lock, source) = read_off_runtime(LockOnEnd::Auto, WITHIN, || {
            panic!("a stand-in probe that panics")
        })
        .await;
        assert!(
            found.locked && wants_lock(LockOnEnd::Auto, found),
            "{found:?}"
        );
        assert_eq!((lock, source), ("unknown", "none"));
    }

    /// FR-164 — the signalling loop awaits `auto`'s reading at a session's
    /// start, so that wait is bounded: a reading that does not return within
    /// its bound is nothing answered, read as locked so `auto` locks at the
    /// end, with one WARN that names the bound and the caller, and the reading
    /// is left to finish on its own.
    #[tokio::test(flavor = "current_thread")]
    async fn auto_s_start_reading_past_its_bound_is_nothing_answered() {
        use crate::lock_state::stand_in::{Stuck, WITHIN};
        const BOUND: Duration = Duration::from_millis(100);
        let heard = roomler_log_capture::Captured::default();
        let _log = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        let (stuck, let_go) = Stuck::new();
        let reading = read_off_runtime(LockOnEnd::Auto, BOUND, move || {
            stuck.wait();
            (Found::default(), "unlocked", "wts")
        });
        let (found, lock, source) = tokio::time::timeout(WITHIN, reading)
            .await
            .expect("auto's reading came back within its bound though the probe did not");
        assert!(
            found.locked && wants_lock(LockOnEnd::Auto, found),
            "{found:?}"
        );
        assert_eq!((lock, source), ("unknown", "none"));
        let text = heard.text();
        assert_eq!(
            text.matches("did not return within its bound").count(),
            1,
            "{text}"
        );
        assert!(
            text.contains("bound_ms=100") && text.contains("caller=LockOnEnd"),
            "{text}"
        );
        drop(let_go);
    }

    /// FR-164 P2a (AC8) — `auto`'s readings at many sessions' starts leave
    /// one read in flight (Windows' path, [`read_in_flight`]): eight starts
    /// under `auto`, while WTS does not answer, enter the probe once, and
    /// each start, within its bound, is nothing answered, read as locked,
    /// each saying so as before. Nothing is read under `never` or `always`;
    /// an answer is what was found from it, and a probe that panicked is
    /// nothing answered too. A start whose kind is at its cap is nothing
    /// answered, and says no bound was missed: the cap says so.
    #[tokio::test(flavor = "current_thread")]
    async fn many_auto_reads_leave_one_read_in_flight() {
        use crate::lock_state::stand_in::{self, Stuck};
        use crate::lock_state::{Caller, Came, LockState, Warns, read_soon};
        use std::sync::Arc;
        use std::sync::atomic::AtomicUsize;
        const N: usize = 8;
        const BOUND: Duration = Duration::from_millis(200);
        const SAID: &str = "did not return within its bound";
        let heard = roomler_log_capture::Captured::default();
        let _log = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        let slot = stand_in::fresh();
        let (stuck, let_go) = Stuck::new();
        let stuck = Arc::new(stuck);
        let entered = Arc::new(AtomicUsize::new(0));
        let read = || {
            let (stuck, entered) = (Arc::clone(&stuck), Arc::clone(&entered));
            let read = move || {
                entered.fetch_add(1, Ordering::Relaxed);
                stuck.wait();
                stand_in::wts(LockState::Unlocked)
            };
            read_soon(
                slot,
                stand_in::SHARED,
                Caller::LockOnEnd,
                BOUND,
                Warns::Caller,
                read,
            )
        };
        let nothing_found =
            |_: crate::lock_state::LockedOrSecure| -> (Found, &'static str, &'static str) {
                unreachable!("nothing answered")
            };
        for policy in [LockOnEnd::Never, LockOnEnd::Always] {
            let reading = read_in_flight(policy, BOUND, read(), nothing_found).await;
            assert_eq!(reading, NOT_READ, "{policy:?}");
        }
        assert_eq!(
            entered.load(Ordering::Relaxed),
            0,
            "read under never or always"
        );
        let mut starts = tokio::task::JoinSet::new();
        for _ in 0..N {
            let reading = read();
            starts.spawn(async move {
                let began = std::time::Instant::now();
                let found = read_in_flight(LockOnEnd::Auto, BOUND, reading, nothing_found).await;
                (found, began.elapsed())
            });
        }
        while let Some(start) = starts.join_next().await {
            let ((found, lock, source), took) = start.unwrap();
            assert!(
                found.locked && wants_lock(LockOnEnd::Auto, found),
                "{found:?}"
            );
            assert_eq!((lock, source), ("unknown", "none"));
            assert!(
                took < BOUND + Duration::from_secs(2),
                "a start waited {took:?}"
            );
        }
        // The kind's reader enters the probe, once for every start.
        tokio::time::timeout(stand_in::WITHIN, async {
            while entered.load(Ordering::Relaxed) == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the kind's reader enters the probe");
        assert_eq!(
            entered.load(Ordering::Relaxed),
            1,
            "one read in flight for every start"
        );
        let text = heard.text();
        assert_eq!(text.matches(SAID).count(), N, "{text}");
        assert!(
            text.contains("bound_ms=200") && text.contains("caller=LockOnEnd"),
            "{text}"
        );
        drop(let_go);
        // An answer is what was found from it; a probe that panicked is
        // nothing answered.
        let locked = stand_in::wts(LockState::Locked);
        let (found, lock, source) = read_in_flight(
            LockOnEnd::Auto,
            BOUND,
            async move { Came::Answer(locked) },
            |lock| {
                (
                    found_from(lock, None),
                    lock.state_word(),
                    lock.source_word(),
                )
            },
        )
        .await;
        assert!(found.locked, "{found:?}");
        assert_eq!((lock, source), ("locked", "wts"));
        let (found, lock, source) = read_in_flight(
            LockOnEnd::Auto,
            BOUND,
            async { Came::Panicked },
            nothing_found,
        )
        .await;
        assert!(found.locked, "{found:?}");
        assert_eq!((lock, source), ("unknown", "none"));
        // At the cap no read started: nothing answered, and no line that
        // says a bound was missed.
        let (found, lock, source) = read_in_flight(
            LockOnEnd::Auto,
            BOUND,
            async { Came::Capped },
            nothing_found,
        )
        .await;
        assert!(found.locked, "{found:?}");
        assert_eq!((lock, source), ("unknown", "none"));
        let text = heard.saw(SAID);
        assert_eq!(text.matches(SAID).count(), N, "{text}");
    }

    /// FR-108 P1d — what `auto` found carries how long ago a person last
    /// touched the computer, as presence's tracker read it: a number, `none`
    /// when no person's input is known or nothing answered in time, `-` when
    /// nothing was read. It decides nothing.
    #[test]
    fn what_auto_found_carries_the_person_time_and_decides_nothing_by_it() {
        use crate::lock_state::{LockState, stand_in};
        let unlocked = stand_in::wts(LockState::Unlocked);
        let five_min = UNATTENDED_AFTER.as_millis() as u64;
        let here = found_from(unlocked, Some(180));
        assert_eq!(here.person, PersonAgo::Ms(180));
        assert_eq!(found_from(unlocked, None).person, PersonAgo::NotKnown);
        assert_eq!(
            found_from(unlocked, Some(five_min)).person,
            PersonAgo::Ms(five_min)
        );
        assert_eq!(nothing_answered().0.person.to_string(), "none");
        assert_eq!(NOT_READ.0.person.to_string(), "-");
        for (found, wants) in [
            (here, false),
            (found_from(unlocked, None), false),
            (found_from(unlocked, Some(five_min)), true),
            (
                found_from(stand_in::wts(LockState::Locked), Some(180)),
                true,
            ),
        ] {
            let unread = Found {
                person: PersonAgo::NotRead,
                ..found
            };
            assert_eq!(wants_lock(LockOnEnd::Auto, found), wants, "{found:?}");
            assert_eq!(wants_lock(LockOnEnd::Auto, unread), wants, "{found:?}");
        }
    }

    /// FR-108 P1d — the start's decision line says the person time beside the
    /// lock words. The session wants no lock and leaves without a say, so the
    /// cell changes no other cell's sessions.
    #[test]
    fn the_start_s_line_says_how_long_ago_a_person_was_there() {
        use crate::lock_state::{LockState, stand_in};
        let heard = roomler_log_capture::Captured::default();
        let _log = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        let s = ObjectId::new();
        let lock = stand_in::wts(LockState::Unlocked);
        stash(
            s,
            Start {
                policy: LockOnEnd::Auto,
                ask: None,
                found: found_from(lock, Some(180)),
                lock: lock.state_word(),
                source: lock.source_word(),
            },
        );
        session_started(s);
        session_aborted(s);
        let text = heard.saw("lock_on_end: decided at the session's start");
        for field in [
            "lock=unlocked",
            "source=wts",
            "person_ms_ago=180",
            "locks_at_end=false",
        ] {
            assert!(text.contains(field), "{field}: {text}");
        }
    }
}
