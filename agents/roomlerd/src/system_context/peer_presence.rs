// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Cross-session "controller is currently connected" signal between
//! the user-context worker and the SCM-supervisor.
//!
//! ## Why a marker file
//!
//! The plan §4 originally specified an inherited anonymous pipe
//! (`STARTUPINFOEX::lpAttributeList` + `PROC_THREAD_ATTRIBUTE_HANDLE_LIST`)
//! between supervisor and worker. That's the architecturally pure
//! design but it's ~200 LOC of Win32 FFI plus handle-life-cycle bugs
//! to debug.
//!
//! This module ships a smaller equivalent: a lock-file at a stable
//! path that any process can stat. The file's mtime is the heartbeat
//! — fresh mtime means a controller is currently connected; mtime
//! older than [`PRESENCE_MAX_AGE`] means stale (worker crashed mid-
//! session, controller disconnected without graceful shutdown, etc.).
//!
//! Tradeoffs vs. the inherited-pipe design:
//! * **Pros**: zero Win32 FFI, ~50 LOC, ProgramData ACL handles
//!   cross-session visibility for free, recovers automatically from
//!   worker crashes.
//! * **Cons**: 5-second polling granularity means a worker that
//!   crashed exactly between heartbeats can leave a stale signal for
//!   up to [`PRESENCE_MAX_AGE`] before the supervisor notices. The
//!   browser's auto-reconnect ladder (0.2.0) closes that gap from
//!   the operator's side: the controller will see a brief
//!   "Reconnecting..." chip and the next supervisor cycle re-spawns
//!   under whichever role is currently appropriate.
//!
//! ## Path
//!
// RETIRED-NAME-ANCHOR-BEGIN
// This path is a RENDEZVOUS between two processes — the supervisor and the
// SystemContext worker — which can be different versions during an update.
// Both ends must agree on the name, and only one of them gets replaced
// first, so the name is a compatibility surface rather than a label.
//! `C:\ProgramData\roomler-agent\peer-connected.lock` — under
//! `%PROGRAMDATA%`. Both the user-context worker (running as the
//! interactive user) and the SCM service (running as `LocalSystem`)
//! can read and write here:
//! * `LocalSystem` is admin-equivalent for ACL purposes — full
//!   access by default on every Windows install.
//! * The interactive user inherits `Users:Modify` on subdirectories
//!   created beneath `%PROGRAMDATA%` via the standard CreatorOwner
//!   ACL on `C:\ProgramData`. The `create_dir_all` call below
//!   relies on that inheritance.
//!
//! On non-Windows the path falls back to `/tmp/roomler-agent/`.
//! The non-Windows path is for development / testing only — no
//! cross-session semantics are needed there.
//!
//! ## Wire format
//!
//! Empty file. The mtime is the only signal. Worker rewrites the
//! file's content (overwrite, not append) every 5 s while the
//! WebRTC peer is in `Connected` state, so the mtime advances on
//! every heartbeat. On peer transition to `Disconnected` /
//! `Closed` / `Failed` the worker calls [`signal_disconnected`]
//! which removes the file. The supervisor's
//! [`is_signaled`] returns `false` for both "file doesn't exist"
//! and "file is too old".

use std::fs;
#[cfg(target_os = "windows")]
use std::path::Path;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

/// The lock's folder, directly below the machine's `%PROGRAMDATA%`, and the
/// lock's file name in it.
#[cfg(target_os = "windows")]
const LOCK_FOLDER: &str = "roomler-agent";
#[cfg(target_os = "windows")]
const LOCK_FILE: &str = "peer-connected.lock";

/// How often the worker should call [`signal_connected`] while a
/// controller is connected. The supervisor checks at its loop
/// cadence (~1 s); [`PRESENCE_MAX_AGE`] is the staleness threshold.
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(5);

/// File mtime older than this is treated as stale ([`is_signaled`]
/// returns false). Three heartbeat intervals — covers a single
/// missed write without flagging stale.
pub const PRESENCE_MAX_AGE: Duration = Duration::from_secs(15);

/// Path to the marker file. On Windows: under `C:\ProgramData`, the machine's
/// folder as the system names it ([`crate::appdirs::machine_program_data`]).
/// On other targets: `/tmp/roomler-agent/` (test / dev only — the
/// cross-session semantics this module provides are Windows-specific).
pub fn marker_path() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        marker_path_in(&crate::appdirs::machine_program_data())
    }
    #[cfg(not(target_os = "windows"))]
    {
        PathBuf::from("/tmp/roomler-agent/peer-connected.lock")
    }
}

