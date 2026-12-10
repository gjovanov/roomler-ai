// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-108 — is someone using this screen?
//!
//! Display match may switch the host's display only where nobody is using it.
//! "Nobody" means what FR-99's `lock_on_end` means by it: no local input for
//! [`crate::lock_on_end::UNATTENDED_AFTER`]. It is read FR-92's way, with no
//! hook, no raw input and no key polling: the session's idle clock
//! (`GetLastInputInfo`). That clock moves for every input, the person's and the
//! machine's alike (FR-108 P0 measured both), so this module follows it and
//! keeps the last move that the machine does not explain:
//!
//! - the controller's injections (`keep_busy::note_remote_input`, noted by the
//!   input arbiter for every injected event);
//! - keep busy's own pointer moves (`keep_busy::note_own_move`).
//!
//! What it answers ([`Presence`]):
//! - **Locked:** the secure desktop is up. The worker cannot switch it anyway
//!   (P0: `ChangeDisplaySettingsExW` returned `-1` there).
//! - **Attended:** unlocked, and a person touched the input within the window.
//! - **Unattended:** unlocked, and nobody has, for at least that long.
//!
//! Before the first reading nothing is known, and an unknown is never read as
//! "nobody": the first reading counts its last input as a person's.
//!
//! **Linux, an X11 session (FR-97 P3e-2).** The same tracker, fed by the X
//! server's idle clock (MIT-SCREEN-SAVER `ms_since_user_input`, which XTest
//! input resets as `GetLastInputInfo` counts injected input) and logind's
//! `LockedHint`, as the session's lock-hint emitter (FR-97 P3b) reads it every
//! two seconds: each read is a `loginctl` run, which a sampler twice a second
//! for the daemon's life would pay forever. The X server reports how long ago,
//! not when, so a reading is turned into a tick on [`os_tick`]'s clock and held
//! steady across the read's own jitter ([`steady`]). It samples only where
//! display match can switch a real X11 display (`display_match::x11_offered`);
//! everywhere else the answer stays `Attended`, as before.
//!
//! **A Mac (FR-97 P2d-2b).** The same tracker again, fed by the HID idle clock
//! (`CGEventSourceSecondsSinceLastEventType` over the HID system state) and the
//! session's lock as keep busy's Mac host reads it. Measured on a tart Mac: the
//! controller's injected events move that clock as a person's input does, so
//! the tracker explains them as it does on Windows; and a smaller display mode,
//! which clamps the pointer to its edge, moves the session's COMBINED clock but
//! not the HID one, so a Mac needs no X11-style "our own switch" exception. It
//! samples only where display match can switch (`display_match::mac_offered`).

#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
use std::sync::Mutex;
use std::time::Duration;

/// A move of the idle clock within this of a machine input's tick is that
/// input. Both are the same `GetTickCount` clock; the slack covers the system
/// timer (10–16 ms) and the time between the injector noting an input and the
/// OS recording it.
pub const MACHINE_SLACK_MS: u32 = 250;

/// How often the sampler reads the idle clock.
pub const SAMPLE_EVERY: Duration = Duration::from_millis(500);

/// FR-97 P3e-2 — Linux: two readings of the X idle clock within this of each
/// other name the same input. "Now minus the idle time" moves by the read's
/// own latency from one reading to the next, and the tracker would take every
/// such move for a new input, a person's.
pub const STEADY_MS: u32 = 50;

/// Who is at the screen, as display match needs to know it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Presence {
    /// The secure desktop is up: locked, or the logon screen.
    Locked,
    /// A person touched the input within the window.
    Attended,
    /// Nobody has, for at least the window.
    Unattended,
}

/// The decision. `person_ms_ago` is `None` when no person's input is known,
/// which only happens where the idle clock cannot be read; that is never
/// taken for an empty chair. `away_since_lock` (P1b): the screen locked after
/// the person's last input and they have not touched it since, so whoever
/// unlocked it was the machine (the controller typing the password through
/// the session). A person who locked their screen and walked away a minute ago
/// is not at it, whatever the window says.
pub fn decide(
    locked: bool,
    person_ms_ago: Option<u64>,
    away_since_lock: bool,
    window: Duration,
) -> Presence {
    if locked {
        return Presence::Locked;
    }
    if away_since_lock {
        return Presence::Unattended;
    }
    match person_ms_ago {
        Some(ago) if ago >= window.as_millis() as u64 => Presence::Unattended,
        _ => Presence::Attended,
    }
}

/// `a - b` on the wrapping 32-bit tick clock, signed.
fn tick_delta(a: u32, b: u32) -> i64 {
    i64::from(a.wrapping_sub(b) as i32)
}

/// Follows the idle clock and keeps the last move that was a person's, and
/// when the screen last locked.
#[derive(Debug, Default)]
pub struct Tracker {
    last_input: Option<u32>,
    last_person: Option<u32>,
    /// P1b — the tick of the reading that first saw the screen locked (after
    /// an unlocked one, or as the very first reading).
    last_lock: Option<u32>,
    was_locked: bool,
}

impl Tracker {
    /// One reading of the idle clock (`input`), with the ticks of the latest
    /// machine inputs (the controller's injection, keep busy's move). The first
    /// reading is a person's whatever it is: nothing proves otherwise.
    pub fn observe(&mut self, input: u32, machine: &[Option<u32>]) {
        let first = self.last_input.is_none();
        if self.last_input == Some(input) {
            return;
        }
        self.last_input = Some(input);
        let explained = machine
            .iter()
            .flatten()
            .any(|&m| tick_delta(input, m).abs() <= i64::from(MACHINE_SLACK_MS));
        if first || !explained {
            self.last_person = Some(input);
        }
    }

    /// How long ago the last person's input was, at `now`.
    pub fn person_ms_ago(&self, now: u32) -> Option<u64> {
        self.last_person.map(|p| tick_delta(now, p).max(0) as u64)
    }

    /// P1b — one reading of the lock state, at `now`.
    pub fn observe_lock(&mut self, locked: bool, now: u32) {
        if locked && !self.was_locked {
            self.last_lock = Some(now);
        }
        self.was_locked = locked;
    }

