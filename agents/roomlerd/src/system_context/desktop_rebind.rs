// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! `SetThreadDesktop` rebind primitives for the M3 A1 SYSTEM-context
//! input thread.
//!
//! ## Lifecycle
//!
//! When the SCM-launched LocalSystem service spawns a SYSTEM-in-
//! session-N worker via [`super::winlogon_token::spawn_worker_as_system`],
//! that worker starts in the SCM's **window station**
//! `Service-0x0-3e7$` (the noninteractive Session 0 winstation).
//! Every `OpenDesktopW("Default" | "Winlogon")` call from there
//! returns `ERROR_NOACCESS` because those desktops live under
//! `WinSta0`, not the SCM's. So each of the worker's desktop threads
//! starts with [`DesktopThread::start`], which first puts the process
//! on WinSta0 ([`attach_to_winsta0`]): once a process, by whichever
//! thread comes first (#4858).
//!
//! Once attached to WinSta0, the worker's input thread runs a
//! [`try_change_desktop`] check before each SendInput dispatch. The
//! function calls `OpenInputDesktop()` to learn which desktop
//! currently receives input, compares to the desktop the thread is
//! already attached to, and `SetThreadDesktop`-switches if they
//! differ. This is the lazy-rebind pattern from RustDesk
//! `windows.rs:935-956` — instead of polling for desktop changes we
//! react to them at the natural granularity of input dispatch.
//!
//! ## Why a dedicated input thread
//!
//! `SetThreadDesktop` is per-thread. Tokio's work-stealing executor
//! distributes tasks across worker threads non-deterministically, so
//! an input task that did `SetThreadDesktop` on one tokio worker
//! could find itself running on a different worker on the next
//! poll, with the wrong desktop binding. The M3 A1 input pump is
//! therefore a dedicated `std::thread` that owns the binding, fed
//! by a `tokio::sync::mpsc` channel from the WS handler.
//!
//! ## What `try_change_desktop` returns
//!
//! [`DesktopChange`] carries the result so callers can decide
//! whether to bail-on-change (the capture pump does this — a
//! desktop swap means the captured frame is stale and the encoder
//! needs to flush) or just keep going (the input thread does this —
//! the next event will land on the new desktop). The string-typed
//! `Switched(String)` arm carries the new desktop name for logging
//! / surfacing to the browser via the `rc:desktop_changed` control
//! message.
//!
//! ## Failure modes
//!
//! `OpenInputDesktop` returns `Ok(None)` on access-denied (DACL or
//! winstation-not-attached). Under the SYSTEM-context worker that's
//! a hard error — the supervisor's contract is "you're SYSTEM, you
//! see Winlogon"; if the call fails the M3 A1 path can't proceed.
//! [`try_change_desktop`] surfaces this as `Err` so the input thread
//! can exit and let the supervisor respawn.
//!
//! `SetThreadDesktop` fails when the calling thread owns hooks /
//! windows (the OS forbids switching while you're a window owner).
//! The M3 A1 input thread never creates windows, so this should
//! not fire — surface as `Err` if it does.

#![cfg(target_os = "windows")]

use anyhow::{Result, bail};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::mem::ManuallyDrop;
use std::os::windows::ffi::OsStrExt;

use windows_sys::Win32::Foundation::{FALSE, GetLastError};
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseWindowStation, HWINSTA, OpenWindowStationW, SetProcessWindowStation, SetThreadDesktop,
};

use crate::win_service::desktop::{
    OwnedDesktop, current_thread_desktop_name, desktop_name_of, open_input_desktop_for_injection,
};

/// `WINSTA_ALL_ACCESS` — full-access mask for `OpenWindowStationW`.
/// Inlined here because windows-sys' `Win32_System_StationsAndDesktops`
/// feature doesn't currently re-export the constant. Value matches
/// `winuser.h`.
const WINSTA_ALL_ACCESS: u32 = 0x37F;

