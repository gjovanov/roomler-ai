// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-145 D8 — the gate on writes in the Windows machine folder.
//!
//! FR-145 puts every write that SYSTEM, or an elevated administrator, makes
//! in the machine folder (`%ProgramData%\roomler\<segment>`) and its parent
//! on [`crate::machine_tree::HeldPath`]: a walk from `%ProgramData%` that
//! never follows a link, and acts through the handles it holds. This test
//! keeps it so: a new write by path there fails it, by name.
//!
//! **What it reads**: every file a Windows build, not a test build, of the
//! daemon, Setup and the per-Machine package's custom actions compiles, with
//! every package of this repository each of them links ([`ROOTS`], walked as
//! [`crate::folder_gate`] walks the daemon). Code behind `cfg(test)` or the
//! `test-fixtures` feature is not read. A `cfg` the gate cannot read counts
//! as compiled.
//!
//! **What acts on the machine folder**: a function, `const` or `static`
//! whose body names it:
//! - a call of [`SOURCES`] (`appdirs::machine_global_dir` and the other
//!   calls that name the machine folder or `%ProgramData%`, and
//!   `logging::log_dir`, which is `service-logs` in a service's process), or
//!   of `MachineTree::here` or `MachineTree::under`;
//! - a function of the scanned code that returns a path and names one, or a
//!   `const` or `static` that holds one, found to a fixed point;
//! - a literal path below `%ProgramData%` (`C:\ProgramData\…`,
//!   `%ProgramData%\…`), so a write that names a segment of its own instead
//!   of taking the folder from `appdirs` is one;
//!
//! and every function a row of [`BY_PATH`] names: one whose callers hand it
//! a machine-folder path. A function counts where it is called, or passed
//! as a value by a path of more than one name: one name alone, not called,
//! is a variable. A function counts by its name, so a function of the same
//! name elsewhere counts too: that only adds to what is checked.
//!
//! **What counts as a write by path**: a call of one of [`FS_WRITES`] in
//! `std::fs` or `tokio::fs`, one of [`TYPE_WRITES`] (`File::create`,
//! `OpenOptions::new`, `DirBuilder::new`, `tempfile`'s
//! `Builder::tempdir_in` and `NamedTempFile::persist`, …),
//! `machine_tree::create_fresh`, or one of the Win32 calls in
//! [`OS_WRITES`]; called, or passed as a value; by its path, imported by
//! name, or renamed; and a call of a method of [`METHOD_WRITES`]
//! (`.tempdir_in`, `.persist`, …), whatever its receiver; in a macro's
//! arguments too.
//!
//! **The rule**: outside [`HELD`], such a function makes no write by path,
//! or exactly the writes its row names, each row with its reason ([`Why`]).
//! The writes compare as a multiset: a second write of one call fails, a
//! write of another call fails, and a row that names a write the function no
//! longer makes, or a function that is no longer there, fails as stale. A
//! row names one function of one file: there is no wildcard, and no row
//! covers a folder or a module. A failure names the file, the line and the
//! way out. The gate prints its rows' count by reason on every run.
//!
//! **A glob import** (`use std::fs::*`, `use tempfile::*`) of a module whose
//! writes the gate knows by their names ([`hides_writes`]) hides those
//! names, so in a product build it fails the gate on its own, in any form,
//! naming its line: import the names.
//!
//! **What it does not see**: a function its caller hands a machine-folder
//! path that no row names (the rows name every such function known); a path
//! that reaches a write through a method (`tree.folder()`: a parser does not
//! know a receiver's type) or through a helper of a helper that is not a
//! function returning a path; a write by a method whose name many types
//! share (`open`, `create`) on an `OpenOptions` or a `DirBuilder` made in
//! another function; a glob import that a macro builds from its input; and a
//! process the roots do not link, such as the tray, which runs as the
//! signed-in person.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use proc_macro2::{TokenStream, TokenTree};
use syn::visit::{self, Visit};

use crate::folder_gate::{Build, Graph, Sources, compiled, files_of, repo_root, segments};

/// The packages the gate reads, with every package of this repository each
/// links: the daemon; Setup, whose elevated steps write the machine config;
/// and the per-Machine package's custom actions, which run as SYSTEM.
const ROOTS: &[&str] = &["roomlerd", "roomler-setup", "roomler-msi-ca"];

/// The helper the rule names: its writes are by handle.
const HELD: &str = "crates/agent-core/src/machine_tree/held.rs";

/// The calls that name the machine folder, its parent's `%ProgramData%` or
/// a folder below them. `logging::log_dir` is the folder this process logs
/// in: in a process with a service role on Windows, the machine folder's
/// `service-logs`.
const SOURCES: &[&str] = &[
    "machine_global_dir",
    "machine_program_data",
    "machine_global_config_path",
    "resolve_machine_global",
    "service_log_dir",
    "log_dir",
    "unattended_default",
];

/// `machine_tree::MachineTree`, whose constructors name the machine folder.
const TREE: &str = "MachineTree";
const TREE_CALLS: &[&str] = &["here", "under"];

/// `std::fs`'s (and `tokio::fs`'s) calls that create, write, rename, copy,
/// remove, link or re-permission an entry by its path.
const FS_WRITES: &[&str] = &[
    "write",
    "create_dir",
    "create_dir_all",
    "rename",
    "copy",
    "remove_file",
    "remove_dir",
    "remove_dir_all",
    "hard_link",
    "soft_link",
    "symlink",
    "symlink_file",
    "symlink_dir",
    "set_permissions",
];

/// A type's or a crate's calls that open, make or place an entry by its path:
/// `std`'s, `tempfile`'s, and `tracing_appender`'s rolling log, which opens
/// each of its files by path. A builder whose last call takes the path
/// (`OpenOptions`, `DirBuilder`) counts where it is made.
const TYPE_WRITES: &[(&str, &str)] = &[
    ("File", "create"),
    ("File", "create_new"),
    ("File", "options"),
    ("OpenOptions", "new"),
    ("DirBuilder", "new"),
    ("DirBuilder", "create"),
    ("NamedTempFile", "new_in"),
    ("NamedTempFile", "with_prefix_in"),
    ("NamedTempFile", "with_suffix_in"),
    ("NamedTempFile", "persist"),
    ("NamedTempFile", "persist_noclobber"),
    ("TempPath", "persist"),
    ("TempPath", "persist_noclobber"),
    ("TempDir", "new_in"),
    ("TempDir", "with_prefix_in"),
    ("TempDir", "with_suffix_in"),
    ("SpooledTempFile", "new_in"),
    ("Builder", "tempfile_in"),
    ("Builder", "tempdir_in"),
    ("Builder", "make_in"),
    ("tempfile", "tempfile_in"),
    ("tempfile", "tempdir_in"),
    ("tempfile", "spooled_tempfile_in"),
    ("RollingFileAppender", "builder"),
    ("RollingFileAppender", "new"),
    ("rolling", "daily"),
    ("rolling", "hourly"),
    ("rolling", "minutely"),
    ("rolling", "never"),
];

/// `tempfile`'s methods that make or place an entry by a path they are
/// given: its `Builder`'s, and the `persist` of a `NamedTempFile` or a
/// `TempPath`. A parser does not know a receiver's type, so a method of one
/// of these names is one, named `.<name>`.
const METHOD_WRITES: &[&str] = &[
    "tempfile_in",
    "tempdir_in",
    "make_in",
    "persist",
    "persist_noclobber",
];

/// The Win32 calls that create, open to write, rename, copy, remove, link or
/// re-permission an entry by its path.
const OS_WRITES: &[&str] = &[
    "CreateFileW",
    "CreateDirectoryW",
    "CreateDirectoryExW",
    "MoveFileW",
    "MoveFileExW",
    "MoveFileWithProgressW",
    "ReplaceFileW",
    "CopyFileW",
    "CopyFileExW",
    "CopyFile2",
    "DeleteFileW",
    "RemoveDirectoryW",
    "CreateHardLinkW",
    "CreateSymbolicLinkW",
    "SetFileAttributesW",
    "SetFileSecurityW",
    "SetNamedSecurityInfoW",
];

/// `machine_tree`'s new file by path: the by-path branches' own helper.
const CREATE_FRESH: &str = "create_fresh";