    /// P1b — the screen locked after the person's last input: they left, and
    /// whoever unlocked it since did so as the machine. An input at the very
    /// tick of the lock reading counts as before it (the press that locked).
    /// With no person's input known this is false: never an empty chair.
    pub fn away_since_lock(&self) -> bool {
        matches!((self.last_lock, self.last_person), (Some(l), Some(p)) if tick_delta(p, l) <= 0)
    }
}

#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
static TRACKER: Mutex<Tracker> = Mutex::new(Tracker {
    last_input: None,
    last_person: None,
    last_lock: None,
    was_locked: false,
});

/// The OS input clock: Windows' `GetTickCount`, the clock `GetLastInputInfo`
/// reports in. Linux (FR-97 P3e-2) and a Mac (P2d-2b): this process's
/// monotonic clock in milliseconds, plus one so a tick is never the `0` keep
/// busy reads as "none yet"; the X idle clock, or the Mac's HID one, is turned
/// into ticks of it. Elsewhere `0`, which nothing here reads.
pub fn os_tick() -> u32 {
    #[cfg(target_os = "windows")]
    {
        // SAFETY: no arguments, no failure mode.
        unsafe { windows_sys::Win32::System::SystemInformation::GetTickCount() }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        static BASE: std::sync::LazyLock<std::time::Instant> =
            std::sync::LazyLock::new(std::time::Instant::now);
        (BASE.elapsed().as_millis() as u32).wrapping_add(1)
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

/// FR-97 P3e-2 — Linux: a reading of the X idle clock, as the tick of the last
/// input, held at `prev` while it stays within [`STEADY_MS`] of it. Pure.
pub fn steady(prev: Option<u32>, estimate: u32) -> u32 {
    match prev {
        Some(p) if tick_delta(estimate, p).abs() <= i64::from(STEADY_MS) => p,
        _ => estimate,
    }
}

/// FR-97 P3e-2 — Linux: the X11 session's idle clock, on a connection of its
/// own. `None` until a display answers; tried again at most every
/// [`x11_idle::RETRY`].
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
mod x11_idle {
    use std::time::{Duration, Instant};

    use x11rb::connection::Connection as _;
    use x11rb::protocol::screensaver::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    pub const RETRY: Duration = Duration::from_secs(30);

    pub struct Idle {
        conn: RustConnection,
        root: u32,
        last: Option<u32>,
    }

    pub static IDLE: std::sync::Mutex<(Option<Idle>, Option<Instant>)> =
        std::sync::Mutex::new((None, None));

    impl Idle {
        fn open() -> Option<Self> {
            let (conn, screen) = x11rb::connect(None)
                .map_err(|e| tracing::info!(%e, "presence: no X connection for the idle clock"))
                .ok()?;
            let root = conn.setup().roots.get(screen)?.root;
            Some(Self {
                conn,
                root,
                last: None,
            })
        }

        fn read(&mut self, now: u32) -> Option<u32> {
            let idle = self
                .conn
                .screensaver_query_info(self.root)
                .ok()?
                .reply()
                .ok()?
                .ms_since_user_input;
            let tick = super::steady(self.last, now.wrapping_sub(idle));
            self.last = Some(tick);
            Some(tick)
        }
    }

    /// The tick of the last input, or `None` when no display answers. A
    /// connection that fails a read is dropped and opened again later.
    pub fn last_input_tick(now: u32) -> Option<u32> {
        let mut slot = IDLE.lock().unwrap_or_else(|p| p.into_inner());
        let (idle, tried) = &mut *slot;
        if idle.is_none() && tried.is_none_or(|t| t.elapsed() >= RETRY) {
            *tried = Some(Instant::now());
            *idle = Idle::open();
        }
        let tick = idle.as_mut()?.read(now);
        if tick.is_none() {
            *idle = None;
        }
        tick
    }
}

/// FR-97 P2d-2b — a Mac: the HID idle clock, read from the session the process
/// runs in (the GUI worker's), turned into a tick of [`os_tick`]'s clock and
/// held steady across the read's own jitter, as X11's is.
#[cfg(all(target_os = "macos", feature = "enigo-input"))]
mod mac_idle {
    use std::sync::Mutex;

    /// `kCGEventSourceStateHIDSystemState`: input only, never the pointer
    /// clamp a display-mode switch makes (measured, FR-97 §8).
    const HID_SYSTEM_STATE: i32 = 1;
    /// `kCGAnyInputEventType`.
    const ANY_INPUT_EVENT: u32 = !0;

    #[link(name = "CoreGraphics", kind = "framework")]
    unsafe extern "C" {
        fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    }

    static LAST: Mutex<Option<u32>> = Mutex::new(None);

    /// The tick of the last input at `now`, `None` when the clock gives no
    /// answer a tick can be made of.
    pub fn last_input_tick(now: u32) -> Option<u32> {
        // SAFETY: a plain getter over constants; no preconditions.
        let secs =
            unsafe { CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, ANY_INPUT_EVENT) };
        if !secs.is_finite() || secs < 0.0 {
            return None;
        }
        let ago_ms = (secs * 1000.0).min(f64::from(u32::MAX)) as u32;
        let mut last = LAST.lock().unwrap_or_else(|p| p.into_inner());
        let tick = super::steady(*last, now.wrapping_sub(ago_ms));
        *last = Some(tick);
        Some(tick)
    }
}

/// FR-97 P2d-2b — the Mac reading: the HID idle clock, and the session's lock
/// as keep busy's Mac host reads it (`None` outside a GUI session reads as
/// unlocked; a switch there fails on its own, as the root half has no display
/// to switch).
#[cfg(all(target_os = "macos", feature = "enigo-input"))]
fn sample() -> crate::lock_state::LockedOrSecure {
    let locked = crate::keep_busy::mac_screen_locked().unwrap_or(false);
    let machine = [
        crate::keep_busy::last_remote_input_tick(),
        crate::keep_busy::last_own_move_tick(),
    ];
    let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(input) = mac_idle::last_input_tick(os_tick()) {
        t.see_hint(input, &machine, locked);
    }
    t.observe_lock(locked, os_tick());
    crate::lock_state::LockedOrSecure::hint(locked)
}

#[cfg(target_os = "windows")]
fn last_input_tick() -> Option<u32> {
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut lii = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    // SAFETY: a stack LASTINPUTINFO with cbSize set, as the API requires.
    (unsafe { GetLastInputInfo(&mut lii) } != 0).then_some(lii.dwTime)
}

/// One reading into the tracker: the idle clock and the lock state. Returns
/// the lock as read, so a caller decides on one reading. FR-164 — the lock
/// from the own state of the session this device shows, a secure desktop from
/// the input desktop (`lock_state::console_lock_or_secure_desktop`, as `caller`).
#[cfg(target_os = "windows")]
fn sample(caller: crate::lock_state::Caller) -> crate::lock_state::LockedOrSecure {
    let read = crate::lock_state::console_lock_or_secure_desktop(caller);
    note(read);
    read
}

/// Windows: the idle clock, and a lock already read, into the tracker.
#[cfg(target_os = "windows")]
fn note(read: crate::lock_state::LockedOrSecure) {
    let machine = [
        crate::keep_busy::last_remote_input_tick(),
        crate::keep_busy::last_own_move_tick(),
    ];
    let mut t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(input) = last_input_tick() {
        t.see(input, &machine, read);
    }
    t.observe_lock(lock_seen(read), os_tick());
}

/// FR-164 P2a — Windows: one reading from a lock read elsewhere, with no
/// read of its own: `lock_on_end`'s `auto` awaits its own kind's read in
/// flight at a session's start, then this puts the idle clock and that lock
/// into the tracker, as a sample does, and reads who is at the screen. The
/// daemon starts the sampler at its own start, before any session.
#[cfg(target_os = "windows")]
pub fn read_with(lock: crate::lock_state::LockedOrSecure) -> Reading {
    note(lock);
    reading_of(lock)
}

/// Pure: what the tracker records as the screen locked (P1b): the session's
/// lock, or input on a secure desktop. FR-164 D3 — a reading nothing could
/// answer is no lock the person left behind.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn lock_seen(read: crate::lock_state::LockedOrSecure) -> bool {
    read.held() == Some(true)
}