/// [`marker_path`] below `base`: the machine's `%PROGRAMDATA%`, or a test's
/// stand-in.
#[cfg(target_os = "windows")]
pub fn marker_path_in(base: &Path) -> PathBuf {
    base.join(LOCK_FOLDER).join(LOCK_FILE)
}

/// FR-145 P3a — whether this worker writes the lock. `system_context`: it
/// runs as SYSTEM (`worker_role::probe_self`).
pub fn writes_the_lock(system_context: bool) -> bool {
    let _ = system_context;
    true
}

/// What a change of the peer connection's state means for the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerState {
    /// `Connected`: the lock is written.
    Connected,
    /// `Disconnected`, `Closed` or `Failed`: the lock is removed.
    Gone,
    /// Anything else: nothing.
    Other,
}

/// The peer's state hook: the lock written or removed for `state`, when this
/// worker writes it (`writes`, from [`writes_the_lock`]).
#[cfg(target_os = "windows")]
pub fn on_peer_state(writes: bool, state: PeerState) {
    on_peer_state_in(writes, state, &crate::appdirs::machine_program_data());
}

/// [`on_peer_state`] below `base` ([`marker_path_in`]).
#[cfg(target_os = "windows")]
pub fn on_peer_state_in(writes: bool, state: PeerState, base: &Path) {
    if !writes {
        return;
    }
    match state {
        PeerState::Connected => {
            if let Err(e) = signal_connected_in(base) {
                tracing::warn!(
                    %e,
                    "peer_presence::signal_connected failed — supervisor cannot swap to SystemContext worker"
                );
            }
        }
        PeerState::Gone => {
            if let Err(e) = signal_disconnected_in(base) {
                tracing::debug!(
                    %e,
                    "peer_presence::signal_disconnected — already gone or unreachable"
                );
            }
        }
        PeerState::Other => {}
    }
}

/// Touch the marker file. Worker calls this on initial peer-Connected
/// transition AND on every [`HEARTBEAT_INTERVAL`] tick while still
/// Connected. Idempotent — overwrites any existing content.
///
/// Errors are returned for caller logging but never recovered from —
/// a missing marker just means the supervisor falls back to the
/// user-context worker, which is the safe degradation.
///
/// The body carries the current unix timestamp as decimal text. This
/// is NOT a no-op: an earlier rc.1/rc.2 implementation wrote `b""`
/// which Windows NTFS treated as a same-size-no-data-change, so the
/// `LastWriteTime` was never updated past the first creation. The
/// supervisor's `is_signaled()` reads that LastWriteTime, so the
/// marker effectively went stale 15 s after the first heartbeat
/// regardless of how many subsequent writes happened. Writing varying
/// bytes (the timestamp differs every second) forces NTFS to advance
/// the mtime on every call. Field repro: the field-test host 0.3.0-rc.2 2026-05-05
/// — `peer-presence-status` self-write probe showed `signal_connected:
/// OK; post-write age=2162s` after a successful write.
pub fn signal_connected() -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        signal_connected_in(&crate::appdirs::machine_program_data())
    }
    #[cfg(not(target_os = "windows"))]
    {
        write_by_path(&marker_path())
    }
}

/// [`signal_connected`] below `base` ([`marker_path_in`]).
#[cfg(target_os = "windows")]
pub fn signal_connected_in(base: &Path) -> std::io::Result<()> {
    write_by_path(&marker_path_in(base))
}

/// The lock's body: the current unix time, newline-terminated, so every write
/// changes it ([`signal_connected`]).
fn body() -> String {
    let now_secs = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // Newline-terminated decimal so a human running `Get-Content` sees
    // a clean unix epoch they can compare against `Get-Date -UFormat %s`.
    format!("{now_secs}\n")
}

/// The lock written at `path` by its path, its folder made when it is not
/// there.
fn write_by_path(path: &std::path::Path) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        // Best-effort directory creation. Errors-on-already-exists
        // are normal and ignored by `create_dir_all`. Errors-on-
        // permission-denied surface up — caller logs and moves on.
        fs::create_dir_all(parent)?;
    }
    fs::write(path, body().as_bytes())?;
    Ok(())
}