thread_local! {
    /// The handle this thread is bound to. `CloseDesktop` fails with
    /// `ERROR_BUSY` on a handle a thread of this process is using, so a
    /// handle can only be closed after the thread has left it: it waits
    /// here until the next rebind. Dropping it right after the bind
    /// leaked one handle per [`try_change_desktop`], 60 a second under
    /// keep-busy, which reaches the 16.7M per-process limit in 3 days.
    ///
    /// `ManuallyDrop` because a thread still bound at exit can only fail
    /// that close, and from a TLS destructor: the handle then goes with the
    /// process, one a thread, unless the thread leaves it first ([`HomeDesktop`]).
    static BOUND_DESKTOP: RefCell<Option<ManuallyDrop<OwnedDesktop>>> =
        const { RefCell::new(None) };
}

/// Result of [`try_change_desktop`]. Lets callers distinguish "no
/// change, carry on" from "switched, log + force keyframe" without
/// having to compare two strings on every input event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DesktopChange {
    /// The thread was already attached to the current input desktop.
    /// The most common case — operators don't trigger a desktop swap
    /// per click.
    Unchanged,
    /// The input desktop differs from what the thread had; we
    /// `SetThreadDesktop`-switched. The new name is carried for
    /// logging + the `rc:desktop_changed` control-DC message.
    Switched(String),
}

/// Attach the calling process to `WinSta0`, once a process (#4858). The first
/// call that succeeds opens the window station and keeps its handle, which is
/// the process's attachment (closing it would detach): it goes with the
/// process. Every call after that returns at once and opens nothing, where
/// each used to open one more and keep it, one a capture open. A call that
/// fails remembers nothing, so the next one tries again. A lock makes the
/// first one alone: a thread that comes while another attaches waits for it.
///
/// SAFETY-RELEVANT: changes process-wide window-station state, once. Every
/// desktop thread of a SYSTEM-context worker calls it first, through
/// [`DesktopThread::start`], before it opens a desktop; `gpu_cross`'s child,
/// a process of its own, calls it before its one bind.
pub fn attach_to_winsta0() -> Result<()> {
    static ON_WINSTA0: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
    let mut attached = ON_WINSTA0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *attached {
        return Ok(());
    }
    let mut wide: Vec<u16> = OsStr::new("WinSta0").encode_wide().collect();
    wide.push(0);
    // SAFETY: `wide` is a NUL-terminated UTF-16 buffer alive for
    // the call. WINSTA_ALL_ACCESS is documented; FALSE means we
    // don't want to inherit the handle.
    let h: HWINSTA = unsafe { OpenWindowStationW(wide.as_ptr(), FALSE, WINSTA_ALL_ACCESS) };
    if h.is_null() {
        // SAFETY: GetLastError is a thread-local read.
        let err = unsafe { GetLastError() };
        bail!("OpenWindowStationW(\"WinSta0\") failed: win32 error {err}");
    }
    // SAFETY: `h` is a valid HWINSTA we own.
    let ok = unsafe { SetProcessWindowStation(h) };
    if ok == 0 {
        // SAFETY: GetLastError is a thread-local read.
        let err = unsafe { GetLastError() };
        // SAFETY: `h` was non-null and we own it; it closes on this path.
        unsafe { CloseWindowStation(h) };
        bail!("SetProcessWindowStation(WinSta0) failed: win32 error {err}");
    }
    // Kept open, deliberately: it is the attachment, and closing it detaches.
    *attached = true;
    Ok(())
}