/// FR-97 P3e-2 — Linux: logind's `LockedHint`, as the session's P3b emitter
/// last read it (every `lock_state::HINT_POLL` while a session is
/// connected). Each ask is a `loginctl` run, so the sampler never asks itself.
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
static LINUX_LOCKED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// FR-97 P3e-2 — Linux: a reading of logind's lock hint, from the session's
/// P3b emitter, into the tracker: a lock seen after the person's last input
/// means they left (FR-108 P1b).
pub fn note_linux_lock_hint(locked: bool) {
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    {
        LINUX_LOCKED.store(locked, std::sync::atomic::Ordering::Relaxed);
        TRACKER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .observe_lock(locked, os_tick());
    }
    #[cfg(not(all(target_os = "linux", feature = "enigo-input")))]
    let _ = locked;
}

/// FR-97 P3e-2 — the Linux reading: the X idle clock, with the lock as the
/// session's emitter last read it ([`note_linux_lock_hint`]).
#[cfg(all(target_os = "linux", feature = "enigo-input"))]
fn sample() -> crate::lock_state::LockedOrSecure {
    let locked = LINUX_LOCKED.load(std::sync::atomic::Ordering::Relaxed);
    let input = x11_idle::last_input_tick(os_tick());
    if let Some(input) = input {
        // An input inside display match's own mode switch was the switch's:
        // the X server clamping the pointer into a smaller mode moves the idle
        // clock as a person would (FR-97 §8, 0.4.148's release check).
        let switched =
            crate::display_match::own_switch_explains(input, MACHINE_SLACK_MS).then_some(input);
        let machine = [
            crate::keep_busy::last_remote_input_tick(),
            crate::keep_busy::last_own_move_tick(),
            switched,
        ];
        TRACKER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .see_hint(input, &machine, locked);
    }
    crate::lock_state::LockedOrSecure::hint(locked)
}

/// One reading for `caller`: Windows reads the lock as that caller (FR-164's
/// kill switch gives each its own); elsewhere the session's hint, whoever asks.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
fn sample_as(caller: crate::lock_state::Caller) -> crate::lock_state::LockedOrSecure {
    #[cfg(target_os = "windows")]
    {
        sample(caller)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = caller;
        sample()
    }
}

/// The sampler runs on this host: Windows, (FR-97 P3e-2) a Linux X11 session
/// whose real display display match can switch, and (P2d-2b) a Mac process
/// inside a GUI session where it can. Not a supervised Mac's root half, which
/// has no session of its own: its sessions run in the worker.
fn samples() -> bool {
    #[cfg(target_os = "windows")]
    {
        true
    }
    #[cfg(all(target_os = "linux", feature = "enigo-input"))]
    {
        crate::display_match::x11_offered()
    }
    #[cfg(all(target_os = "macos", feature = "enigo-input"))]
    {
        crate::display_match::mac_offered() && crate::keep_busy::mac_screen_locked().is_some()
    }
    #[cfg(not(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    )))]
    {
        false
    }
}

/// Start the sampler (once per process, where [`samples`]): from here on every
/// move of the idle clock is classified. Called when the worker starts, so a
/// request mid-session can tell the controller's input from a person's.
pub fn start() {
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    ))]
    {
        if !samples() {
            return;
        }
        static STARTED: std::sync::Once = std::sync::Once::new();
        STARTED.call_once(|| {
            sample_as(crate::lock_state::Caller::Presence);
            let spawned = std::thread::Builder::new()
                .name("presence".into())
                .spawn(|| {
                    loop {
                        std::thread::sleep(SAMPLE_EVERY);
                        sample_as(crate::lock_state::Caller::Presence);
                    }
                });
            if let Err(e) = spawned {
                tracing::warn!(%e, "presence: the sampler could not start; display match reads every screen as attended");
            }
        });
    }
}

/// FR-164 — one reading, for a decision and its line: who is at the screen,
/// the lock as read (with its words), and how long ago a person last touched
/// the input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub presence: Presence,
    pub lock: crate::lock_state::LockedOrSecure,
    /// `None` where no person's input is known: never an empty chair.
    pub person_ms_ago: Option<u64>,
}

/// Pure: who is at the screen, from one reading. FR-164 D3 — a lock nothing
/// could read is read as locked: display match waits for the unlock.
pub fn decided(
    lock: crate::lock_state::LockedOrSecure,
    person_ms_ago: Option<u64>,
    away_since_lock: bool,
) -> Presence {
    decide(
        lock.held().unwrap_or(true),
        person_ms_ago,
        away_since_lock,
        crate::lock_on_end::UNATTENDED_AFTER,
    )
}