/// Why a row's writes stay by path.
#[derive(Clone, Copy, Debug)]
enum Why {
    /// FR-145's kill switch: with `ROOMLERD_MACHINE_TREE_HELD=0` the site
    /// writes by path, as before FR-145. The text says what else the
    /// function writes by path that is not the machine folder.
    Switch(&'static str),
    /// The write is not one SYSTEM or an elevated process makes in the
    /// machine folder: the text says whose it is.
    NotTheMachines(&'static str),
    /// Decision D5's own design pass: file transfer.
    D5(&'static str),
    /// Decision D11's own design pass: the recorder's own writes inside the
    /// held `recordings` folder.
    D11(&'static str),
}

impl Why {
    fn kind(self) -> &'static str {
        match self {
            Why::Switch(_) => "the kill switch's branch",
            Why::NotTheMachines(_) => "not the machine's",
            Why::D5(_) => "D5",
            Why::D11(_) => "D11",
        }
    }
}

/// A function that writes by path and acts on the machine folder, or whose
/// callers hand it a machine-folder path: `(file, function, writes, why)`.
/// The function is named as the gate names it: inside an inline `mod` or an
/// `impl`, after that module's or type's name (`sealed::seal_in`,
/// `HeldRollingWriter::write`). `writes` is the multiset of its writes by
/// path, as the gate names them (`fs::write`, `File::create`,
/// `MoveFileExW`); none, for a function that is watched and writes by handle
/// alone.
type Row = (&'static str, &'static str, &'static [&'static str], Why);

/// A machine-folder writer's by-path branch: the switch at 0, or a file of
/// the same name outside the machine folder (a person's daemon writes its own
/// profile with the same code).
const SWITCH_OR_ELSEWHERE: &str = "with the switch at 0, or for a file outside the machine folder";

/// A `service-logs` writer's by-path branch, in the folder `init` opened
/// (`logging::log_dir`): with the switch on, a process with a service role
/// holds `service-logs` there and writes by handle (`logging::held_logs`), or,
/// its hold refused, logs in its profile's folder. So what else it writes by
/// path is in a profile's log folder, as is the install record's copy there
/// that a settle rewrites (#3302).
const HOLDS_NO_LOGS: &str = "a profile's log folder: where a process with no service role logs, \
                             or one whose hold of `service-logs` was refused";

/// A writer of a file in `service-logs` with no write by path of its own: it
/// writes through `caps_cache::write_atomic`, whose row is the by-path branch.
/// Its row watches it, because its callers hand it the file's path.
const THROUGH_WRITE_ATOMIC: &str = "no write by path of its own: it writes through \
                                    `caps_cache::write_atomic`, whose row is the by-path branch; \
                                    watched, because its callers hand it a file in `service-logs`";

/// File transfer's own writes, staging and drops: decision D5.
const FILE_TRANSFER: &str = "file transfer's staging and drops, decision D5's own design pass";

/// The recorder's own writes inside the held `recordings` folder: D11.
const RECORDER: &str = "the recorder's own writes inside the held `recordings` folder, decision \
                        D11's own design pass";

/// Every write by path left in a function that acts on the machine folder,
/// with why. One row a function; see [`Row`].
const BY_PATH: &[Row] = &[
    // The machine config's writers (P3a, P3b-1).
    (
        "crates/agent-core/src/config.rs",
        "probe_writable",
        &["fs::create_dir_all", "File::create", "fs::remove_file"],
        Why::Switch(
            "with the switch at 0, or for a config outside the machine folder; at the machine \
             location Setup's probe holds the folder and makes its file below it (`probe_held`)",
        ),
    ),
    (
        "crates/agent-core/src/config.rs",
        "keep_unreadable",
        &["create_fresh"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/config.rs",
        "save_with_base",
        &[
            "fs::create_dir_all",
            "fs::remove_file",
            "create_fresh",
            "fs::rename",
            "fs::remove_file",
        ],
        Why::Switch(
            "with the switch at 0, or for a config outside the machine folder; at the machine \
             location the save holds the folder and writes below it (`hold_for_a_save`)",
        ),
    ),
    (
        "crates/agent-core/src/config.rs",
        "rotate_prev",
        &["create_fresh", "fs::rename", "fs::remove_file"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/config.rs",
        "move_where_none_is",
        &["MoveFileExW", "fs::remove_file"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/config.rs",
        "take_machine_folder",
        &["fs::create_dir_all"],
        Why::Switch("Setup's take, with the switch at 0"),
    ),
    (
        "crates/agent-core/src/config.rs",
        "make_machine_parent",
        &["fs::create_dir_all"],
        Why::Switch("Setup's seal of the parent, with the switch at 0"),
    ),
    // `machine_tree`'s by-path helpers.
    (
        "crates/agent-core/src/machine_tree.rs",
        "create_fresh",
        &["fs::remove_file", "OpenOptions::new"],
        Why::Switch("the by-path branches' own new file: each caller is a row here"),
    ),
    (
        "crates/agent-core/src/machine_tree.rs",
        "win::open_as",
        &["OpenOptions::new"],
        Why::Switch(
            "an open by path, asked for the owner and the DACL only by `open_by_walk` with the \
             switch at 0; every other caller reads",
        ),
    ),
    (
        "crates/agent-core/src/machine_tree.rs",
        "rename_where_none_is",
        &["MoveFileExW"],
        Why::Switch("a save's close keeping an entry aside, with the switch at 0"),
    ),
    // P1's crash records, P3a's attention file.
    (
        "crates/agent-core/src/crash_recorder.rs",
        "record_inner_at",
        &["File::create", "fs::rename"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/crash_recorder.rs",
        "Place::to_write",
        &["fs::create_dir_all"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/crash_recorder.rs",
        "Sidecar::remove",
        &["fs::remove_file"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/crash_recorder.rs",
        "quarantine",
        &["fs::create_dir_all", "fs::rename"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/crash_recorder.rs",
        "append_verdict",
        &["OpenOptions::new"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "crates/agent-core/src/notify.rs",
        "raise_attention_at_full",
        &["fs::create_dir_all", "fs::write"],
        Why::Switch("with the switch at 0, or a person's own attention file in their profile"),
    ),
    (
        "crates/agent-core/src/notify.rs",
        "remove_attention_file",
        &["fs::remove_file"],
        Why::Switch("with the switch at 0, or a person's own attention file in their profile"),
    ),
    // P2's `service-logs` writers.
    (
        "crates/agent-core/src/logging.rs",
        "init",
        &["fs::create_dir_all", "RollingFileAppender::builder"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    (
        "crates/agent-core/src/logging.rs",
        "stderr_file::point_stderr_at",
        &["OpenOptions::new"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    (
        "crates/agent-core/src/logging.rs",
        "prune_old_logs_at",
        &["fs::remove_file"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    (
        "crates/agent-core/src/logging.rs",
        "install_panic_hook",
        &["fs::write"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    // With the switch on, its by-path branch leaves a file under
    // `ProgramData` that no hold covers alone (`held_logs::not_by_path`), as
    // the marker's two below do.
    (
        "agents/roomlerd/src/encode/caps_cache.rs",
        "write_atomic",
        &[
            "fs::create_dir_all",
            "fs::write",
            "fs::rename",
            "fs::remove_file",
        ],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "agents/roomlerd/src/post_install.rs",
        "write_record_file",
        &[
            "fs::create_dir_all",
            "fs::write",
            "fs::remove_file",
            "fs::rename",
            "fs::remove_file",
            "fs::write",
        ],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    (
        "agents/roomlerd/src/post_install.rs",
        "keep_wedged_log",
        &["fs::rename", "fs::copy"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    (
        "agents/roomlerd/src/updater.rs",
        "record_update_attempt",
        &["fs::create_dir_all", "fs::write"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    (
        "agents/roomlerd/src/updater.rs",
        "record_push_at",
        &["fs::create_dir_all", "fs::write"],
        Why::Switch(HOLDS_NO_LOGS),
    ),
    // P3b-2's: the GPU clock pin's marker; the caches that write through
    // `caps_cache::write_atomic`, watched.
    (
        "agents/roomlerd/src/gpu_clock.rs",
        "write_marker",
        &["fs::write"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "agents/roomlerd/src/gpu_clock.rs",
        "remove_marker",
        &["fs::remove_file"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "agents/roomlerd/src/encode/caps_cache.rs",
        "store",
        &[],
        Why::Switch(THROUGH_WRITE_ATOMIC),
    ),
    (
        "agents/roomlerd/src/encode/fps_class_cache.rs",
        "record",
        &[],
        Why::Switch(THROUGH_WRITE_ATOMIC),
    ),
    (
        "agents/roomlerd/src/encode/gpu_cross.rs",
        "store",
        &[],
        Why::Switch(THROUGH_WRITE_ATOMIC),
    ),
    // P3a's and P3b-1's daemon writers.
    (
        "agents/roomlerd/src/supervision.rs",
        "write_record_in",
        &["File::create", "fs::rename", "fs::remove_file"],
        Why::Switch(
            "with the switch at 0, or a record outside the machine folder (a person's daemon)",
        ),
    ),
    (
        "agents/roomlerd/src/win_service/system_context_attempt.rs",
        "record_at",
        &[
            "fs::create_dir_all",
            "create_fresh",
            "fs::rename",
            "fs::remove_file",
        ],
        Why::Switch("with the switch at 0"),
    ),
    (
        "agents/roomlerd/src/companion/launch_once.rs",
        "record_in",
        &["fs::create_dir_all", "OpenOptions::new"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "agents/roomlerd/src/companion/launch_once.rs",
        "release",
        &["fs::remove_file"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "agents/roomlerd/src/system_context/peer_presence.rs",
        "write_by_path",
        &["fs::create_dir_all", "fs::write"],
        Why::Switch("with the switch at 0, where every worker writes it, as before"),
    ),
    (
        "agents/roomlerd/src/system_context/peer_presence.rs",
        "remove_by_path",
        &["fs::remove_file"],
        Why::Switch("with the switch at 0, where every worker writes it, as before"),
    ),
    (
        "agents/roomlerd/src/peer_auth.rs",
        "write_private",
        &[
            "fs::create_dir_all",
            "fs::remove_file",
            "OpenOptions::new",
            "fs::rename",
        ],
        Why::Switch(
            "the machine config's key files with the switch at 0; a person's own keys otherwise",
        ),
    ),
    (
        "agents/roomlerd/src/peer_auth.rs",
        "sealed::seal_in",
        &["fs::create_dir_all"],
        Why::NotTheMachines(
            "the config's folder when it is a person's own; the machine folder is made by handle \
             (`machine_owned`), by path only with the switch at 0",
        ),
    ),
    (
        "agents/roomlerd/src/recording/folder.rs",
        "prepare_unattended_in",
        &["fs::create_dir_all"],
        Why::Switch(SWITCH_OR_ELSEWHERE),
    ),
    (
        "agents/roomlerd/src/recording/launch.rs",
        "win::lock_to_service_accounts",
        &["SetFileSecurityW"],
        Why::Switch("called by `prepare_unattended_in`'s by-path branch alone"),
    ),
    // Setup.
    (
        "agents/roomler-setup/src/orchestrator_agent.rs",
        "config_open_to_this_process",
        &["File::create", "fs::remove_file"],
        Why::NotTheMachines(
            "the wizard when it is not elevated, the one case its caller runs it in: a process \
             with the person's own rights, which holds nothing",
        ),
    ),
    (
        "agents/roomler-setup/src/orchestrator_agent.rs",
        "run_install_inner",
        &["fs::remove_file"],
        Why::NotTheMachines(
            "the downloaded package, in Setup's own staging folder (`package_step::Staging`); \
             the machine config's path is only handed on",
        ),
    ),
    // File transfer (D5).
    (
        "agents/roomlerd/src/files.rs",
        "new_file",
        &["OpenOptions::new"],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "set_hidden",
        &["SetFileAttributesW"],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "sweep_orphans_dir_here",
        &[
            "fs::remove_dir_all",
            "fs::remove_dir_all",
            "fs::remove_dir_all",
        ],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "FilesHandler::start_upload",
        &["fs::create_dir_all", "fs::create_dir", "fs::write"],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "FilesHandler::resume_upload",
        &["OpenOptions::new", "OpenOptions::new"],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "FilesHandler::cancel_incoming",
        &["fs::remove_dir_all", "fs::remove_dir"],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "Ending::place",
        &[
            "fs::create_dir_all",
            "fs::rename",
            "fs::copy",
            "fs::remove_file",
            "fs::remove_dir_all",
            "fs::remove_dir",
        ],
        Why::D5(FILE_TRANSFER),
    ),
    (
        "agents/roomlerd/src/files.rs",
        "place_across",
        &[
            "fs::create_dir_all",
            "OpenOptions::new",
            "fs::remove_file",
            "fs::remove_dir_all",
            "fs::remove_dir",
        ],
        Why::D5(FILE_TRANSFER),
    ),
    // The recorder (D11).
    (
        "agents/roomlerd/src/recording/recorder.rs",
        "run_with_audio",
        &[
            "fs::create_dir_all",
            "fs::create_dir_all",
            "fs::rename",
            "fs::write",
        ],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/recorder.rs",
        "PartialLock::try_take",
        &["OpenOptions::new"],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/recorder.rs",
        "PartialLock::drop",
        &["fs::remove_file"],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/recorder.rs",
        "finalize_into_place",
        &["fs::remove_file"],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/recorder.rs",
        "reconcile_partials",
        &["fs::remove_file", "fs::rename", "fs::write"],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/mp4.rs",
        "FragmentedWriter::create",
        &["OpenOptions::new"],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/mp4.rs",
        "finalize_with_room",
        &[
            "fs::remove_file",
            "OpenOptions::new",
            "fs::rename",
            "fs::remove_file",
        ],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/export.rs",
        "export",
        &[
            "fs::create_dir_all",
            "fs::remove_file",
            "fs::remove_file",
            "fs::remove_file",
            "fs::remove_file",
        ],
        Why::D11(RECORDER),
    ),
    (
        "agents/roomlerd/src/recording/manager.rs",
        "delete_recording",
        &["fs::remove_file", "fs::remove_file", "fs::remove_file"],
        Why::D11(RECORDER),
    ),
];

/// One function, `const` or `static` of a file, as a Windows product build
/// compiles it.
#[derive(Debug, Clone)]
struct Item {
    /// Its name, after the inline modules and the `impl` it is in.
    name: String,
    /// The `fn`'s own name, and how many `fn`s of that name come before it
    /// in its file: where its line is.
    fn_name: String,
    ordinal: usize,
    /// A function whose return type names `Path` or `PathBuf`.
    returns_path: bool,
    /// A `const` or `static`.
    holds: bool,
    /// What in its body names the machine folder, the first one.
    names: Option<String>,
    /// Its writes by path, in their order: each as the gate names it, and
    /// its last name as the file writes it.
    writes: Vec<(String, String)>,
}

/// What a file's `use` items rename, and the modules the names they bring in
/// come from.
#[derive(Default)]
struct Imports {
    /// `alias → name`, for each `use … as alias`.
    renamed: BTreeMap<String, String>,
    /// `name → modules`: the modules a name (as the file writes it) is
    /// imported from, so `fs`'s `write` or `tempfile`'s `tempfile_in`,
    /// imported by name, is the write it names.
    from: BTreeMap<String, BTreeSet<String>>,
}

impl Imports {
    fn of(file: &syn::File) -> Self {
        struct Uses(Imports);
        impl<'ast> Visit<'ast> for Uses {
            fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
                self.0.tree(&i.tree, &mut Vec::new());
            }
            // `extern crate tempfile as t;` renames a crate as `use … as`
            // renames an item.
            fn visit_item_extern_crate(&mut self, i: &'ast syn::ItemExternCrate) {
                if let Some((_, alias)) = &i.rename {
                    self.0
                        .renamed
                        .insert(alias.to_string(), i.ident.to_string());
                }
            }
        }
        let mut uses = Uses(Imports::default());
        uses.visit_file(file);
        uses.0
    }

    fn tree(&mut self, tree: &syn::UseTree, prefix: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                self.tree(&p.tree, prefix);
                prefix.pop();
            }
            syn::UseTree::Group(g) => g.items.iter().for_each(|t| self.tree(t, prefix)),
            syn::UseTree::Name(n) => self.imported(n.ident.to_string(), prefix),
            syn::UseTree::Rename(r) => {
                let alias = r.rename.to_string();
                self.imported(alias.clone(), prefix);
                self.renamed.insert(alias, r.ident.to_string());
            }
            syn::UseTree::Glob(_) => {}
        }
    }

    /// `name`, as the file writes it, comes from the module `prefix` ends in.
    fn imported(&mut self, name: String, prefix: &[String]) {
        if let Some(module) = prefix.last() {
            self.from.entry(name).or_default().insert(module.clone());
        }
    }

    /// `path` with its first name as the item it renames.
    fn resolved(&self, path: &[String]) -> Vec<String> {
        let mut path = path.to_vec();
        if let Some(first) = path.first_mut()
            && let Some(name) = self.renamed.get(first.as_str())
        {
            *first = name.clone();
        }
        path
    }

    /// The write by path `path` names, as the gate names it.
    fn write_of(&self, path: &[String]) -> Option<String> {
        let resolved = self.resolved(path);
        match resolved.as_slice() {
            [] => None,
            [one] => {
                let module = self.from.get(&path[0]).and_then(|modules| {
                    modules.iter().find(|module| {
                        module.as_str() == "fs" && FS_WRITES.contains(&one.as_str())
                            || TYPE_WRITES.contains(&(module.as_str(), one.as_str()))
                    })
                });
                if let Some(module) = module {
                    Some(format!("{module}::{one}"))
                } else if OS_WRITES.contains(&one.as_str()) || one == CREATE_FRESH {
                    Some(one.clone())
                } else {
                    None
                }
            }
            [.., module, last] => {
                if module == "fs" && FS_WRITES.contains(&last.as_str()) {
                    Some(format!("fs::{last}"))
                } else if TYPE_WRITES.contains(&(module.as_str(), last.as_str())) {
                    Some(format!("{module}::{last}"))
                } else if OS_WRITES.contains(&last.as_str()) || last == CREATE_FRESH {
                    Some(last.clone())
                } else {
                    None
                }
            }
        }
    }

    /// Whether `path` names the machine folder: a source, or a name `known`
    /// holds. A function, a source or one `known` holds, counts where it is
    /// `called` or named by a path of more than one name (passed as a value):
    /// a variable of its name is not one.
    fn names(&self, path: &[String], known: &Known, called: bool) -> bool {
        let resolved = self.resolved(path);
        let Some(last) = resolved.last() else {
            return false;
        };
        let a_function = called || path.len() > 1;
        a_function && (SOURCES.contains(&last.as_str()) || known.fns.contains(last))
            || known.holds.contains(last)
            || matches!(resolved.as_slice(), [.., ty, call]
                if ty == TREE && TREE_CALLS.contains(&call.as_str()))
    }
}

/// What the scan finds across files, to a fixed point: the functions that
/// return a path and name the machine folder, and the `const`s and
/// `static`s that hold one.
#[derive(Default, PartialEq)]
struct Known {
    fns: BTreeSet<String>,
    holds: BTreeSet<String>,
}

/// Whether a literal names a path below `%ProgramData%`.
fn program_data_path(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.match_indices("programdata").any(|(at, word)| {
        let before = text[..at].chars().next_back();
        let after = text[at + word.len()..].chars().next();
        matches!(before, Some('\\' | '/' | '%'))
            && matches!(after, None | Some('\\' | '/' | '%' | '"'))
    })
}

/// A `cfg` that holds only for a test: `test`, the `test-fixtures` feature,
/// `any` of only those, or an `all` that holds one.
fn fixtures_only(meta: &syn::Meta) -> bool {
    match meta {
        syn::Meta::Path(path) => path.is_ident("test"),
        syn::Meta::NameValue(pair) => {
            pair.path.is_ident("feature")
                && matches!(&pair.value, syn::Expr::Lit(syn::ExprLit {
                    lit: syn::Lit::Str(value),
                    ..
                }) if value.value() == "test-fixtures")
        }
        syn::Meta::List(list) => {
            let nested: Vec<syn::Meta> = list
                .parse_args_with(
                    syn::punctuated::Punctuated::<syn::Meta, syn::Token![,]>::parse_terminated,
                )
                .map(|p| p.into_iter().collect())
                .unwrap_or_default();
            if list.path.is_ident("any") {
                !nested.is_empty() && nested.iter().all(fixtures_only)
            } else if list.path.is_ident("all") {
                nested.iter().any(fixtures_only)
            } else {
                false
            }
        }
    }
}

/// Is the thing these attributes sit on in a Windows product build?
fn product(attrs: &[syn::Attribute]) -> bool {
    compiled(attrs, Build::Windows)
        && !attrs.iter().any(|attr| {
            attr.path().is_ident("cfg")
                && attr
                    .parse_args::<syn::Meta>()
                    .is_ok_and(|meta| fixtures_only(&meta))
        })
}

/// What one item's body does.
struct Body<'a> {
    imports: &'a Imports,
    known: &'a Known,
    names: Option<String>,
    writes: Vec<(String, String)>,
}

impl Body<'_> {
    fn path(&mut self, path: &[String], called: bool) {
        if let Some(write) = self.imports.write_of(path) {
            let written = path.last().cloned().unwrap_or_default();
            self.writes.push((write, written));
        }
        if self.names.is_none() && self.imports.names(path, self.known, called) {
            self.names = Some(path.join("::"));
        }
    }

    /// A call of the method `name`: one of [`METHOD_WRITES`] is a write.
    fn method(&mut self, name: &str) {
        if METHOD_WRITES.contains(&name) {
            self.writes.push((format!(".{name}"), name.to_owned()));
        }
    }

    fn literal(&mut self, lit: &syn::Lit) {
        if let syn::Lit::Str(text) = lit
            && self.names.is_none()
            && program_data_path(&text.value())
        {
            self.names = Some(format!("{:?}", text.value()));
        }
    }

    /// A macro's tokens, which the parser leaves unparsed: every literal,
    /// every path not after a `.`, and every method called.
    fn tokens(&mut self, tokens: TokenStream) {
        let tokens: Vec<TokenTree> = tokens.into_iter().collect();
        let mut at = 0;
        while at < tokens.len() {
            match &tokens[at] {
                TokenTree::Group(group) => self.tokens(group.stream()),
                TokenTree::Literal(literal) => self.literal(&syn::Lit::new(literal.clone())),
                TokenTree::Punct(_) => {}
                TokenTree::Ident(_) => {
                    let method = at > 0
                        && matches!(&tokens[at - 1], TokenTree::Punct(p) if p.as_char() == '.');
                    let mut path = Vec::new();
                    while let Some(TokenTree::Ident(ident)) = tokens.get(at) {
                        path.push(ident.to_string());
                        let colons = matches!(
                            (tokens.get(at + 1), tokens.get(at + 2)),
                            (Some(TokenTree::Punct(a)), Some(TokenTree::Punct(b)))
                                if a.as_char() == ':' && b.as_char() == ':'
                        );
                        if !colons || !matches!(tokens.get(at + 3), Some(TokenTree::Ident(_))) {
                            break;
                        }
                        at += 3;
                    }
                    let called = matches!(tokens.get(at + 1), Some(TokenTree::Group(g))
                        if g.delimiter() == proc_macro2::Delimiter::Parenthesis);
                    if !method {
                        self.path(&path, called);
                    } else if let [name] = path.as_slice()
                        && called
                    {
                        self.method(name);
                    }
                }
            }
            at += 1;
        }
    }
}

impl<'ast> Visit<'ast> for Body<'_> {
    fn visit_attribute(&mut self, _: &'ast syn::Attribute) {
        // A doc comment is not code, and a `cfg` is read where it gates.
    }
    fn visit_expr_path(&mut self, i: &'ast syn::ExprPath) {
        self.path(&segments(&i.path), false);
    }
    fn visit_expr_call(&mut self, i: &'ast syn::ExprCall) {
        if !product(&i.attrs) {
            return;
        }
        match &*i.func {
            syn::Expr::Path(func) => self.path(&segments(&func.path), true),
            func => self.visit_expr(func),
        }
        for arg in &i.args {
            self.visit_expr(arg);
        }
    }
    fn visit_macro(&mut self, i: &'ast syn::Macro) {
        self.tokens(i.tokens.clone());
    }
    fn visit_lit(&mut self, i: &'ast syn::Lit) {
        self.literal(i);
    }
    fn visit_local(&mut self, i: &'ast syn::Local) {
        if product(&i.attrs) {
            visit::visit_local(self, i);
        }
    }
    fn visit_expr_block(&mut self, i: &'ast syn::ExprBlock) {
        if product(&i.attrs) {
            visit::visit_expr_block(self, i);
        }
    }
    fn visit_stmt_macro(&mut self, i: &'ast syn::StmtMacro) {
        if product(&i.attrs) {
            visit::visit_stmt_macro(self, i);
        }
    }
    fn visit_expr_method_call(&mut self, i: &'ast syn::ExprMethodCall) {
        if product(&i.attrs) {
            self.method(&i.method.to_string());
            visit::visit_expr_method_call(self, i);
        }
    }
    fn visit_arm(&mut self, i: &'ast syn::Arm) {
        if product(&i.attrs) {
            visit::visit_arm(self, i);
        }
    }
    fn visit_item(&mut self, i: &'ast syn::Item) {
        // An item inside a body (a nested fn, a const) is part of it.
        let attrs = match i {
            syn::Item::Fn(f) => &f.attrs,
            syn::Item::Const(c) => &c.attrs,
            syn::Item::Static(s) => &s.attrs,
            syn::Item::Mod(m) => &m.attrs,
            syn::Item::Impl(m) => &m.attrs,
            _ => return visit::visit_item(self, i),
        };
        if product(attrs) {
            visit::visit_item(self, i);
        }
    }
}

/// Whether a function's return type names `Path` or `PathBuf`.
fn returns_path(sig: &syn::Signature) -> bool {
    struct Names(bool);
    impl<'ast> Visit<'ast> for Names {
        fn visit_path_segment(&mut self, i: &'ast syn::PathSegment) {
            self.0 |= i.ident == "Path" || i.ident == "PathBuf";
            visit::visit_path_segment(self, i);
        }
    }
    let mut names = Names(false);
    if let syn::ReturnType::Type(_, ty) = &sig.output {
        names.visit_type(ty);
    }
    names.0
}

/// The name of the type an `impl` is for.
fn self_type(ty: &syn::Type) -> String {
    match ty {
        syn::Type::Path(p) => p
            .path
            .segments
            .last()
            .map_or_else(String::new, |s| s.ident.to_string()),
        syn::Type::Reference(r) => self_type(&r.elem),
        _ => String::new(),
    }
}

/// Every function, `const` and `static` of a file in a Windows product
/// build; every `fn`, compiled or not, counted by name for its line.
struct Items<'a> {
    imports: &'a Imports,
    known: &'a Known,
    /// The inline modules and the `impl` the visit is in.
    scope: Vec<String>,
    /// The visit is inside something the build leaves out: it only counts.
    left_out: usize,
    seen: BTreeMap<String, usize>,
    found: Vec<Item>,
}

impl Items<'_> {
    fn qualified(&self, name: &str) -> String {
        self.scope
            .iter()
            .filter(|s| !s.is_empty())
            .map(String::as_str)
            .chain([name])
            .collect::<Vec<_>>()
            .join("::")
    }

    fn function(&mut self, attrs: &[syn::Attribute], sig: &syn::Signature, block: &syn::Block) {
        let fn_name = sig.ident.to_string();
        let seen = self.seen.entry(fn_name.clone()).or_default();
        let ordinal = *seen;
        *seen += 1;
        if self.left_out > 0 || !product(attrs) {
            // Its own `fn`s are counted too.
            self.left_out += 1;
            self.visit_block(block);
            self.left_out -= 1;
            return;
        }
        let mut body = Body {
            imports: self.imports,
            known: self.known,
            names: None,
            writes: Vec::new(),
        };
        body.visit_block(block);
        // A `fn` inside it is part of it, and counted for its line.
        self.left_out += 1;
        self.visit_block(block);
        self.left_out -= 1;
        self.found.push(Item {
            name: self.qualified(&fn_name),
            fn_name,
            ordinal,
            returns_path: returns_path(sig),
            holds: false,
            names: body.names,
            writes: body.writes,
        });
    }

    fn holder(&mut self, attrs: &[syn::Attribute], ident: &syn::Ident, expr: &syn::Expr) {
        if self.left_out > 0 || !product(attrs) {
            return;
        }
        let mut body = Body {
            imports: self.imports,
            known: self.known,
            names: None,
            writes: Vec::new(),
        };
        body.visit_expr(expr);
        let name = ident.to_string();
        self.found.push(Item {
            name: self.qualified(&name),
            fn_name: name,
            ordinal: 0,
            returns_path: false,
            holds: true,
            names: body.names,
            writes: body.writes,
        });
    }

    /// `f` inside the scope `name`, left out when `attrs` say so.
    fn within(&mut self, name: String, attrs: &[syn::Attribute], f: impl FnOnce(&mut Self)) {
        let out = !product(attrs);
        self.left_out += usize::from(out);
        self.scope.push(name);
        f(self);
        self.scope.pop();
        self.left_out -= usize::from(out);
    }
}

impl<'ast> Visit<'ast> for Items<'_> {
    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.function(&i.attrs, &i.sig, &i.block);
    }
    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.function(&i.attrs, &i.sig, &i.block);
    }
    fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
        match &i.default {
            Some(block) => self.function(&i.attrs, &i.sig, block),
            // A declaration's `fn` line counts for the lines of those below.
            None => *self.seen.entry(i.sig.ident.to_string()).or_default() += 1,
        }
    }
    fn visit_item_const(&mut self, i: &'ast syn::ItemConst) {
        self.holder(&i.attrs, &i.ident, &i.expr);
    }
    fn visit_item_static(&mut self, i: &'ast syn::ItemStatic) {
        self.holder(&i.attrs, &i.ident, &i.expr);
    }
    fn visit_impl_item_const(&mut self, i: &'ast syn::ImplItemConst) {
        self.holder(&i.attrs, &i.ident, &i.expr);
    }
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        self.within(i.ident.to_string(), &i.attrs, |items| {
            visit::visit_item_mod(items, i)
        });
    }
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        self.within(self_type(&i.self_ty), &i.attrs, |items| {
            visit::visit_item_impl(items, i)
        });
    }
    fn visit_item_trait(&mut self, i: &'ast syn::ItemTrait) {
        self.within(i.ident.to_string(), &i.attrs, |items| {
            visit::visit_item_trait(items, i)
        });
    }
}

/// Every item of `files` that a Windows product build compiles: `(file,
/// item)`. A function returning a path, or a `const` or `static`, that names
/// the machine folder counts in every other file.
fn scan(files: &[(String, &syn::File)]) -> Vec<(String, Item)> {
    let files: Vec<(&String, &syn::File, Imports)> = files
        .iter()
        .filter(|(_, file)| product(&file.attrs))
        .map(|(name, file)| (name, *file, Imports::of(file)))
        .collect();
    let mut known = Known::default();
    loop {
        let found: Vec<(String, Item)> = files
            .iter()
            .flat_map(|(name, file, imports)| {
                let mut items = Items {
                    imports,
                    known: &known,
                    scope: Vec::new(),
                    left_out: 0,
                    seen: BTreeMap::new(),
                    found: Vec::new(),
                };
                items.visit_file(file);
                items.found.into_iter().map(|item| ((*name).clone(), item))
            })
            .collect();
        let next = known_of(&found);
        if next == known {
            return found;
        }
        known = next;
    }
}

/// The functions returning a path, and the `const`s and `static`s, of
/// `found` that name the machine folder.
fn known_of(found: &[(String, Item)]) -> Known {
    let mut known = Known::default();
    for (_, item) in found {
        if item.names.is_some() && item.returns_path {
            known.fns.insert(item.fn_name.clone());
        }
        if item.names.is_some() && item.holds {
            known.holds.insert(item.fn_name.clone());
        }
    }
    known
}

/// The line of the `n`-th call named `call` (its last name) in the
/// `ordinal`-th `fn name` of `text`, 1-based; the `fn`'s line when the call
/// is not found below it, and 0 when the `fn` is not.
fn line_of(text: &str, name: &str, ordinal: usize, call: &str, n: usize) -> usize {
    let lines: Vec<&str> = text.lines().collect();
    let declares = |line: &str| {
        let line = line.trim_start();
        let rest = line
            .split_once("fn ")
            .filter(|(before, _)| {
                before.split_whitespace().all(|word| {
                    word.starts_with("pub")
                        || ["const", "async", "unsafe", "extern", "\"C\"", "\"system\""]
                            .contains(&word)
                })
            })
            .map(|(_, rest)| rest);
        rest.is_some_and(|rest| {
            rest.strip_prefix(name)
                .is_some_and(|after| !after.starts_with(|c: char| c.is_alphanumeric() || c == '_'))
        })
    };
    let Some(start) = lines
        .iter()
        .enumerate()
        .filter(|(_, line)| declares(line))
        .nth(ordinal)
        .map(|(at, _)| at)
    else {
        return 0;
    };
    let short = call.rsplit("::").next().unwrap_or(call);
    let calls = |line: &str| {
        line.match_indices(short).any(|(at, _)| {
            let before = line[..at].chars().next_back();
            let after = line[at + short.len()..].chars().next();
            !before.is_some_and(|c| c.is_alphanumeric() || c == '_')
                && !after.is_some_and(|c| c.is_alphanumeric() || c == '_')
        })
    };
    lines[start..]
        .iter()
        .enumerate()
        .skip(1)
        .filter(|(_, line)| calls(line))
        .nth(n)
        .map_or(start + 1, |(at, _)| start + at + 1)
}

/// What `rows` leave unmatched in `found` (`(file, item)`, with each file's
/// text in `texts`): one line each.
fn unmatched(
    found: &[(String, Item)],
    rows: &[Row],
    texts: &BTreeMap<String, String>,
) -> Vec<String> {
    // The functions of one name in one file count together.
    let mut items: BTreeMap<(&str, &str), Vec<&Item>> = BTreeMap::new();
    for (file, item) in found {
        items
            .entry((file.as_str(), item.name.as_str()))
            .or_default()
            .push(item);
    }
    let mut lines = Vec::new();
    for ((file, name), same) in &items {
        let row = rows.iter().find(|(f, n, _, _)| f == file && n == name);
        if *file == HELD || (row.is_none() && !same.iter().any(|item| item.names.is_some())) {
            continue;
        }
        let mut left: BTreeMap<&str, usize> = BTreeMap::new();
        for call in row.map_or(&[][..], |(_, _, calls, _)| *calls) {
            *left.entry(call).or_default() += 1;
        }
        for item in same {
            let mut nth: BTreeMap<&str, usize> = BTreeMap::new();
            for (write, written) in &item.writes {
                let n = nth.entry(written.as_str()).or_default();
                let at = *n;
                *n += 1;
                match left.get_mut(write.as_str()) {
                    Some(count) if *count > 0 => *count -= 1,
                    _ => {
                        let text = texts.get(*file).map_or("", String::as_str);
                        let line = line_of(text, &item.fn_name, item.ordinal, written, at);
                        let by = item.names.as_deref().map_or_else(
                            || "its row watches it".to_owned(),
                            |source| format!("it names {source}"),
                        );
                        lines.push(format!(
                            "{file}:{line}: {write} in {name}, which acts on the machine folder \
                             ({by}): \
                             write through machine_tree::HeldPath (machine_owned, write_file, \
                             rename_file, remove_file), or, where it stays by path (the kill \
                             switch's branch, a file that is not the machine's, D5, D11), give \
                             it a row in BY_PATH with its reason"
                        ));
                    }
                }
            }
        }
        for (call, count) in left {
            if count > 0 {
                lines.push(format!(
                    "{file}: {name}: its row names {count} {call} it no longer makes: take it \
                     out of the row"
                ));
            }
        }
    }
    let mut seen = BTreeSet::new();
    for (file, name, _, why) in rows {
        if !seen.insert((*file, *name)) {
            lines.push(format!("a second row for {file}: {name}: keep one"));
        }
        if *file == HELD {
            lines.push(format!(
                "a row for {file}: {name}: the helper writes by handle and needs none"
            ));
        }
        let (Why::Switch(text) | Why::NotTheMachines(text) | Why::D5(text) | Why::D11(text)) = why;
        if text.trim().is_empty() {
            lines.push(format!("a row with no reason: {file}: {name}"));
        }
        if !items.contains_key(&(*file, *name)) {
            lines.push(format!("a stale row: {file}: {name} is not there"));
        }
    }
    lines
}

/// Whether the gate knows the writes by path of the module `module` by
/// their names: `fs` ([`FS_WRITES`], `std`'s and `tokio`'s) and each module
/// of [`TYPE_WRITES`] (`tempfile`, tracing-appender's `rolling`). A glob
/// import of one hides those names from it.
fn hides_writes(module: &str) -> bool {
    module == "fs"
        || TYPE_WRITES
            .iter()
            .any(|(of, _)| *of == module && of.starts_with(char::is_lowercase))
}

/// The glob imports of one file (`use m::*`), in order: the path each names
/// as written, and whether a Windows product build compiles it. A `use` in a
/// macro's arguments counts too.
#[derive(Default)]
struct Globs {
    left_out: usize,
    found: Vec<(Vec<String>, bool)>,
}

impl Globs {
    /// `f` inside something with `attrs`, left out when they say so.
    fn within(&mut self, attrs: &[syn::Attribute], f: impl FnOnce(&mut Self)) {
        let out = usize::from(!product(attrs));
        self.left_out += out;
        f(self);
        self.left_out -= out;
    }

    fn tree(&mut self, tree: &syn::UseTree, prefix: &mut Vec<String>) {
        match tree {
            syn::UseTree::Path(p) => {
                prefix.push(p.ident.to_string());
                self.tree(&p.tree, prefix);
                prefix.pop();
            }
            syn::UseTree::Group(g) => g.items.iter().for_each(|t| self.tree(t, prefix)),
            syn::UseTree::Glob(_) => self.found.push((prefix.clone(), self.left_out == 0)),
            syn::UseTree::Name(_) | syn::UseTree::Rename(_) => {}
        }
    }

    /// The `use` items written in a macro's arguments.
    fn tokens(&mut self, tokens: TokenStream) {
        let trees: Vec<TokenTree> = tokens.into_iter().collect();
        let mut at = 0;
        while at < trees.len() {
            if let TokenTree::Group(group) = &trees[at] {
                self.tokens(group.stream());
            } else if matches!(&trees[at], TokenTree::Ident(word) if word == "use")
                && let Some(end) = trees[at..]
                    .iter()
                    .position(|t| matches!(t, TokenTree::Punct(p) if p.as_char() == ';'))
                && let Ok(item) =
                    syn::parse2::<syn::ItemUse>(trees[at..=at + end].iter().cloned().collect())
            {
                self.tree(&item.tree, &mut Vec::new());
                at += end;
            }
            at += 1;
        }
    }
}

impl<'ast> Visit<'ast> for Globs {
    fn visit_item_use(&mut self, i: &'ast syn::ItemUse) {
        self.within(&i.attrs, |globs| globs.tree(&i.tree, &mut Vec::new()));
    }
    fn visit_macro(&mut self, i: &'ast syn::Macro) {
        self.tokens(i.tokens.clone());
    }
    fn visit_item_mod(&mut self, i: &'ast syn::ItemMod) {
        self.within(&i.attrs, |globs| visit::visit_item_mod(globs, i));
    }
    fn visit_item_fn(&mut self, i: &'ast syn::ItemFn) {
        self.within(&i.attrs, |globs| visit::visit_item_fn(globs, i));
    }
    fn visit_impl_item_fn(&mut self, i: &'ast syn::ImplItemFn) {
        self.within(&i.attrs, |globs| visit::visit_impl_item_fn(globs, i));
    }
    fn visit_trait_item_fn(&mut self, i: &'ast syn::TraitItemFn) {
        self.within(&i.attrs, |globs| visit::visit_trait_item_fn(globs, i));
    }
    fn visit_item_impl(&mut self, i: &'ast syn::ItemImpl) {
        self.within(&i.attrs, |globs| visit::visit_item_impl(globs, i));
    }
    fn visit_item_trait(&mut self, i: &'ast syn::ItemTrait) {
        self.within(&i.attrs, |globs| visit::visit_item_trait(globs, i));
    }
    fn visit_item_macro(&mut self, i: &'ast syn::ItemMacro) {
        self.within(&i.attrs, |globs| visit::visit_item_macro(globs, i));
    }
    fn visit_stmt_macro(&mut self, i: &'ast syn::StmtMacro) {
        self.within(&i.attrs, |globs| visit::visit_stmt_macro(globs, i));
    }
}

/// The lines of the glob imports of `module` (its last name as written:
/// `fs` for `std::fs::*`, `std::{fs::*}` and `std::fs::{self, *}`) in
/// `text`, in order: the line of each one's `*`, outside a `//` comment. Read
/// from the text, as [`line_of`] reads a call's.
fn glob_lines(text: &str, module: &str) -> Vec<usize> {
    // The code, each character with its line; a `//` comment left out, and
    // the end of each line a space.
    let code: Vec<(usize, char)> = text
        .lines()
        .enumerate()
        .flat_map(|(at, line)| {
            let line = line.split_once("//").map_or(line, |(code, _)| code);
            line.chars().chain([' ']).map(move |c| (at + 1, c))
        })
        .collect();
    let char_at = |i: usize| code[i].1;
    let word = |c: char| c.is_alphanumeric() || c == '_';
    // The last character before `i`, and the first after it, that is not
    // white space.
    let before = |i: usize| (0..i).rev().find(|&j| !char_at(j).is_whitespace());
    let after = |i: usize| (i + 1..code.len()).find(|&j| !char_at(j).is_whitespace());
    // The name before the `::` whose second `:` is at `i`.
    let named = |i: usize| -> Option<String> {
        if i == 0 || char_at(i) != ':' || char_at(i - 1) != ':' {
            return None;
        }
        let end = before(i - 1).filter(|&j| word(char_at(j)))?;
        let start = (0..=end).rev().take_while(|&j| word(char_at(j))).last()?;
        Some(code[start..=end].iter().map(|&(_, c)| c).collect())
    };
    let mut lines = Vec::new();
    for (i, &(line, c)) in code.iter().enumerate() {
        if c != '*' || !after(i).is_some_and(|j| matches!(char_at(j), ';' | ',' | '}')) {
            continue;
        }
        let Some(last) = before(i) else {
            continue;
        };
        let name = match char_at(last) {
            // `m::*`.
            ':' => named(last),
            // A `*` in a group: the group's `m::{`.
            '{' | ',' => {
                let mut depth = 0usize;
                let mut open = None;
                for j in (0..=last).rev() {
                    match char_at(j) {
                        '}' => depth += 1,
                        '{' if depth == 0 => {
                            open = Some(j);
                            break;
                        }
                        '{' => depth -= 1,
                        ';' => break,
                        _ => {}
                    }
                }
                open.and_then(before).and_then(named)
            }
            _ => None,
        };
        if name.as_deref() == Some(module) {
            lines.push(line);
        }
    }
    lines
}

/// Each glob import, in a Windows product build, of a module whose writes by
/// path the gate knows by their names ([`hides_writes`]): it hides those
/// names, so a write made through it is not seen, and it is a finding of its
/// own, with its file and line. The helper's own file is not checked.
fn globbed(files: &[(String, &syn::File)], texts: &BTreeMap<String, String>) -> Vec<String> {
    let mut lines = Vec::new();
    for (file, parsed) in files {
        if file == HELD || !product(&parsed.attrs) {
            continue;
        }
        let imports = Imports::of(parsed);
        let mut globs = Globs::default();
        globs.visit_file(parsed);
        let text = texts.get(file).map_or("", String::as_str);
        // The n-th glob of a name as written is that name's n-th `*` in the
        // text.
        let mut nth: BTreeMap<String, usize> = BTreeMap::new();
        for (path, compiled) in globs.found {
            let written = path.last().cloned().unwrap_or_default();
            let n = nth.entry(written.clone()).or_default();
            let at = *n;
            *n += 1;
            let module = imports.resolved(&path).last().cloned().unwrap_or_default();
            if compiled && hides_writes(&module) {
                let line = glob_lines(text, &written).get(at).copied().unwrap_or(0);
                lines.push(format!(
                    "{file}:{line}: use {}::* imports {module}'s writes by path without their \
                     names, and the gate finds a write by its name: import the names",
                    path.join("::")
                ));
            }
        }
    }
    lines
}

/// The line the gate prints on every run: its rows, counted by reason.
fn summary(rows: &[Row]) -> String {
    let mut kinds: BTreeMap<&str, usize> = BTreeMap::new();
    for (_, _, _, why) in rows {
        *kinds.entry(why.kind()).or_default() += 1;
    }
    let counted: Vec<String> = kinds
        .iter()
        .map(|(kind, n)| format!("{kind} {n}"))
        .collect();
    format!(
        "machine folder gate: {} rows ({})",
        rows.len(),
        counted.join(", ")
    )
}

#[test]
fn no_write_in_the_machine_folder_goes_by_path() {
    let root = repo_root();
    let graph = Graph::read_from(&root, ROOTS);
    let mut sources = Sources::default();
    let files = files_of(&mut sources, &root, &graph, Build::Windows, ROOTS);
    for reached in [
        "crates/agent-core/src/config.rs",
        HELD,
        "agents/roomlerd/src/supervision.rs",
        "agents/roomler-setup/src/machine_write.rs",
    ] {
        assert!(
            files.iter().any(|(f, _)| f == reached),
            "the scan reaches {reached}"
        );
    }
    let texts: BTreeMap<String, String> = files
        .iter()
        .map(|(name, _)| {
            let text = std::fs::read_to_string(Path::new(&root).join(name))
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            (name.clone(), text)
        })
        .collect();
    let found = scan(&files);
    // Written to the stream itself: the harness keeps back what a passing
    // test prints with `println!`, and this line belongs in every log.
    {
        use std::io::Write as _;
        let _ = writeln!(std::io::stderr(), "{}", summary(BY_PATH));
    }
    let mut lines = unmatched(&found, BY_PATH, &texts);
    lines.extend(globbed(&files, &texts));
    assert!(
        lines.is_empty(),
        "a write by path in the machine folder (FR-145 D8): SYSTEM and an elevated process \
         write there through machine_tree::HeldPath alone. A write that stays by path has a \
         row in BY_PATH naming its file, its function and its calls, with why:\n{}",
        lines.join("\n")
    );
}

/// The gate on one made-up file, `m.rs` (or `file`), with `rows`.
fn gate_on(file: &str, source: &str, rows: &[Row]) -> Vec<String> {
    let parsed = syn::parse_file(source).unwrap_or_else(|e| panic!("{source}: {e}"));
    let files = [(file.to_owned(), &parsed)];
    let found = scan(&files);
    let texts = BTreeMap::from([(file.to_owned(), source.to_owned())]);
    let mut lines = unmatched(&found, rows, &texts);
    lines.extend(globbed(&files, &texts));
    lines
}

/// Each kind of write by path in an item that acts on the machine folder is
/// flagged, with its file and line; what is not one is not.
#[test]
fn the_gate_sees_each_write_by_path_in_the_machine_folder() {
    let mut missed = Vec::new();
    // (source, the line flagged, the write, the item)
    for (source, line, write, item) in [
        (
            "fn f() {\n    std::fs::write(machine_global_dir().join(\"x\"), b\"\");\n}\n",
            2,
            "fs::write",
            "f",
        ),
        (
            "use std::fs::create_dir_all;\nfn f() {\n    let _ = 1;\n    create_dir_all(crate::appdirs::machine_program_data().join(\"roomler\"));\n}\n",
            4,
            "fs::create_dir_all",
            "f",
        ),
        (
            "use std::fs::rename as mv;\nfn f(a: &Path) {\n    let d = machine_global_dir();\n    mv(a, d.join(\"b\"));\n}\n",
            4,
            "fs::rename",
            "f",
        ),
        (
            "use std::fs as f;\nfn g() {\n    f::remove_file(service_log_dir().join(\"x\"));\n}\n",
            3,
            "fs::remove_file",
            "g",
        ),
        (
            "fn f() {\n    let p = machine_global_config_path();\n    std::fs::OpenOptions::new().append(true).open(p);\n}\n",
            3,
            "OpenOptions::new",
            "f",
        ),
        (
            "fn f() {\n    let p = machine_global_config_path();\n    File::create(p);\n}\n",
            3,
            "File::create",
            "f",
        ),
        (
            "unsafe fn f() {\n    let d = resolve_machine_global(&b);\n    MoveFileExW(a, b, 0);\n}\n",
            3,
            "MoveFileExW",
            "f",
        ),
        (
            "use windows_sys::Win32::Storage::FileSystem::DeleteFileW as del;\nfn f() {\n    let d = machine_global_dir();\n    unsafe { del(w.as_ptr()) };\n}\n",
            4,
            "DeleteFileW",
            "f",
        ),
        (
            "fn f() {\n    let t = MachineTree::here();\n    create_fresh(&t.folder().join(\"x\"));\n}\n",
            3,
            "create_fresh",
            "f",
        ),
        (
            "fn f() {\n    let d = unattended_default();\n    tokio::fs::create_dir(d).await;\n}\n",
            3,
            "fs::create_dir",
            "f",
        ),
        // The folder this process logs in, called and passed as a value, and
        // a rolling log opened in a folder below the machine's.
        (
            "fn f() {\n    if let Some(d) = crate::logging::log_dir() {\n        std::fs::write(d.join(\"x\"), b\"\");\n    }\n}\n",
            3,
            "fs::write",
            "f",
        ),
        (
            "fn f() {\n    let d = None.or_else(logging::log_dir);\n    std::fs::remove_file(d.unwrap());\n}\n",
            3,
            "fs::remove_file",
            "f",
        ),
        (
            "fn f() {\n    let d = service_log_dir();\n    RollingFileAppender::builder().build(d);\n}\n",
            3,
            "RollingFileAppender::builder",
            "f",
        ),
        // In a macro's arguments, in a closure, and passed as a value.
        (
            "fn f() {\n    let d = machine_global_dir();\n    tracing::warn!(\"{:?}\", std::fs::remove_dir_all(d.join(\"x\")));\n}\n",
            3,
            "fs::remove_dir_all",
            "f",
        ),
        (
            "fn f() {\n    let go = || std::fs::copy(machine_global_dir().join(\"a\"), \"b\");\n}\n",
            2,
            "fs::copy",
            "f",
        ),
        (
            "fn f() {\n    [machine_global_dir()].iter().try_for_each(std::fs::create_dir_all);\n}\n",
            2,
            "fs::create_dir_all",
            "f",
        ),
        // A function that returns a path and names the machine folder, and a
        // `static` that holds one, name it in the item that uses them.
        (
            "fn crashes() -> PathBuf {\n    machine_global_dir().join(\"crashes\")\n}\nfn f() {\n    std::fs::create_dir_all(crashes());\n}\n",
            5,
            "fs::create_dir_all",
            "f",
        ),
        (
            "static LOGS: LazyLock<PathBuf> = LazyLock::new(|| service_log_dir());\nfn f() {\n    std::fs::remove_dir_all(&*LOGS);\n}\n",
            3,
            "fs::remove_dir_all",
            "f",
        ),
        // A segment named by hand, below %ProgramData%.
        (
            "fn f() {\n    std::fs::write(r\"C:\\ProgramData\\roomler\\roomler\\x\", b\"\");\n}\n",
            2,
            "fs::write",
            "f",
        ),
        (
            "fn f() {\n    let d = format!(\"{}\\\\roomler\", \"%PROGRAMDATA%\");\n    std::fs::create_dir_all(d);\n}\n",
            3,
            "fs::create_dir_all",
            "f",
        ),
        // In an impl, an inline module, a Windows build's item, and the
        // second `fn` of one name.
        (
            "impl T {\n    fn g(&self) {\n        std::fs::write(machine_global_dir(), b\"\");\n    }\n}\n",
            3,
            "fs::write",
            "T::g",
        ),
        (
            "mod m {\n    fn g() {\n        std::fs::File::create_new(machine_global_dir());\n    }\n}\n",
            3,
            "File::create_new",
            "m::g",
        ),
        (
            "#[cfg(windows)]\nfn f() {\n    std::fs::write(machine_global_dir(), b\"\");\n}\n",
            3,
            "fs::write",
            "f",
        ),
        (
            "mod a {\n    fn w() {}\n}\nmod b {\n    fn w() {\n        std::fs::write(machine_global_dir(), b\"\");\n    }\n}\n",
            6,
            "fs::write",
            "b::w",
        ),
        // `std::fs::DirBuilder`, made and used in one chain, and its
        // `create` called by its type.
        (
            "fn f() {\n    let d = machine_global_dir();\n    std::fs::DirBuilder::new().recursive(true).create(d);\n}\n",
            3,
            "DirBuilder::new",
            "f",
        ),
        (
            "use std::fs::DirBuilder;\nfn f(b: &DirBuilder) {\n    let d = machine_global_dir();\n    DirBuilder::create(b, d);\n}\n",
            4,
            "DirBuilder::create",
            "f",
        ),
        // `tempfile`'s: its `Builder`'s calls in a chain, on a variable and
        // by its type; a `NamedTempFile` or a `TempPath` persisted, by a
        // method and by its type; one made in a folder with a prefix or a
        // suffix; a function of it imported by name; a spooled one; a method
        // in a macro's arguments.
        (
            "fn f() {\n    let d = machine_global_dir();\n    tempfile::Builder::new().prefix(\"x\").tempdir_in(d);\n}\n",
            3,
            ".tempdir_in",
            "f",
        ),
        (
            "fn f() {\n    let b = tempfile::Builder::new();\n    b.tempfile_in(service_log_dir());\n}\n",
            3,
            ".tempfile_in",
            "f",
        ),
        (
            "fn f(b: &Builder) {\n    let d = machine_global_dir();\n    b.make_in(d, |p| File::open(p));\n}\n",
            3,
            ".make_in",
            "f",
        ),
        (
            "fn f(b: &tempfile::Builder) {\n    tempfile::Builder::tempdir_in(b, machine_global_dir());\n}\n",
            2,
            "Builder::tempdir_in",
            "f",
        ),
        (
            "fn f(t: NamedTempFile) {\n    t.persist(machine_global_dir().join(\"x\"));\n}\n",
            2,
            ".persist",
            "f",
        ),
        (
            "fn f(t: TempPath) {\n    t.persist_noclobber(machine_global_dir().join(\"x\"));\n}\n",
            2,
            ".persist_noclobber",
            "f",
        ),
        (
            "fn f(t: NamedTempFile) {\n    tempfile::NamedTempFile::persist(t, machine_global_dir());\n}\n",
            2,
            "NamedTempFile::persist",
            "f",
        ),
        (
            "fn f(t: TempPath) {\n    TempPath::persist_noclobber(t, machine_global_dir());\n}\n",
            2,
            "TempPath::persist_noclobber",
            "f",
        ),
        (
            "fn f() {\n    tempfile::NamedTempFile::with_prefix_in(\"x\", machine_global_dir());\n}\n",
            2,
            "NamedTempFile::with_prefix_in",
            "f",
        ),
        (
            "fn f() {\n    TempDir::with_suffix_in(\"x\", machine_global_dir());\n}\n",
            2,
            "TempDir::with_suffix_in",
            "f",
        ),
        (
            "use tempfile::tempfile_in;\nfn f() {\n    tempfile_in(machine_global_dir());\n}\n",
            3,
            "tempfile::tempfile_in",
            "f",
        ),
        (
            "fn f() {\n    tempfile::spooled_tempfile_in(1024, machine_global_dir());\n}\n",
            2,
            "tempfile::spooled_tempfile_in",
            "f",
        ),
        (
            "fn f() {\n    SpooledTempFile::new_in(1024, service_log_dir());\n}\n",
            2,
            "SpooledTempFile::new_in",
            "f",
        ),
        (
            "fn f(t: NamedTempFile) {\n    let d = machine_global_dir();\n    tracing::warn!(\"{:?}\", t.persist(d));\n}\n",
            3,
            ".persist",
            "f",
        ),
        // A `cfg` the gate cannot read is taken as compiled: on the item, and
        // inside one that a Windows build compiles.
        (
            "#[cfg(any(1))]\nfn f() {\n    std::fs::write(machine_global_dir(), b\"\");\n}\n",
            3,
            "fs::write",
            "f",
        ),
        (
            "fn f() {\n    let d = machine_global_dir();\n    #[cfg(all(windows, any(1)))]\n    std::fs::write(d, b\"\");\n}\n",
            4,
            "fs::write",
            "f",
        ),
    ] {
        let want = format!("m.rs:{line}: {write} in {item}, which acts on the machine folder");
        let lines = gate_on("m.rs", source, &[]);
        if lines.len() != 1 || !lines[0].starts_with(&want) {
            missed.push(format!("{want}\n  got {lines:?}\n  in {source}"));
        }
    }
    for source in [
        // Left out of a Windows product build.
        "#[cfg(test)]\nmod tests {\n    fn f() {\n        std::fs::write(machine_global_dir(), b\"\");\n    }\n}\n",
        "#[cfg(unix)]\nfn f() {\n    std::fs::write(machine_global_dir(), b\"\");\n}\n",
        "#[cfg(any(test, feature = \"test-fixtures\"))]\nfn f() {\n    std::fs::write(machine_global_dir(), b\"\");\n}\n",
        "fn f() {\n    #[cfg(not(windows))]\n    std::fs::write(machine_global_dir(), b\"\");\n}\n",
        // An empty `any()`, which holds on no build.
        "#[cfg(any())]\nfn f() {\n    std::fs::write(machine_global_dir(), b\"\");\n}\n",
        // A read, a method, a function that is not a write.
        "fn f() {\n    std::fs::read(machine_global_dir());\n}\n",
        "fn f() {\n    let d = machine_global_dir();\n    x.write(d);\n}\n",
        "fn f() {\n    write(machine_global_dir());\n}\n",
        "use std::io::Write;\nfn f() {\n    let d = machine_global_dir();\n    w.write_all(b\"\");\n}\n",
        // A write in an item that does not name the machine folder, a
        // variable named like a source, and a literal that names no path
        // below %ProgramData%.
        "fn f(p: &Path) {\n    std::fs::write(p, b\"\");\n}\n",
        "fn f(log_dir: &Path) {\n    std::fs::write(log_dir.join(\"x\"), b\"\");\n}\n",
        "fn f() {\n    std::fs::write(\"ProgramDataBackup\", b\"\");\n}\n",
        // A doc comment is not code.
        "/// Writes machine_global_dir() by std::fs::write.\nfn f() {\n    std::fs::write(p, b\"\");\n}\n",
    ] {
        let lines = gate_on("m.rs", source, &[]);
        if !lines.is_empty() {
            missed.push(format!("flagged: {lines:?}\n  in {source}"));
        }
    }
    // The helper's own writes are by handle: its file is not checked.
    let held = "fn f() {\n    std::fs::write(machine_global_dir(), b\"\");\n}\n";
    if !gate_on(HELD, held, &[]).is_empty() {
        missed.push(format!("{HELD} is checked"));
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}

/// A row holds exactly the writes it names: a listed write passes; a second
/// write of one call, a write of another call, a write in a function a row
/// watches, a row that names a write no longer made, a stale row and a
/// second row each fail.
#[test]
fn a_row_holds_exactly_its_writes() {
    const SWITCH: Why = Why::Switch("with the switch at 0");
    let one = "fn f() {\n    let d = machine_global_dir();\n    std::fs::write(d, b\"\");\n}\n";
    let two = "fn f() {\n    let d = machine_global_dir();\n    std::fs::write(d, b\"\");\n    std::fs::write(d, b\"\");\n}\n";
    let other = "fn f() {\n    let d = machine_global_dir();\n    std::fs::write(d, b\"\");\n    std::fs::rename(d, d);\n}\n";
    let row: &[Row] = &[("m.rs", "f", &["fs::write"], SWITCH)];
    assert_eq!(gate_on("m.rs", one, row), Vec::<String>::new());
    let lines = gate_on("m.rs", two, row);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("m.rs:4: fs::write in f,"), "{lines:?}");
    let lines = gate_on("m.rs", other, row);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("m.rs:4: fs::rename in f,"),
        "{lines:?}"
    );
    // A function a row watches is checked though it names no source: its
    // callers hand it the machine folder.
    let handed = "fn handed(p: &Path) {\n    std::fs::write(p, b\"\");\n}\n";
    let watched: &[Row] = &[("m.rs", "handed", &[], SWITCH)];
    let lines = gate_on("m.rs", handed, watched);
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(
        lines[0].starts_with("m.rs:2: fs::write in handed,"),
        "{lines:?}"
    );
    // A row that names a write no longer made, a function no longer there,
    // a second row for one function, and a row with no reason.
    let more: &[Row] = &[("m.rs", "f", &["fs::write", "fs::rename"], SWITCH)];
    assert_eq!(
        gate_on("m.rs", one, more),
        ["m.rs: f: its row names 1 fs::rename it no longer makes: take it out of the row"]
    );
    let stale: &[Row] = &[
        ("m.rs", "f", &["fs::write"], SWITCH),
        ("m.rs", "gone", &["fs::write"], SWITCH),
    ];
    assert_eq!(
        gate_on("m.rs", one, stale),
        ["a stale row: m.rs: gone is not there"]
    );
    let twice: &[Row] = &[
        ("m.rs", "f", &["fs::write"], SWITCH),
        ("m.rs", "f", &["fs::write"], SWITCH),
    ];
    assert_eq!(
        gate_on("m.rs", one, twice),
        ["a second row for m.rs: f: keep one"]
    );
    let silent: &[Row] = &[("m.rs", "f", &["fs::write"], Why::D11(" "))];
    assert_eq!(
        gate_on("m.rs", one, silent),
        ["a row with no reason: m.rs: f"]
    );
    // No wildcard: a row names one function, and no other matches it.
    let wildcard: &[Row] = &[("m.rs", "*", &["fs::write"], SWITCH)];
    let lines = gate_on("m.rs", one, wildcard);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert!(lines[0].starts_with("m.rs:3: fs::write in f,"), "{lines:?}");
    assert_eq!(lines[1], "a stale row: m.rs: * is not there");
    // The line every run prints.
    let rows: &[Row] = &[
        ("m.rs", "f", &["fs::write"], SWITCH),
        ("m.rs", "g", &["fs::write"], Why::D11("the recorder's")),
    ];
    assert_eq!(
        summary(rows),
        "machine folder gate: 2 rows (D11 1, the kill switch's branch 1)"
    );
}

/// A glob import of a module whose writes by path the gate knows by their
/// names (`fs`, `tempfile`, tracing-appender's `rolling`) hides those names
/// from it, so in a Windows product build each one is a finding of its own,
/// with its file and line, in every form: at the top, in braces, across
/// lines, in a body or an inline module, `pub`, renamed, and in a macro's
/// arguments. A glob of another module, one the build leaves out, and one in
/// the helper's own file are not.
#[test]
fn a_glob_import_of_a_module_the_gate_reads_writes_from_is_a_finding() {
    let mut missed = Vec::new();
    // (source, the line flagged, the path as written)
    for (source, line, path) in [
        (
            "use std::fs::*;\nfn f() {\n    write(machine_global_dir(), b\"\");\n}\n",
            1,
            "std::fs",
        ),
        ("use tokio::fs::*;\n", 1, "tokio::fs"),
        (
            "use tempfile::*;\nfn f() {\n    tempfile_in(machine_global_dir());\n}\n",
            1,
            "tempfile",
        ),
        ("use ::tempfile::*;\n", 1, "tempfile"),
        (
            "use tracing_appender::rolling::*;\n",
            1,
            "tracing_appender::rolling",
        ),
        ("pub(crate) use std::fs::*;\n", 1, "std::fs"),
        ("use std::{fs::*, io};\n", 1, "std::fs"),
        ("use std::fs::{self, *};\n", 1, "std::fs"),
        ("use tempfile::{*};\n", 1, "tempfile"),
        (
            "use std::{\n    io,\n    fs::{\n        self,\n        *,\n    },\n};\n",
            5,
            "std::fs",
        ),
        (
            "fn f() {\n    use std::fs::*;\n    write(machine_global_dir(), b\"\");\n}\n",
            2,
            "std::fs",
        ),
        ("mod m {\n    use tempfile::*;\n}\n", 2, "tempfile"),
        ("use std::fs as f;\nuse f::*;\n", 2, "f"),
        ("extern crate tempfile as t;\nuse t::*;\n", 2, "t"),
        ("m! {\n    use std::fs::*;\n}\n", 2, "std::fs"),
        (
            "#[cfg(test)]\nuse std::fs::*;\nuse std::fs::*;\n",
            3,
            "std::fs",
        ),
    ] {
        let want = format!("m.rs:{line}: use {path}::* ");
        let lines = gate_on("m.rs", source, &[]);
        if lines.len() != 1
            || !lines[0].starts_with(&want)
            || !lines[0].ends_with("import the names")
        {
            missed.push(format!("{want}\n  got {lines:?}\n  in {source}"));
        }
    }
    for source in [
        // A glob of a module whose writes the gate does not know by name
        // alone: `std` itself (`fs::write` still names its module), another
        // module, and the Win32 calls, known by their own names.
        "use std::*;\n",
        "use std::io::*;\n",
        "use super::*;\n",
        "use windows_sys::Win32::Storage::FileSystem::*;\n",
        // Left out of a Windows product build.
        "#[cfg(test)]\nmod tests {\n    use std::fs::*;\n}\n",
        "#[cfg(unix)]\nuse std::fs::*;\n",
        "#[cfg(test)]\nfn f() {\n    use tempfile::*;\n}\n",
        // Names, and a comment.
        "use std::fs::{self, write};\n",
        "// use std::fs::*;\n",
    ] {
        let lines = gate_on("m.rs", source, &[]);
        if !lines.is_empty() {
            missed.push(format!("flagged: {lines:?}\n  in {source}"));
        }
    }
    if !gate_on(HELD, "use std::fs::*;\n", &[]).is_empty() {
        missed.push(format!("{HELD} is checked"));
    }
    assert!(missed.is_empty(), "{}", missed.join("\n"));
}