/// Compare the calling thread's current desktop binding against the
/// input desktop and `SetThreadDesktop` rebind if they differ.
/// Returns [`DesktopChange::Unchanged`] when no rebind was needed,
/// [`DesktopChange::Switched`] (with the new name) when one was.
///
/// Cost: one `OpenInputDesktop` syscall per call. Fast enough to run
/// before every input event in practice (microseconds on a typical
/// Win11 box) but the input thread can dedupe by tracking the last
/// observed desktop name and only retrying after N events / time.
pub fn try_change_desktop() -> Result<DesktopChange> {
    let current_name = current_thread_desktop_name()?;
    let input = match open_input_desktop_for_injection()? {
        Some(d) => d,
        None => bail!(
            "OpenInputDesktop(GENERIC_READ|GENERIC_WRITE) returned access-denied — \
             SYSTEM-context worker cannot reach the input desktop. Either we're \
             not attached to WinSta0 (DesktopThread::start attaches it) or we \
             lost SYSTEM somewhere upstream"
        ),
    };
    let target_name = desktop_name_of(input.raw())?;
    // Always SetThreadDesktop, even when names match. The desktop
    // HANDLE may have changed underneath us — `OpenInputDesktop`
    // returns a fresh handle for the same desktop after Win+L /
    // unlock cycles, and the thread's previous binding (still on
    // the OLD handle) loses its WRITE access rights when the OS
    // recycles the desktop's session_id. Re-binding to the FRESH
    // handle every time costs one syscall (~µs) but means the
    // thread's access token is always current. Field repro
    // the field-test host rc.8 (2026-05-06): try_change_desktop returned
    // Unchanged across a Win+L cycle (names matched stale handle)
    // but SendInput failed ACCESS_DENIED because the bound handle
    // had stale rights.
    set_thread_desktop(&input)?;
    // The thread has just left the previous handle, so it can close now.
    let previous = BOUND_DESKTOP.replace(Some(ManuallyDrop::new(input)));
    drop(previous.map(ManuallyDrop::into_inner));
    if current_name == target_name {
        return Ok(DesktopChange::Unchanged);
    }
    Ok(DesktopChange::Switched(target_name))
}

/// `SetThreadDesktop(desk)`. Per-thread; caller must guarantee `desk`
/// outlives every operation made under it on this thread, which also
/// means past the end of the call: see `BOUND_DESKTOP`.
///
/// Wraps the `win_service::desktop::set_thread_desktop` of the same
/// shape — duplicated here only so the M3 A1 module exports a
/// self-contained surface. The implementation cost is one FFI call.
pub fn set_thread_desktop(desk: &OwnedDesktop) -> Result<()> {
    // SAFETY: `desk.raw()` is a valid HDESK we own.
    let ok = unsafe { SetThreadDesktop(desk.raw()) };
    if ok == 0 {
        // SAFETY: GetLastError is a thread-local read.
        let err = unsafe { GetLastError() };
        bail!("SetThreadDesktop failed: win32 error {err}");
    }
    Ok(())
}

/// #4849 — the desktop a thread started on, taken on that thread before its
/// first [`try_change_desktop`]. As it drops, the thread leaves the desktop it
/// is bound to (`BOUND_DESKTOP`) for this one, then closes the bound handle,
/// which no thread of the process uses any more.
///
/// For a thread that ends while the process lives on: such a thread ends still
/// bound, so without this its bound handle stays open until the process exits.
/// A SYSTEM-context worker serves sessions for days, and its capture thread is
/// one per capture open, its layout thread one per `rc:layout.set` and its
/// cursor thread one per cursor channel (#4858). Only [`DesktopThread::start`]
/// takes one, and every desktop thread of such a worker holds it through that
/// guard, the input thread too: it is one per process, but one that ends early
/// (`Enigo` failing after its bind) then leaves nothing open either.
///
/// Taken after the thread is connected to a desktop, which is then its home.
/// The home is what `GetThreadDesktop` returns: the system assigns it, and it
/// is never closed by us. If the move or the close fails: one WARN, and the
/// handle stays, as before #4849. Not `Send` (it holds an `HDESK`), so it drops
/// on the thread it was taken on, the one thread `SetThreadDesktop` moves.
struct HomeDesktop {
    home: windows_sys::Win32::System::StationsAndDesktops::HDESK,
}