/// One reading where the sampler runs ([`samples`]), the lock read as
/// `caller` reads it; `None` elsewhere.
pub fn read_as(caller: crate::lock_state::Caller) -> Option<Reading> {
    if !samples() {
        return None;
    }
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    ))]
    {
        start();
        Some(reading_of(sample_as(caller)))
    }
    #[cfg(not(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    )))]
    {
        let _ = caller;
        None
    }
}

/// One reading from `lock`, as read, and the tracker as it stands.
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
fn reading_of(lock: crate::lock_state::LockedOrSecure) -> Reading {
    let (ago, away) = {
        let t = TRACKER.lock().unwrap_or_else(|p| p.into_inner());
        (t.person_ms_ago(os_tick()), t.away_since_lock())
    };
    Reading {
        presence: decided(lock, ago, away),
        lock,
        person_ms_ago: ago,
    }
}

/// [`read_as`] for presence's own callers (display match).
pub fn read() -> Option<Reading> {
    read_as(crate::lock_state::Caller::Presence)
}

/// Who is at the screen now. Where nothing [`samples`], nothing is read as
/// empty: `Attended`.
pub fn now() -> Presence {
    read().map_or(Presence::Attended, |r| r.presence)
}

// ── FR-108 P1d: what the tracker gave the person, said ──────────────────────
//
// On 2026-12-10 a controller signed a locked console back in through the
// session, and presence read a person at the screen (FR-108 §8 row 17). No
// line could say which move of the idle clock the tracker had given the
// person, or how long ago that was. P1d's first step says both. It changes no
// decision: `Tracker::observe` is as it was, and the samplers only say what it
// did.

/// FR-108 P1d — a decision line's person time (`person_ms_ago=`): how long
/// ago a person last touched the input, as the decision read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PersonAgo {
    /// `-`: the decision read no presence (`always`, `never`, the daemon's
    /// own virtual desktop, a host where presence does not sample, logind's
    /// idle hint).
    #[default]
    NotRead,
    /// `none`: no person's input is known, which is never an empty chair; or
    /// the reading did not answer in time.
    NotKnown,
    /// That many milliseconds ago.
    Ms(u64),
}

impl PersonAgo {
    /// A reading's own person time.
    pub fn known(ms: Option<u64>) -> Self {
        ms.map_or(Self::NotKnown, Self::Ms)
    }

    /// The person time of a decision that read `read` (`None`: it read none).
    pub fn of(read: Option<Reading>) -> Self {
        read.map_or(Self::NotRead, |r| Self::known(r.person_ms_ago))
    }
}

impl std::fmt::Display for PersonAgo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotRead => f.write_str("-"),
            Self::NotKnown => f.write_str("none"),
            Self::Ms(ms) => write!(f, "{ms}"),
        }
    }
}

/// FR-108 P1d — a move within this of a machine input, either side, is near
/// it: where [`MACHINE_SLACK_MS`] decides, and where the 12-10 read's move
/// landed (293 ms after the controller's Enter).
pub const NEAR: Duration = Duration::from_secs(2);

/// FR-108 P1d — the tracker's line for a move near a machine input is said at
/// most this often.
pub const NEAR_EVERY: Duration = Duration::from_secs(10);

/// FR-108 P1d — the line for any other move is said at most this often: it is
/// a person at work, and one line in five minutes says as much.
pub const FAR_EVERY: Duration = Duration::from_secs(5 * 60);

/// FR-108 P1d — one move of the idle clock that the tracker gave the person.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moved {
    /// The move, on the idle clock's own clock ([`os_tick`]'s): on Windows the
    /// `GetLastInputInfo` value itself.
    pub tick: u32,
    /// The move's tick minus the nearest machine input's: positive when the
    /// move came after it. `None`: no machine input is known.
    pub machine_ms: Option<i64>,
    /// The tracker's first reading, a person's whatever it is.
    pub first: bool,
    /// The first move given to the person since the screen locked: from here
    /// P1b reads them back at the screen ([`Tracker::away_since_lock`] ends).
    pub ends_away: bool,
}

/// FR-108 P1d — what a [`Moved`] is, for its line and how often it is said.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveKind {
    /// The tracker's first reading.
    First,
    /// The first move given to the person since the lock.
    Back,
    /// Within [`NEAR`] of a machine input.
    Near,
    /// Any other.
    Far,
}

impl MoveKind {
    /// The line's word for it.
    pub fn word(self) -> &'static str {
        match self {
            Self::First => "first",
            Self::Back => "back",
            Self::Near => "near",
            Self::Far => "far",
        }
    }
}

impl Moved {
    /// What the move is, for its line and how often it is said.
    pub fn kind(&self) -> MoveKind {
        if self.first {
            MoveKind::First
        } else if self.ends_away {
            MoveKind::Back
        } else if self
            .machine_ms
            .is_some_and(|d| d.unsigned_abs() <= NEAR.as_millis() as u64)
        {
            MoveKind::Near
        } else {
            MoveKind::Far
        }
    }
}

impl Tracker {
    /// FR-108 P1d — [`observe`](Self::observe), and the move it gave the
    /// person: `None` when the idle clock did not move, or when the machine
    /// explains the move. Pure.
    pub fn moved(&mut self, input: u32, machine: &[Option<u32>]) -> Option<Moved> {
        let first = self.last_input.is_none();
        let away = self.away_since_lock();
        let person = self.last_person;
        self.observe(input, machine);
        // `observe` gives a move to the person by making it `last_person`.
        if self.last_person == person {
            return None;
        }
        Some(Moved {
            tick: input,
            machine_ms: nearest_machine(input, machine),
            first,
            ends_away: away && !self.away_since_lock(),
        })
    }