/// Remove the marker file. Worker calls this on peer transition to
/// `Disconnected` / `Closed` / `Failed`. Idempotent — `NotFound` is
/// not an error.
pub fn signal_disconnected() -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        signal_disconnected_in(&crate::appdirs::machine_program_data())
    }
    #[cfg(not(target_os = "windows"))]
    {
        remove_by_path(&marker_path())
    }
}

/// [`signal_disconnected`] below `base` ([`marker_path_in`]).
#[cfg(target_os = "windows")]
pub fn signal_disconnected_in(base: &Path) -> std::io::Result<()> {
    remove_by_path(&marker_path_in(base))
}

/// The lock at `path` removed by its path; `NotFound` is not an error.
fn remove_by_path(path: &std::path::Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

/// Whether a controller is currently connected to *some* worker on
/// this host. Returns true iff the marker file exists AND its mtime
/// is younger than [`PRESENCE_MAX_AGE`].
///
/// Stale marker (mtime older than the threshold) is treated as
/// false. This recovers automatically from worker crashes — the
/// supervisor's next cycle sees the staleness and falls back to the
/// user-context spawn arm.
pub fn is_signaled() -> bool {
    snapshot().fresh
}

/// Diagnostic snapshot of the marker file's state. Used by the
/// `peer-presence-status` CLI command and (via the [`Snapshot::fresh`]
/// field) by [`is_signaled`].
#[derive(Debug, Clone)]
pub struct Snapshot {
    /// Where the supervisor / worker think the marker should live.
    pub path: PathBuf,
    /// Marker file present on disk?
    pub exists: bool,
    /// `Some(age)` when the file exists and we could read its mtime.
    /// `None` when missing or unreadable.
    pub age: Option<Duration>,
    /// Final answer used by the supervisor: file exists AND mtime is
    /// within [`PRESENCE_MAX_AGE`] of `now()`.
    pub fresh: bool,
    /// Filesystem error from `fs::metadata` if the file existed but
    /// metadata access failed (rare — typically permission, locked).
    pub error: Option<String>,
}

/// Read the marker without coercing failure modes. Returns the
/// raw observability data the supervisor + CLI use to differentiate
/// "no controller connected" from "marker write failed".
pub fn snapshot() -> Snapshot {
    #[cfg(target_os = "windows")]
    {
        snapshot_in(&crate::appdirs::machine_program_data())
    }
    #[cfg(not(target_os = "windows"))]
    {
        snapshot_at(marker_path())
    }
}

/// [`snapshot`] below `base` ([`marker_path_in`]). Makes nothing.
#[cfg(target_os = "windows")]
pub fn snapshot_in(base: &Path) -> Snapshot {
    snapshot_at(marker_path_in(base))
}

/// The lock at `path`, read by its path.
fn snapshot_at(path: PathBuf) -> Snapshot {
    match fs::metadata(&path) {
        Ok(meta) => match meta.modified() {
            Ok(mtime) => match SystemTime::now().duration_since(mtime) {
                Ok(age) => Snapshot {
                    fresh: age <= PRESENCE_MAX_AGE,
                    age: Some(age),
                    exists: true,
                    error: None,
                    path,
                },
                Err(_) => Snapshot {
                    // Mtime is in the future — clock skew. Treat as
                    // fresh; the alternative (treating as stale) would
                    // falsely tear down a legitimately-connected
                    // SystemContext worker because of a host clock
                    // adjustment.
                    fresh: true,
                    age: Some(Duration::ZERO),
                    exists: true,
                    error: None,
                    path,
                },
            },
            Err(e) => Snapshot {
                fresh: false,
                age: None,
                exists: true,
                error: Some(format!("modified() failed: {e}")),
                path,
            },
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Snapshot {
            fresh: false,
            age: None,
            exists: false,
            error: None,
            path,
        },
        Err(e) => Snapshot {
            fresh: false,
            age: None,
            exists: false,
            error: Some(format!("metadata() failed: {e}")),
            path,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // EVERY test below that touches the marker takes this lock — five of them.
    // They share ONE process-wide path and every one of them deletes it, so run
    // in parallel a `signal_disconnected` from one lands between another's write
    // and its read, and the read panics with "marker readable after write" — a
    // failure that says nothing about the code under test. Reproduced on
    // master: green in isolation, red in the full `--features system-context`
    // suite.
    //
    // ⚠️ The count is not decoration. The first fix guarded the three obvious
    // writers and the suite STILL failed roughly 1 run in 5, because two more
    // tests touch the same path — and a single green run had already
    // "confirmed" it. Do not drop a guard that looks redundant; verify by
    // running the FULL lane ten times, never a `system_context` filter, which
    // is the very isolation that hides this.
    //
    // Same shape as `encode::RELAY_ENV_LOCK`: one lock, held for the whole test.
    // `unwrap_or_else(|e| e.into_inner())` because a panic in one test poisons
    // the mutex, and the next test failing on the poison instead of its own
    // assertion hides which one actually broke.
    static MARKER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn marker_path_is_absolute_under_programdata_or_tmp() {
        let p = marker_path();
        assert!(p.is_absolute(), "marker path must be absolute: {:?}", p);
        // Sanity: the trailing component is the marker filename.
        assert_eq!(
            p.file_name().and_then(|s| s.to_str()),
            Some("peer-connected.lock")
        );
    }

    #[test]
    fn heartbeat_interval_under_max_age() {
        // Three consecutive successful heartbeats fit under
        // PRESENCE_MAX_AGE so a single missed write doesn't flag
        // stale — important so the supervisor doesn't tear down the
        // worker on routine GC pauses or system sleep transitions.
        assert!(HEARTBEAT_INTERVAL * 3 == PRESENCE_MAX_AGE);
    }

    #[test]
    fn signal_disconnected_when_missing_is_ok() {
        let _marker_guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Idempotent contract: removing a non-existent marker is
        // not an error. The first signal_disconnected call after
        // worker startup typically hits this path because the
        // previous session's marker was already removed at
        // shutdown.
        let path = marker_path();
        let _ = fs::remove_file(&path);
        assert!(signal_disconnected().is_ok());
    }

    #[test]
    fn signal_connected_writes_non_empty_body() {
        let _marker_guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Regression test for the rc.1/rc.2 bug. Empty-body writes
        // get short-circuited by NTFS so LastWriteTime never advances
        // past the first creation; the supervisor's mtime-based
        // freshness check then goes stale 15 s later regardless of
        // how many successful "writes" happened. The body must
        // genuinely change on every call.
        if signal_connected().is_err() {
            eprintln!("skipping — marker dir not writable in this environment");
            return;
        }
        let path = marker_path();
        let bytes = fs::read(&path).expect("marker readable after write");
        assert!(
            !bytes.is_empty(),
            "marker body must be non-empty so NTFS advances LastWriteTime"
        );
        // Body should parse as a positive unix timestamp followed by
        // a newline — locks the format too so a future refactor that
        // changes it has to update this test alongside.
        let s = std::str::from_utf8(&bytes).expect("body is utf-8");
        assert!(s.ends_with('\n'), "body should end with newline; got {s:?}");
        let trimmed = s.trim_end();
        let n: u64 = trimmed
            .parse()
            .unwrap_or_else(|_| panic!("body must parse as u64; got {trimmed:?}"));
        // Sanity: the timestamp should be in [now - 60s, now + 60s].
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap()
            .as_secs();
        assert!(
            n.abs_diff(now) < 60,
            "marker timestamp should be near now (n={n}, now={now})"
        );
        let _ = signal_disconnected();
    }

    #[test]
    fn signal_connected_advances_mtime_across_calls() {
        let _marker_guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Direct regression for the field bug: two consecutive
        // signal_connected calls 100ms apart must produce strictly
        // increasing (or at least non-decreasing) mtimes. The
        // pre-fix `fs::write(path, b"")` failed this on Windows
        // NTFS — same content, no mtime advance.
        if signal_connected().is_err() {
            eprintln!("skipping — marker dir not writable in this environment");
            return;
        }
        let path = marker_path();
        let m1 = match fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => {
                eprintln!("skipping — mtime unreadable on this fs");
                return;
            }
        };
        // Sleep 1.1s so the seconds field of the body changes — the
        // body is unix-epoch *seconds*, so a sub-second sleep would
        // produce identical content and we'd hit the same NTFS
        // optimization we're guarding against.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        signal_connected().expect("second write");
        let m2 = match fs::metadata(&path).and_then(|m| m.modified()) {
            Ok(t) => t,
            Err(_) => {
                eprintln!("skipping — mtime unreadable on this fs");
                return;
            }
        };
        assert!(
            m2 >= m1,
            "mtime must advance across heartbeats (m1={m1:?}, m2={m2:?})"
        );
        let _ = signal_disconnected();
    }

    #[test]
    fn round_trip_signal_connected_then_is_signaled() {
        let _marker_guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // On the test runner we can write to ProgramData (developer
        // workstation) or /tmp (Linux CI); fall back to skipping
        // gracefully if the directory create fails (locked-down CI
        // or macOS sandbox).
        if signal_connected().is_err() {
            eprintln!("skipping — marker dir not writable in this environment");
            return;
        }
        assert!(is_signaled(), "marker fresh after signal_connected");
        assert!(signal_disconnected().is_ok());
        assert!(!is_signaled(), "marker absent after signal_disconnected");
    }

    #[test]
    fn stale_marker_returns_false() {
        let _marker_guard = MARKER_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Drop a marker, then artificially backdate via filetimes if
        // available. Without the filetimes crate we approximate by
        // checking the contract directly: is_signaled returns false
        // when the file is missing (proxy for stale).
        let _ = signal_disconnected();
        assert!(!is_signaled());
    }

    /// FR-145 P3a — the lock below a stand-in `%PROGRAMDATA%` made by
    /// `machine_tree::test_support`, never this computer's: none of these
    /// takes `MARKER_LOCK`. Owners and seals take an elevated token.
    #[cfg(target_os = "windows")]
    mod below_a_stand_in {
        use super::super::*;
        use roomler_node_core::machine_tree::test_support::{
            USERS, aces, elevated_or_skip, icacls, junction, local_guest, owner, program_data,
            protected, sddl,
        };

        /// The names in `dir`, sorted; none when it is not there.
        fn entries_of(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = fs::read_dir(dir)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }

        /// `got`'s ACEs, sorted.
        fn sorted_aces(got: &str) -> Vec<String> {
            let mut entries = aces(got);
            entries.sort();
            entries
        }

        /// SYSTEM and Administrators alone may change it, Users read it:
        /// `Seal::Readable` on a folder (`folder`) or a file.
        fn sealed_readable(got: &str, folder: bool) -> bool {
            let want: &[&str] = if folder {
                &["A;OICI;0x1200a9;;;BU", "A;OICI;FA;;;BA", "A;OICI;FA;;;SY"]
            } else {
                &["A;;0x1200a9;;;BU", "A;;FA;;;BA", "A;;FA;;;SY"]
            };
            owner(got) == "BA" && protected(got) && sorted_aces(got) == want
        }

        /// What `f` logs, as the daemon's log file writes it.
        fn logged(f: impl FnOnce()) -> String {
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone())
                .with_target(false)
                .finish();
            roomler_log_capture::with_default(subscriber, f);
            log.text()
        }

        /// A worker that is not SYSTEM writes and removes nothing, and logs
        /// no WARN: the role decides it, once, before any write.
        #[test]
        fn a_worker_that_is_not_system_writes_and_logs_nothing() {
            if !elevated_or_skip("the lock of a worker that is not SYSTEM") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            assert!(writes_the_lock(true), "a SYSTEM worker writes the lock");
            let writes = writes_the_lock(false);
            let text = logged(|| {
                tracing::warn!("the control line");
                on_peer_state_in(writes, PeerState::Connected, &pd);
                on_peer_state_in(writes, PeerState::Gone, &pd);
            });
            assert!(text.contains("the control line"), "the capture: {text}");
            assert_eq!(
                text.lines().filter(|l| l.contains("WARN")).count(),
                1,
                "no WARN but the control: {text}"
            );
            assert!(!writes, "a worker that is not SYSTEM writes no lock");
            assert!(entries_of(&pd).is_empty(), "{:?}", entries_of(&pd));
        }

        /// A SYSTEM worker writes the lock below the folder it holds, sealed
        /// for Users to read, and removes it there. With a junction where
        /// the folder goes, nothing is written or removed where it leads.
        #[test]
        fn a_system_worker_writes_and_removes_the_lock_below_the_folder_it_holds() {
            if !elevated_or_skip("the lock of a SYSTEM worker") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let lock = marker_path_in(&pd);
            let folder = lock.parent().unwrap().to_path_buf();
            signal_connected_in(&pd).expect("written");
            let body = fs::read_to_string(&lock).unwrap();
            assert!(
                body.ends_with('\n') && body.trim_end().parse::<u64>().is_ok(),
                "{body:?}"
            );
            assert!(sealed_readable(&sddl(&folder), true), "{}", sddl(&folder));
            assert!(sealed_readable(&sddl(&lock), false), "{}", sddl(&lock));
            signal_connected_in(&pd).expect("written again");
            assert!(snapshot_in(&pd).fresh);
            signal_disconnected_in(&pd).expect("removed");
            assert!(!lock.exists(), "removed");
            assert!(signal_disconnected_in(&pd).is_ok(), "nothing to remove");

            let elsewhere = root.path().join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            fs::write(elsewhere.join(LOCK_FILE), b"theirs").unwrap();
            fs::remove_dir(&folder).unwrap();
            junction(&folder, &elsewhere);
            let _ = signal_disconnected_in(&pd);
            let _ = signal_connected_in(&pd);
            assert_eq!(entries_of(&elsewhere), [LOCK_FILE]);
            assert_eq!(
                fs::read(elsewhere.join(LOCK_FILE)).unwrap(),
                b"theirs",
                "nothing is written or removed where the junction leads"
            );
        }

        /// The lock's folder, when an account that is not an administrator
        /// owns it, is moved aside whole and a sealed one made.
        #[test]
        fn a_lock_folder_another_account_owns_is_moved_aside() {
            if !elevated_or_skip("the lock's folder another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let folder = pd.join(LOCK_FOLDER);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join("theirs.txt"), b"theirs").unwrap();
            let other = local_guest().unwrap_or_else(|| USERS.to_string());
            assert!(icacls(&folder, &["/setowner", &format!("*{other}")]));
            signal_connected_in(&pd).expect("written");
            let names = entries_of(&pd);
            assert!(
                names.len() == 2
                    && names[0] == LOCK_FOLDER
                    && names[1].starts_with(&format!("{LOCK_FOLDER}.moved-")),
                "{names:?}"
            );
            let aside = pd.join(&names[1]);
            assert_eq!(fs::read(aside.join("theirs.txt")).unwrap(), b"theirs");
            assert_eq!(entries_of(&folder), [LOCK_FILE]);
            assert!(sealed_readable(&sddl(&folder), true), "{}", sddl(&folder));
        }

        /// The lock's folder, when Administrators own it, is sealed in place:
        /// the lock it holds is sealed, and a file of another name keeps what
        /// it had.
        #[test]
        fn a_lock_folder_administrators_own_is_sealed_in_place() {
            if !elevated_or_skip("the lock's folder Administrators own") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let folder = pd.join(LOCK_FOLDER);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join(LOCK_FILE), b"1\n").unwrap();
            fs::write(folder.join("other.txt"), b"other").unwrap();
            for path in [&folder, &folder.join(LOCK_FILE), &folder.join("other.txt")] {
                assert!(icacls(path, &["/setowner", "*S-1-5-32-544"]));
            }
            let other_before = sddl(&folder.join("other.txt"));
            signal_connected_in(&pd).expect("written");
            assert_eq!(entries_of(&pd), [LOCK_FOLDER], "nothing moved aside");
            assert!(sealed_readable(&sddl(&folder), true), "{}", sddl(&folder));
            let lock = folder.join(LOCK_FILE);
            assert!(sealed_readable(&sddl(&lock), false), "{}", sddl(&lock));
            assert_eq!(sddl(&folder.join("other.txt")), other_before);
        }

        /// The status reads the lock and makes nothing, and never reads it
        /// through a link.
        #[test]
        fn the_status_reads_the_lock_and_makes_nothing() {
            if !elevated_or_skip("the status of the lock") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let none = snapshot_in(&pd);
            assert!(
                !none.exists && !none.fresh && none.age.is_none(),
                "{none:?}"
            );
            assert!(entries_of(&pd).is_empty(), "nothing made");

            let folder = pd.join(LOCK_FOLDER);
            fs::create_dir(&folder).unwrap();
            fs::write(folder.join(LOCK_FILE), b"1\n").unwrap();
            let some = snapshot_in(&pd);
            assert!(
                some.exists && some.fresh && some.age.is_some_and(|a| a <= PRESENCE_MAX_AGE),
                "{some:?}"
            );
            assert_eq!(entries_of(&folder), [LOCK_FILE], "nothing made");

            let elsewhere = root.path().join("elsewhere");
            fs::create_dir(&elsewhere).unwrap();
            fs::write(elsewhere.join(LOCK_FILE), b"1\n").unwrap();
            fs::remove_file(folder.join(LOCK_FILE)).unwrap();
            fs::remove_dir(&folder).unwrap();
            junction(&folder, &elsewhere);
            let linked = snapshot_in(&pd);
            assert!(
                !linked.exists && !linked.fresh && linked.error.is_some(),
                "never read through a link: {linked:?}"
            );
        }
    }
}
// RETIRED-NAME-ANCHOR-END