impl HomeDesktop {
    /// The calling thread's desktop. `Err` once the thread has rebound: its
    /// desktop is then the bound one, which the drop must close, not go back to.
    fn here() -> Result<Self> {
        use windows_sys::Win32::System::StationsAndDesktops::GetThreadDesktop;
        use windows_sys::Win32::System::Threading::GetCurrentThreadId;
        if BOUND_DESKTOP.with_borrow(Option::is_some) {
            bail!("the thread has already left the desktop it started on");
        }
        // SAFETY: reads of the calling thread only. The handle is the
        // system's, and nothing here closes it.
        let home = unsafe { GetThreadDesktop(GetCurrentThreadId()) };
        if home.is_null() {
            // SAFETY: GetLastError is a thread-local read.
            let err = unsafe { GetLastError() };
            bail!("GetThreadDesktop failed: win32 error {err}");
        }
        Ok(Self { home })
    }
}

impl Drop for HomeDesktop {
    fn drop(&mut self) {
        use windows_sys::Win32::System::StationsAndDesktops::CloseDesktop;
        // Nothing bound (no rebind ran, or none bound): the thread is home.
        let Some(bound) = BOUND_DESKTOP.try_with(RefCell::take).ok().flatten() else {
            return;
        };
        let current = std::thread::current();
        let thread = current.name().unwrap_or("unnamed");
        // SAFETY: `home` is the desktop the system gave this thread, and the
        // system keeps it open.
        if unsafe { SetThreadDesktop(self.home) } == 0 {
            // SAFETY: GetLastError is a thread-local read.
            let err = unsafe { GetLastError() };
            tracing::warn!(
                thread,
                win32_error = err,
                "desktop: a thread could not go back to the desktop it started on; its bound handle stays open (#4849)"
            );
            // Still bound to it: it waits where a later rebind closes it.
            let _ = BOUND_DESKTOP.try_with(|b| *b.borrow_mut() = Some(bound));
            return;
        }
        // No thread of the process is bound to it now, so it closes.
        // SAFETY: we own the handle, and `bound` never drops it (it is a
        // `ManuallyDrop`), so it is closed here once, or not at all.
        if unsafe { CloseDesktop(bound.raw()) } == 0 {
            // SAFETY: GetLastError is a thread-local read.
            let err = unsafe { GetLastError() };
            tracing::warn!(
                thread,
                win32_error = err,
                "desktop: a thread's bound desktop handle did not close after it left it; it stays open (#4849)"
            );
        }
    }
}

/// #4858 — the one way a thread of a SYSTEM-context worker starts desktop
/// work, and the guard it holds while it does. [`DesktopThread::start`], in
/// order:
///
/// 1. attaches the process to `WinSta0`, once a process ([`attach_to_winsta0`]),
///    whichever thread comes first; a failure is tried again by the next one;
/// 2. connects the thread to a desktop if it is not connected yet
///    (`IsGUIThread(TRUE)`): the one the system gives a thread of the process;
/// 3. takes that desktop as the thread's home (`HomeDesktop`).
///
/// The thread then rebinds with [`try_change_desktop`] as before, and holds
/// the guard for the rest of its life. As the guard drops, the thread goes
/// back home and closes the handle of the desktop it was bound to, which would
/// otherwise stay open until the worker exits: one a capture open, one a layout
/// change, one a cursor channel.
///
/// ⚠️ It drops LAST on its thread, after everything that does desktop work
/// there: a capture backend, an `Enigo`, a cursor tracker. So the thread
/// DECLARES IT FIRST (a scope's locals drop in reverse order), before any
/// rebind, and a struct that holds it beside such a thing declares it as its
/// LAST field (fields drop in declaration order). It is not `Send`, so it
/// cannot leave the thread that took it, the one `SetThreadDesktop` moves.
///
/// | Thread | Starts in | One per |
/// |---|---|---|
/// | `roomlerd-system-capture` | `capture_pump`'s `worker_main` | capture open |
/// | `roomlerd-layout-set` | `input::layout`'s `spawn_set_layout` | `rc:layout.set` |
/// | `roomlerd-system-input` | `SystemContextInjector::new` | process |
/// | `roomlerd-system-cursor` | `cursor_follow`'s `InputDesktop` | cursor channel |
///
/// `gpu_cross`'s child binds on its own: a process of its own, one thread,
/// that exits after its one run, so what it opens goes with it.
#[must_use = "it closes the thread's desktop handle as it drops: declare it first and hold it"]
pub struct DesktopThread {
    /// [`attach_to_winsta0`]'s answer on this thread.
    winsta0: Result<(), String>,
    /// `None` when the home could not be read: the thread's bound handle then
    /// stays open as it ends, as before #4849.
    _home: Option<HomeDesktop>,
}