    /// FR-108 P1d — the samplers' [`observe`](Self::observe): one reading of
    /// the idle clock, and the tracker's line ([`say`]) for a move it gave the
    /// person, with `lock` as the same sample read it.
    #[cfg(any(
        target_os = "windows",
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    ))]
    fn see(
        &mut self,
        input: u32,
        machine: &[Option<u32>],
        lock: crate::lock_state::LockedOrSecure,
    ) {
        if let Some(moved) = self.moved(input, machine) {
            let mut lines = LINES.lock().unwrap_or_else(|p| p.into_inner());
            say(&mut lines, moved, lock, os_tick());
        }
    }

    /// FR-108 P1d — [`see`](Self::see) off Windows, where the lock is the
    /// session's hint (logind's, or a Mac's own).
    #[cfg(any(
        all(target_os = "linux", feature = "enigo-input"),
        all(target_os = "macos", feature = "enigo-input")
    ))]
    fn see_hint(&mut self, input: u32, machine: &[Option<u32>], locked: bool) {
        self.see(
            input,
            machine,
            crate::lock_state::LockedOrSecure::hint(locked),
        );
    }
}

/// FR-108 P1d — the move minus the nearest machine input, on the wrapping
/// tick clock. Pure.
fn nearest_machine(input: u32, machine: &[Option<u32>]) -> Option<i64> {
    machine
        .iter()
        .flatten()
        .map(|&m| tick_delta(input, m))
        .min_by_key(|d| d.unsigned_abs())
}

/// FR-108 P1d — how often the tracker's line is said ([`say`]). `first` and
/// `back` always: once per process, and once per lock. A move near a machine
/// input at most every [`NEAR_EVERY`], any other at most every [`FAR_EVERY`],
/// so a desktop in use, which moves no machine input, says at most twelve
/// lines an hour.
#[derive(Debug, Default)]
pub struct Lines {
    /// When a `near` line was last said.
    near: Option<u32>,
    /// When a `far` line, or a `first` or `back` one, was last said.
    far: Option<u32>,
    /// Moves given to the person since the line before that were not said.
    unsaid: u32,
}

impl Lines {
    pub const fn new() -> Self {
        Self {
            near: None,
            far: None,
            unsaid: 0,
        }
    }

    /// Is a move of `kind` said at `now`? `Some(n)` says it, with the `n`
    /// moves left unsaid since the line before; `None` counts it among them.
    pub fn admit(&mut self, kind: MoveKind, now: u32) -> Option<u32> {
        let (last, every) = match kind {
            // Always said, and a `far` line just after would say nothing new.
            MoveKind::First | MoveKind::Back => (&mut self.far, Duration::ZERO),
            MoveKind::Near => (&mut self.near, NEAR_EVERY),
            MoveKind::Far => (&mut self.far, FAR_EVERY),
        };
        let every = every.as_millis() as i64;
        if last.is_some_and(|l| (0..every).contains(&tick_delta(now, l))) {
            self.unsaid = self.unsaid.saturating_add(1);
            return None;
        }
        *last = Some(now);
        Some(std::mem::take(&mut self.unsaid))
    }
}

/// The samplers' [`Lines`].
#[cfg(any(
    target_os = "windows",
    all(target_os = "linux", feature = "enigo-input"),
    all(target_os = "macos", feature = "enigo-input")
))]
static LINES: Mutex<Lines> = Mutex::new(Lines::new());

/// FR-108 P1d — the tracker's line for `moved`, when `lines` says it: its
/// kind, its tick, its distance to the nearest machine input, and the lock as
/// the same sample read it. Never a key, a key's code or which device moved.
pub fn say(lines: &mut Lines, moved: Moved, lock: crate::lock_state::LockedOrSecure, now: u32) {
    let kind = moved.kind();
    let Some(unsaid) = lines.admit(kind, now) else {
        return;
    };
    tracing::info!(kind = kind.word(), tick = moved.tick, machine_ms = %Signed(moved.machine_ms),
        lock = %lock.state_word(), source = %lock.source_word(), unsaid,
        "presence: a move of the idle clock is a person's");
}

/// `machine_ms=`: signed (`+293`, `-12`), or `none`.
struct Signed(Option<i64>);

impl std::fmt::Display for Signed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0 {
            Some(ms) => write!(f, "{ms:+}"),
            None => f.write_str("none"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const WINDOW: Duration = Duration::from_secs(300);

    /// FR-97 P3e-2 — the X server says how long ago, so "now minus that"
    /// moves by each read's latency. Unheld, every reading would be a new
    /// input, a person's, and nobody would ever read as away.
    #[test]
    fn the_x_idle_clock_holds_across_its_own_jitter() {
        assert_eq!(steady(None, 777), 777);
        assert_eq!(steady(Some(10_000), 10_003), 10_000);
        assert_eq!(steady(Some(10_000), 9_990), 10_000);
        assert_eq!(steady(Some(10_000), 10_000 + STEADY_MS), 10_000);
        assert_eq!(steady(Some(10_000), 12_500), 12_500, "a new input");
        assert_eq!(
            steady(Some(u32::MAX - 5), 10),
            u32::MAX - 5,
            "across the wrap"
        );
        // The tracker, fed held readings, sees one input and keeps it.
        let mut t = Tracker::default();
        let mut last = None;
        for jitter in [0u32, 3, 1, 4, 2] {
            let tick = steady(last, 50_000 + jitter);
            last = Some(tick);
            t.observe(tick, &[]);
        }
        assert_eq!(t.person_ms_ago(50_000 + 400_000), Some(400_000));
        assert_eq!(
            decide(false, t.person_ms_ago(450_000), false, WINDOW),
            Presence::Unattended
        );
    }

    /// FR-97 P3e-2 — Linux's tick is a real clock now, and never the `0` that
    /// keep busy reads as "none yet".
    #[cfg(target_os = "linux")]
    #[test]
    fn the_linux_tick_moves_and_is_never_zero() {
        let a = os_tick();
        std::thread::sleep(Duration::from_millis(20));
        let b = os_tick();
        assert_ne!(a, 0);
        assert!(tick_delta(b, a) >= 15, "{a} → {b}");
    }

    #[test]
    fn locked_wins_over_everything() {
        assert_eq!(decide(true, Some(0), false, WINDOW), Presence::Locked);
        assert_eq!(
            decide(true, Some(10_000_000), false, WINDOW),
            Presence::Locked
        );
        assert_eq!(decide(true, None, false, WINDOW), Presence::Locked);
    }

    #[test]
    fn a_person_inside_the_window_is_attended_and_outside_it_is_not() {
        assert_eq!(decide(false, Some(0), false, WINDOW), Presence::Attended);
        assert_eq!(
            decide(false, Some(299_999), false, WINDOW),
            Presence::Attended
        );
        assert_eq!(
            decide(false, Some(300_000), false, WINDOW),
            Presence::Unattended
        );
        assert_eq!(
            decide(false, Some(3_600_000), false, WINDOW),
            Presence::Unattended
        );
    }

    #[test]
    fn an_unknown_is_never_an_empty_chair() {
        assert_eq!(decide(false, None, false, WINDOW), Presence::Attended);
    }

    /// FR-164 D3, D5 — who is at the screen, from one reading of the lock:
    /// the session's lock, input on a secure desktop, and a lock nothing
    /// could read are each `Locked` (display match waits for the unlock); an
    /// unlocked console leaves it to the person's input.
    #[test]
    fn a_lock_a_secure_desktop_or_no_answer_reads_locked() {
        use crate::lock_state::{LockState, stand_in};
        for lock in [
            stand_in::wts(LockState::Locked),
            stand_in::secure_desktop(),
            stand_in::nothing(false),
            stand_in::nothing(true),
        ] {
            assert_eq!(decided(lock, Some(0), false), Presence::Locked, "{lock:?}");
        }
        let open = stand_in::wts(LockState::Unlocked);
        assert_eq!(decided(open, Some(0), false), Presence::Attended);
        assert_eq!(decided(open, None, false), Presence::Attended);
        assert_eq!(decided(open, Some(3_600_000), false), Presence::Unattended);
        assert_eq!(decided(open, Some(0), true), Presence::Unattended);
    }

    /// FR-164 D3 — the tracker records the session's lock and a secure
    /// desktop as the screen locked (P1b), and never a reading nothing could
    /// answer: that is no lock the person left behind.
    #[test]
    fn a_reading_nothing_answers_is_no_lock_left_behind() {
        use crate::lock_state::{LockState, stand_in};
        assert!(lock_seen(stand_in::wts(LockState::Locked)));
        assert!(lock_seen(stand_in::secure_desktop()));
        assert!(!lock_seen(stand_in::wts(LockState::Unlocked)));
        assert!(!lock_seen(stand_in::nothing(false)));
        assert!(!lock_seen(stand_in::nothing(true)));
    }

    #[test]
    fn the_first_reading_is_a_persons() {
        let mut t = Tracker::default();
        // Even if it sits right on a controller injection: nothing proves it
        // was the machine's before the tracker existed.
        t.observe(1_000, &[Some(1_000), None]);
        assert_eq!(t.person_ms_ago(301_000), Some(300_000));
    }

    /// FR-97 P3e-2 — the Linux sampler passes an input inside display match's
    /// own switch as a machine tick: the X server's pointer clamp, not a person.
    #[test]
    fn our_own_display_switch_does_not_move_the_person() {
        let mut t = Tracker::default();
        t.observe(100_000, &[None, None, None]);
        t.observe(400_000, &[None, None, Some(400_000)]);
        assert_eq!(t.person_ms_ago(700_000), Some(600_000));
        // The same move with no switch to explain it is a person's.
        let mut u = Tracker::default();
        u.observe(100_000, &[None, None, None]);
        u.observe(400_000, &[None, None, None]);
        assert_eq!(u.person_ms_ago(700_000), Some(300_000));
    }

    #[test]
    fn machine_input_does_not_move_the_person() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        // The controller injects at 500_000, keep busy moves at 600_000.
        t.observe(500_010, &[Some(500_000), None]);
        t.observe(600_100, &[Some(500_000), Some(600_000)]);
        assert_eq!(
            t.person_ms_ago(700_000),
            Some(699_000),
            "the person's input is still the one at 1_000"
        );
        assert_eq!(
            decide(false, t.person_ms_ago(700_000), false, WINDOW),
            Presence::Unattended
        );
    }