impl DesktopThread {
    /// The preamble, on the calling thread (see the type). It never fails: a
    /// step that fails says so in one WARN naming the thread, which goes on as
    /// it would have before #4858.
    pub fn start() -> Self {
        let current = std::thread::current();
        let thread = current.name().unwrap_or("unnamed");
        let winsta0 = attach_to_winsta0().map_err(|e| format!("{e:#}"));
        if let Err(error) = &winsta0 {
            tracing::warn!(
                thread,
                %error,
                "desktop: the process is not on WinSta0, so this thread may not reach the input desktop (#4858)"
            );
        }
        if !connect_to_a_desktop() {
            tracing::warn!(
                thread,
                "desktop: the thread could not be connected to a desktop (#4858)"
            );
        }
        let home = match HomeDesktop::here() {
            Ok(home) => Some(home),
            Err(e) => {
                tracing::warn!(
                    thread,
                    error = %e,
                    "desktop: the thread has no desktop to go back to; its bound handle stays open as it ends (#4858)"
                );
                None
            }
        };
        Self {
            winsta0,
            _home: home,
        }
    }

    /// Whether the process is on `WinSta0`, and why not. The input thread's
    /// open fails without it, as it did before #4858.
    pub fn on_winsta0(&self) -> Result<(), &str> {
        self.winsta0.as_ref().map(|_| ()).map_err(String::as_str)
    }
}

/// `IsGUIThread(TRUE)`: the calling thread becomes a GUI thread if it is not
/// one yet, and so is connected to a desktop. `false` when that fails.
fn connect_to_a_desktop() -> bool {
    use windows_sys::Win32::Foundation::{ERROR_NOT_ENOUGH_MEMORY, TRUE};
    use windows_sys::Win32::UI::WindowsAndMessaging::IsGUIThread;
    // SAFETY: no pointer; it converts the calling thread, and no other.
    let answer = unsafe { IsGUIThread(TRUE) };
    // Nonzero when it is one or became one; a conversion that fails answers
    // ERROR_NOT_ENOUGH_MEMORY, which is nonzero too.
    answer != 0 && answer != ERROR_NOT_ENOUGH_MEMORY as i32
}

/// The handle cells' measure (#4849's slack and retry), shared by this
/// module's cells and its callers' (`capture_pump`, `input::layout`,
/// `cursor_follow`). Each cell counts in a process of its own ([`alone`]).
#[cfg(test)]
pub(crate) mod handle_cell {
    use super::{DesktopThread, try_change_desktop};
    use anyhow::Result;
    use std::time::Duration;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    /// The runs in a try.
    const THREADS: u32 = 32;
    /// Tries before a cell goes red.
    const TRIES: usize = 10;

    fn handle_count() -> u32 {
        let mut count = 0;
        // SAFETY: the pseudo-handle is always valid and `count` outlives the
        // call.
        unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
        count
    }

    /// Whether this test's user reaches the input desktop: a thread that
    /// starts as a desktop thread does, rebinds once and ends. A cell whose
    /// own threads do not say whether their rebind worked asks this first.
    pub(crate) fn input_desktop_opens() -> Result<()> {
        std::thread::spawn(|| {
            let _desktop = DesktopThread::start();
            try_change_desktop().map(drop)
        })
        .join()
        .expect("the probe thread")
    }

    /// `one`, [`THREADS`] times a try: the process's handle count must not grow
    /// with the runs. The first run is not counted: it pays what the process
    /// pays once (WinSta0's handle, a first DXGI factory), and tells whether
    /// this user can run it at all. When it cannot (no input desktop for a
    /// service account, a locked screen), the cell says why and returns.
    ///
    /// The slack: a leak is one handle a run, so [`THREADS`] a try, on every
    /// try. A clean try reads 0, give or take what the cells running beside
    /// this one open or close between its two reads, which can be more than
    /// [`THREADS`]. Half of [`THREADS`] sits between the two, and a try over it
    /// is taken again a moment later, up to [`TRIES`] times: a leak comes back
    /// on every try, another cell's handles do not. Another cell's handles can
    /// also hide a leak, on the one try that counts: so each cell runs this in
    /// a process of its own ([`alone`]), where a clean try reads 0 and a leak
    /// [`THREADS`].
    pub(crate) fn does_not_grow(what: &str, one: impl Fn() -> Result<()>) {
        if let Err(e) = one() {
            eprintln!("{what}: skipped: the first run failed for this test's user: {e:#}");
            return;
        }
        let mut grown = Vec::new();
        for _ in 0..TRIES {
            let before = handle_count();
            let failed: Vec<String> = (0..THREADS)
                .filter_map(|_| one().err().map(|e| format!("{e:#}")))
                .collect();
            let grew = handle_count().saturating_sub(before);
            assert!(
                failed.is_empty(),
                "{what}: a run failed after the first worked: {failed:?}"
            );
            eprintln!("{what}: {THREADS} runs: the handle count grew by {grew}");
            if grew < THREADS / 2 {
                return;
            }
            grown.push(grew);
            // The next try reads another moment of the cells beside this one.
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!(
            "{what}: over {THREADS} runs the handle count grew by {grown:?}, on each try: \
             each run left a handle open"
        );
    }

    /// Runs `cell`, an ignored test of the caller's module (`module`: its
    /// `module_path!()`), in a process of its own: this test binary again,
    /// with that one test and one test thread. It fails as that test fails.
    ///
    /// Why (#4858): the handle count is the process's. Beside the other tests
    /// of a `cargo test` run it can drop by dozens between a try's two reads
    /// (a test's runtime closes its handles as it ends), and a cell stops at
    /// its first try under the slack: a leak of one handle a run read 0 there,
    /// and the same cell alone read 32 on every try. Alone, the count moves
    /// with the cell's own runs only.
    pub(crate) fn alone(module: &str, cell: &str) {
        // The test's path in the binary: its module's path without the crate.
        let module = module.split_once("::").map_or("", |(_, path)| path);
        let path = format!("{module}::{cell}");
        let exe = std::env::current_exe().expect("this test binary");
        let out = std::process::Command::new(exe)
            .args([
                path.as_str(),
                "--exact",
                "--ignored",
                "--test-threads=1",
                "--nocapture",
            ])
            .output()
            .expect("a process of its own");
        let text = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        eprintln!("{text}");
        assert!(out.status.success(), "{path}, alone: it failed");
        assert!(text.contains("1 passed"), "{path}, alone: it did not run");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetProcessHandleCount};

    #[test]
    fn winsta_all_access_constant_is_correct() {
        // 0x37F is the documented WINSTA_ALL_ACCESS value from
        // winuser.h. Lock it so a pasting accident doesn't change
        // the access mask.
        assert_eq!(WINSTA_ALL_ACCESS, 0x37F);
    }

    #[test]
    fn desktop_change_unchanged_eq_self() {
        assert_eq!(DesktopChange::Unchanged, DesktopChange::Unchanged);
    }

    #[test]
    fn desktop_change_switched_compares_by_name() {
        assert_eq!(
            DesktopChange::Switched("Winlogon".into()),
            DesktopChange::Switched("Winlogon".into())
        );
        assert_ne!(
            DesktopChange::Switched("Winlogon".into()),
            DesktopChange::Switched("Default".into())
        );
        assert_ne!(
            DesktopChange::Switched("Default".into()),
            DesktopChange::Unchanged
        );
    }

    #[test]
    fn try_change_desktop_does_not_panic() {
        // The user-context test runner is on WinSta0 + Default
        // already, so try_change_desktop should return
        // DesktopChange::Unchanged. If something pathological
        // (CI runner on a non-default winstation) happens, an Err
        // is acceptable — we lock against panic, not specific
        // outcomes.
        let _ = try_change_desktop();
    }

    #[test]
    fn try_change_desktop_does_not_leak_a_handle_per_call() {
        const CALLS: u32 = 2_000;
        fn handle_count() -> u32 {
            let mut count = 0;
            // SAFETY: the pseudo-handle is always valid and `count`
            // outlives the call.
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) };
            count
        }
        // Its own thread: the binding is per thread and outlives the call.
        std::thread::spawn(|| {
            // No reachable input desktop on this runner (a service
            // account, say). Nothing to measure.
            if try_change_desktop().is_err() {
                return;
            }
            let before = handle_count();
            for _ in 0..CALLS {
                let _ = try_change_desktop();
            }
            // A bound, not an equality: other tests open handles in
            // parallel with this one.
            let grew = handle_count().saturating_sub(before);
            assert!(grew < CALLS / 2, "{grew} handles after {CALLS} rebinds");
        })
        .join()
        .unwrap();
    }

    #[test]
    fn attach_to_winsta0_is_idempotent_under_user_context() {
        // The cargo test runner is already on WinSta0. attach_to_
        // winsta0 should succeed (re-attach to the same winstation
        // is a no-op that the OS accepts). If it errors, we're on
        // a stripped-down CI runner that lacks the ACL — accept
        // either outcome, lock against panic.
        let _ = attach_to_winsta0();
    }

    /// #4858 — a desktop thread leaves no handle behind: each thread here
    /// starts as every desktop thread of a SYSTEM-context worker does
    /// ([`DesktopThread::start`]), rebinds once and ends, and the process's
    /// handle count does not grow with them. Red with the guard removed (each
    /// thread then leaves its bound input desktop open) and with the once
    /// removed (each start then opens WinSta0 again): one handle a thread.
    /// It counts alone (`handle_cell::alone`).
    #[test]
    fn a_desktop_thread_leaves_no_handle_behind() {
        handle_cell::alone(
            module_path!(),
            "a_desktop_thread_leaves_no_handle_behind_alone",
        );
    }

    #[test]
    #[ignore = "a_desktop_thread_leaves_no_handle_behind runs it in a process of its own"]
    fn a_desktop_thread_leaves_no_handle_behind_alone() {
        handle_cell::does_not_grow("desktop threads", || {
            std::thread::spawn(|| {
                let _desktop = DesktopThread::start();
                try_change_desktop().map(drop)
            })
            .join()
            .expect("the thread")
        });
    }

    /// #4858 — the once: threads that each start as a desktop thread open
    /// WinSta0 once a process, not once a thread. Red with the once removed:
    /// each start then opens one more window-station handle and keeps it. No
    /// rebind here, so the guard has nothing to close: this reads the once
    /// alone. Skipped where WinSta0 does not open for this test's user, since
    /// a refused open keeps nothing either way. It counts alone
    /// (`handle_cell::alone`).
    #[test]
    fn winsta0_is_opened_once_a_process() {
        handle_cell::alone(module_path!(), "winsta0_is_opened_once_a_process_alone");
    }

    #[test]
    #[ignore = "winsta0_is_opened_once_a_process runs it in a process of its own"]
    fn winsta0_is_opened_once_a_process_alone() {
        handle_cell::does_not_grow("WinSta0 attaches", || {
            std::thread::spawn(|| {
                let desktop = DesktopThread::start();
                desktop.on_winsta0().map_err(|e| anyhow::anyhow!("{e}"))
            })
            .join()
            .expect("the thread")
        });
    }
}