    #[test]
    fn a_person_after_the_machine_is_seen() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        t.observe(500_010, &[Some(500_000), None]);
        // Well past the controller's last injection: a person.
        t.observe(500_600, &[Some(500_000), None]);
        assert_eq!(t.person_ms_ago(501_000), Some(400));
        assert_eq!(
            decide(false, t.person_ms_ago(501_000), false, WINDOW),
            Presence::Attended
        );
    }

    #[test]
    fn the_slack_is_inclusive_and_symmetric() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        // The OS may record the input a little before or after the note.
        t.observe(400_000 - MACHINE_SLACK_MS, &[Some(400_000), None]);
        t.observe(400_000 + MACHINE_SLACK_MS, &[Some(400_000), None]);
        assert_eq!(t.person_ms_ago(400_250), Some(399_250));
        t.observe(400_000 + MACHINE_SLACK_MS + 1, &[Some(400_000), None]);
        assert_eq!(t.person_ms_ago(400_251), Some(0));
    }

    #[test]
    fn the_tick_clock_wraps() {
        let mut t = Tracker::default();
        let before_wrap = u32::MAX - 1_000;
        t.observe(before_wrap, &[None, None]);
        // 2_000 ms later the clock has wrapped past zero.
        let now = before_wrap.wrapping_add(2_000);
        assert_eq!(t.person_ms_ago(now), Some(2_000));
        // A controller injection across the wrap still explains its input.
        let inj = before_wrap.wrapping_add(1_500);
        t.observe(inj.wrapping_add(20), &[Some(inj), None]);
        assert_eq!(t.person_ms_ago(now), Some(2_000));
    }

    /// P1b — the person locks the screen and walks away; the controller
    /// unlocks it by typing the password through the session. The person's
    /// last input came before the lock, so they are away, whatever the window.
    #[test]
    fn a_lock_after_the_persons_last_input_means_away() {
        let mut t = Tracker::default();
        t.observe(10_000, &[None, None]); // the press that locked (Win+L)
        t.observe_lock(true, 10_400); // the sampler sees the lock
        t.observe_lock(true, 10_900);
        // The controller types the password: machine input, not a person's.
        t.observe(60_000, &[Some(60_010), None]);
        t.observe_lock(false, 60_500);
        assert!(t.away_since_lock());
        assert_eq!(
            decide(false, t.person_ms_ago(61_000), t.away_since_lock(), WINDOW),
            Presence::Unattended,
            "the person's last input is 51 s old, inside the window, but before the lock"
        );
    }

    /// P1b — the person unlocks it themselves: their input after the lock
    /// makes them present again.
    #[test]
    fn the_persons_own_unlock_is_the_person() {
        let mut t = Tracker::default();
        t.observe(10_000, &[None, None]);
        t.observe_lock(true, 10_400);
        t.observe(60_000, &[None, None]); // the person types the password
        t.observe_lock(false, 60_500);
        assert!(!t.away_since_lock());
        assert_eq!(
            decide(false, t.person_ms_ago(61_000), t.away_since_lock(), WINDOW),
            Presence::Attended
        );
    }

    /// P1b — a screen already locked when the tracker first looks: its last
    /// input came before that reading, so the person is away once unlocked.
    #[test]
    fn a_lock_seen_at_the_first_reading_counts() {
        let mut t = Tracker::default();
        t.observe_lock(true, 5_000);
        t.observe(4_000, &[None, None]);
        assert!(t.away_since_lock());
    }

    #[test]
    fn no_lock_means_nothing_changes() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        t.observe_lock(false, 2_000);
        assert!(!t.away_since_lock());
        // And with no person's input known, a lock alone is no empty chair.
        let mut u = Tracker::default();
        u.observe_lock(true, 2_000);
        assert!(!u.away_since_lock());
    }

    #[test]
    fn locked_still_wins_over_away() {
        assert_eq!(decide(true, Some(0), true, WINDOW), Presence::Locked);
    }

    #[test]
    fn a_repeated_reading_changes_nothing() {
        let mut t = Tracker::default();
        t.observe(1_000, &[None, None]);
        t.observe(1_000, &[Some(1_000), None]);
        assert_eq!(t.person_ms_ago(2_000), Some(1_000));
    }

    fn code_of(line: &str) -> &str {
        line.split("//").next().unwrap_or("")
    }

    /// FR-108 AC6 — display match tells a person from the controller WITHOUT a
    /// hook, raw input or a keyboard poll, FR-92's rule: each is what a
    /// keylogger looks like to EDR, and a GPO-locked desktop running EDR is in
    /// the acceptance bar. The banned names are assembled at run time, so this
    /// file cannot trip its own scan.
    #[test]
    fn no_keylogger_shaped_api_in_display_match() {
        let sources = [
            ("presence.rs", include_str!("presence.rs")),
            ("display_match.rs", include_str!("display_match.rs")),
        ];
        let banned: Vec<String> = [
            ["SetWindows", "HookEx"],
            ["RegisterRaw", "InputDevices"],
            ["GetRaw", "InputData"],
            ["GetKeyboard", "State"],
            ["GetAsync", "KeyState"],
            // FR-97 P3e-2 — the Linux port reads the X idle clock only: never
            // XRecord, XInput2's event stream or an input device node.
            ["record_enable", "_context"],
            ["xi_select", "_events"],
            ["/dev/input", "/event"],
        ]
        .iter()
        .map(|p| p.concat())
        .collect();
        for (name, src) in sources {
            for (i, line) in src.lines().enumerate() {
                let code = code_of(line);
                for b in &banned {
                    assert!(!code.contains(b.as_str()), "{name}:{}: uses {b}", i + 1);
                }
            }
        }
    }

    /// FR-108 P1d — a move the tracker gives the person says how far from the
    /// nearest machine input it landed, signed; a move the machine explains,
    /// or a reading that did not move, gives nothing.
    #[test]
    fn a_move_given_to_the_person_says_how_far_from_the_machine_it_landed() {
        let mut t = Tracker::default();
        let first = t.moved(1_000, &[None, None]).expect("the first reading");
        assert_eq!((first.kind(), first.machine_ms), (MoveKind::First, None));
        // The controller's input at 400_000, the clock 10 ms later: the
        // machine's. Read again, it did not move.
        assert_eq!(t.moved(400_010, &[Some(400_000), None]), None);
        assert_eq!(t.moved(400_010, &[Some(400_000), None]), None);
        // 293 ms after it, outside the window: the person's, and near it.
        let late = t
            .moved(400_293, &[Some(400_000), None])
            .expect("outside the window");
        assert_eq!(
            late,
            Moved {
                tick: 400_293,
                machine_ms: Some(293),
                first: false,
                ends_away: false,
            }
        );
        assert_eq!(late.kind(), MoveKind::Near);
        // Before the nearer of two machine inputs: negative.
        let before = t.moved(500_000, &[Some(500_400), Some(100_000)]).unwrap();
        assert_eq!(before.machine_ms, Some(-400));
        // Far from both.
        let far = t.moved(900_000, &[Some(500_400), Some(100_000)]).unwrap();
        assert_eq!((far.kind(), far.machine_ms), (MoveKind::Far, Some(399_600)));
        // Across the tick clock's wrap, as `observe` reads it.
        let inj = u32::MAX - 100;
        let wrapped = t.moved(inj.wrapping_add(400), &[Some(inj), None]).unwrap();
        assert_eq!(wrapped.machine_ms, Some(400));
    }

    /// FR-108 P1d — saying a move changes no decision: a tracker fed through
    /// `moved` reads what one fed through `observe` reads, reading for
    /// reading, the lock included.
    #[test]
    fn saying_a_move_changes_no_decision() {
        // (the idle clock, the machine's ticks, a lock read after it)
        let readings: [(u32, [Option<u32>; 2], Option<bool>); 8] = [
            (1_000, [None, None], None),
            (10_000, [None, None], Some(true)),
            (60_000, [Some(60_010), None], None),
            (60_293, [Some(60_000), None], Some(false)),
            (120_000, [Some(60_000), Some(119_990)], None),
            (400_000, [Some(60_000), Some(119_990)], Some(true)),
            (450_000, [Some(450_100), None], Some(false)),
            (460_000, [Some(450_100), None], None),
        ];
        let (mut a, mut b) = (Tracker::default(), Tracker::default());
        for (i, (input, machine, lock)) in readings.into_iter().enumerate() {
            a.observe(input, &machine);
            let _ = b.moved(input, &machine);
            if let Some(locked) = lock {
                a.observe_lock(locked, input + 100);
                b.observe_lock(locked, input + 100);
            }
            let now = input + 1_000;
            assert_eq!(a.person_ms_ago(now), b.person_ms_ago(now), "reading {i}");
            assert_eq!(a.away_since_lock(), b.away_since_lock(), "reading {i}");
        }
    }

    /// FR-108 P1d — the person signs back in themselves: the first move
    /// given to them since the lock is `back`, and the next is not. The
    /// controller's keys during the lock give nothing.
    #[test]
    fn the_first_move_given_to_the_person_since_the_lock_is_back() {
        let mut t = Tracker::default();
        let _ = t.moved(10_000, &[None, None]); // the press that locked
        t.observe_lock(true, 10_400);
        assert_eq!(t.moved(60_000, &[Some(60_010), None]), None);
        let back = t
            .moved(70_000, &[Some(60_010), None])
            .expect("the person's");
        assert!(back.ends_away && !back.first, "{back:?}");
        assert_eq!(back.kind(), MoveKind::Back);
        assert!(!t.away_since_lock());
        let next = t
            .moved(75_000, &[Some(60_010), None])
            .expect("the person's");
        assert_eq!(next.kind(), MoveKind::Far);
    }

    /// FR-108 P1d — a desktop in use, with no machine input, is quiet: an
    /// hour of a person's input read every 500 ms says `first` once, then
    /// at most one line every five minutes, and every move is counted.
    #[test]
    fn the_line_is_quiet_on_a_desktop_in_use() {
        let mut t = Tracker::default();
        let mut lines = Lines::new();
        let (mut said, mut counted, mut moves) = (Vec::new(), 0u32, 0u32);
        for i in 0..7_200u32 {
            let tick = 1_000 + i * 500;
            let Some(m) = t.moved(tick, &[None, None]) else {
                continue;
            };
            moves += 1;
            if let Some(unsaid) = lines.admit(m.kind(), tick) {
                said.push(m.kind());
                counted += 1 + unsaid;
            }
        }
        assert_eq!(moves, 7_200);
        assert_eq!(said[0], MoveKind::First);
        assert!(said[1..].iter().all(|k| *k == MoveKind::Far), "{said:?}");
        assert_eq!(said.len(), 12, "one hour: {said:?}");
        assert_eq!(
            counted + lines.unsaid,
            moves,
            "every move is said or counted"
        );
    }

    /// FR-108 P1d — moves near a machine input are said at most every ten
    /// seconds, apart from the far ones; `back` is always said, carrying the
    /// count of what went unsaid, and starts the far lines' quiet time.
    #[test]
    fn near_lines_every_ten_seconds_and_back_always() {
        let mut lines = Lines::new();
        assert_eq!(lines.admit(MoveKind::Near, 1_000), Some(0));
        assert_eq!(lines.admit(MoveKind::Near, 2_000), None);
        assert_eq!(lines.admit(MoveKind::Near, 10_999), None);
        assert_eq!(lines.admit(MoveKind::Back, 11_000), Some(2));
        assert_eq!(lines.admit(MoveKind::Near, 11_000), Some(0));
        assert_eq!(lines.admit(MoveKind::Far, 11_500), None);
        assert_eq!(lines.admit(MoveKind::Far, 311_000), Some(1));
        assert_eq!(lines.admit(MoveKind::Back, 311_001), Some(0));
        // Across the tick clock's wrap.
        let mut w = Lines::new();
        let before_wrap = u32::MAX - 1_000;
        assert_eq!(w.admit(MoveKind::Near, before_wrap), Some(0));
        assert_eq!(
            w.admit(MoveKind::Near, before_wrap.wrapping_add(5_000)),
            None
        );
        assert_eq!(
            w.admit(MoveKind::Near, before_wrap.wrapping_add(10_000)),
            Some(1)
        );
    }

    /// FR-108 P1d — the line: the kind, the move's tick, its distance to the
    /// nearest machine input, the lock as read, and what went unsaid. A move
    /// left unsaid writes nothing.
    #[test]
    fn the_line_says_the_move_and_the_lock() {
        use crate::lock_state::{LockState, stand_in};
        let heard = roomler_log_capture::Captured::default();
        let _log = roomler_log_capture::set_default(
            roomler_log_capture::fmt(heard.clone())
                .with_target(false)
                .without_time()
                .finish(),
        );
        let mut lines = Lines::new();
        let back = Moved {
            tick: 60_293,
            machine_ms: Some(293),
            first: false,
            ends_away: true,
        };
        say(&mut lines, back, stand_in::wts(LockState::Unlocked), 60_300);
        let far = Moved {
            tick: 61_000,
            machine_ms: None,
            first: false,
            ends_away: false,
        };
        say(&mut lines, far, stand_in::wts(LockState::Unlocked), 61_000);
        let line = "presence: a move of the idle clock is a person's";
        let text = heard.saw(line);
        assert_eq!(text.matches(line).count(), 1, "{text}");
        for field in [
            "kind=\"back\"",
            "tick=60293",
            "machine_ms=+293",
            "lock=unlocked",
            "source=wts",
            "unsaid=0",
        ] {
            assert!(text.contains(field), "{field}: {text}");
        }
        // The next far line, five minutes on, says what went unsaid.
        say(&mut lines, far, stand_in::secure_desktop(), 361_000);
        let text = heard.text();
        for field in [
            "kind=\"far\"",
            "machine_ms=none",
            "lock=secure_desktop",
            "unsaid=1",
        ] {
            assert!(text.contains(field), "{field}: {text}");
        }
    }

    /// FR-108 P1d — a decision line's person time: a number, `none` when no
    /// person's input is known, `-` when the decision read no presence.
    #[test]
    fn a_decision_line_says_how_long_ago_a_person_was_there() {
        use crate::lock_state::{LockState, stand_in};
        let reading = |person_ms_ago| Reading {
            presence: Presence::Attended,
            lock: stand_in::wts(LockState::Unlocked),
            person_ms_ago,
        };
        assert_eq!(PersonAgo::of(None).to_string(), "-");
        assert_eq!(PersonAgo::of(Some(reading(None))).to_string(), "none");
        assert_eq!(PersonAgo::of(Some(reading(Some(180)))).to_string(), "180");
        assert_eq!(PersonAgo::known(Some(0)), PersonAgo::Ms(0));
        assert_eq!(PersonAgo::default(), PersonAgo::NotRead);
    }
}
