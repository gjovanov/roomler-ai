// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-85 — where a recording goes.
//!
//! **The default folder**, per user: Windows `Videos\Roomler` *only if* that
//! folder is local, not inside a cloud-sync root, and survives a real
//! create + write + delete probe — Defender's Controlled Folder Access lets
//! `metadata()` succeed and then blocks the write, and OneDrive's Known Folder
//! Move would upload gigabytes of screen recordings by default. Otherwise
//! `%USERPROFILE%\Roomler Recordings`. macOS `~/Movies/Roomler`; Linux the XDG
//! videos dir + `Roomler`. The reason for a fallback is carried to the UI.
//!
//! **The override** (`record_dir`) is validated by [`validate_record_dir`]: an
//! absolute local path, no `~`, no UNC or `\\?\` device path, no `..`, and no
//! symlink or junction in the part of the path a user controls.
//!
//! **The write rule.** The recorder writes into a folder only as that folder's
//! user (the identity rule — it runs as the console user at normal integrity),
//! staging in `<dir>/.roomler-partial/` and renaming on finish. When the folder
//! refuses the write (CFA, a folder policy, the Linux user unit's sandbox) it
//! falls back — the default folder, then `~/Roomler Recordings`, then its own
//! data dir — and the Recordings view says why.
//!
//! FR-85 P2c — the Linux user unit (`roomler.service`) runs the daemon with
//! `ProtectHome=read-only`; it lists `~/Videos` as writable, so the default
//! folder works there, and a folder anywhere else is named as the sandbox's
//! ([`sandboxed`]). Moving a finished file from the data dir into the chosen
//! folder as the person (roomler-desktop) was weighed and deferred: built only
//! if people ask for it (the operator, 2026-09-26).

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// The `record_dir` rules are shared with the config surface and
/// roomler-desktop, so they live in `roomler-node-core`.
pub use roomler_node_core::recording_dir::{link_component, validate_record_dir};

/// The folder recordings go to, and why it is that one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderChoice {
    pub dir: PathBuf,
    /// Why the preferred folder was not used, for the UI. `None` = it was.
    pub reason: Option<String>,
}

/// Name of the in-folder staging directory.
pub const PARTIAL_DIR: &str = ".roomler-partial";
/// Suffix of a recording still being written.
pub const PARTIAL_SUFFIX: &str = ".partial";

/// The recorder's own data dir (`…/recordings`), used when the destination
/// folder refuses the write. Local, never roaming: a roaming profile would
/// sync gigabytes at logoff.
pub fn data_dir() -> Option<PathBuf> {
    roomler_node_core::appdirs::project_dirs().map(|p| p.data_local_dir().join("recordings"))
}

/// FR-85 P1f — where an UNATTENDED recording goes (a service with nobody
/// signed in): the daemon's own folder, never a person's. The machine-global
/// tree on Windows (`%PROGRAMDATA%`, where the service's config lives too),
/// the daemon's own data dir elsewhere.
pub fn unattended_default() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        Some(roomler_node_core::appdirs::machine_global_dir().join("recordings"))
    }
    #[cfg(not(windows))]
    {
        data_dir()
    }
}

/// Create `dir` if it is missing and lock it to the service side: a
/// protected DACL of SYSTEM and Administrators on Windows (`%PROGRAMDATA%`
/// would otherwise hand Users read), the daemon's own account alone (0700)
/// elsewhere. Applied at every use, so a folder someone loosened is
/// tightened again before a recording goes in. A link anywhere on the path
/// is refused, never followed: a service writing through a link someone
/// planted is the primitive the identity rule exists to prevent.
///
/// FR-145 P3b — the default folder in the machine folder on Windows is made
/// and sealed by handle ([`prepare_unattended_in`]).
pub fn prepare_unattended(dir: &Path) -> Result<()> {
    prepare_unattended_in(machine_base_of(dir).as_deref(), dir)
}

/// [`prepare_unattended`] for `dir` in the machine folder below `machine`
/// (the machine's `%PROGRAMDATA%`, or a test's stand-in), or, with `None`,
/// anywhere else.
///
/// FR-145 P3b — with `machine` on Windows, `dir` is held at the end of a walk
/// from `machine` (`machine_tree::HeldPath::machine_owned`): never through a
/// link; made sealed to SYSTEM and Administrators when it is not there;
/// sealed again in place, on the folder alone, when SYSTEM or Administrators
/// own it; moved aside whole as `recordings.moved-<unix>`, and made again,
/// when it is a link, not a folder, or owned by another account. Nothing is
/// made, sealed or moved when the parent or the machine folder is owned by an
/// account that is not an administrator: an unattended recording is not
/// written there. What the folder holds is the recorder's. With
/// `ROOMLERD_MACHINE_TREE_HELD=0`, by path, as before.
pub fn prepare_unattended_in(machine: Option<&Path>, dir: &Path) -> Result<()> {
    #[cfg(windows)]
    if let Some(base) = machine
        && roomler_node_core::machine_tree::held_switch_on("unattended recordings")
    {
        use roomler_node_core::machine_tree::{HeldPath, Seal};
        return HeldPath::machine_owned(base, dir, Seal::Private)
            .map(drop)
            .map_err(|r| anyhow::anyhow!("{r}: an unattended recording is not written there"));
    }
    #[cfg(not(windows))]
    let _ = machine;
    if let Some(link) = link_component(dir) {
        anyhow::bail!(
            "{} is a symbolic link or junction: an unattended recording is never written through one",
            link.display()
        );
    }
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    let meta = std::fs::symlink_metadata(dir).with_context(|| format!("{}", dir.display()))?;
    if !meta.file_type().is_dir() {
        anyhow::bail!("{} is not a plain folder", dir.display());
    }
    #[cfg(windows)]
    super::launch::win::lock_to_service_accounts(dir).map_err(anyhow::Error::msg)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("locking {}", dir.display()))?;
    }
    Ok(())
}

/// The machine's `%PROGRAMDATA%` when `dir` is directly in the machine folder
/// (`appdirs::machine_global_dir`) on Windows: [`unattended_default`]; `None`
/// anywhere else.
fn machine_base_of(dir: &Path) -> Option<PathBuf> {
    #[cfg(windows)]
    {
        use roomler_node_core::appdirs::{in_folder, machine_global_dir, machine_program_data};
        let base = machine_program_data();
        if !in_folder(dir, &base) {
            return None;
        }
        let folder = machine_global_dir();
        dir.parent()
            .is_some_and(|parent| in_folder(parent, &folder) && in_folder(&folder, parent))
            .then_some(base)
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        None
    }
}

/// Resolve the folder for the next recording: `configured` when set and
/// usable, otherwise the per-OS default. Never fails outright — the last
/// resort is the recorder's own data dir.
pub fn resolve(configured: Option<&Path>) -> FolderChoice {
    if let Some(dir) = configured {
        match ensure_writable(dir) {
            Ok(()) => {
                return FolderChoice {
                    dir: dir.to_path_buf(),
                    reason: None,
                };
            }
            Err(e) => {
                let fallback = default_choice();
                let why = match sandboxed(&e) {
                    Some(sandbox) => format!(": it is {sandbox}"),
                    None => format!(" ({e:#})"),
                };
                return FolderChoice {
                    dir: fallback.dir,
                    reason: Some(format!(
                        "the configured folder {} is not writable{why}; using {}",
                        dir.display(),
                        fallback
                            .reason
                            .as_deref()
                            .map(|r| format!("the fallback — {r}"))
                            .unwrap_or_else(|| "the default".into())
                    )),
                };
            }
        }
    }
    default_choice()
}

/// FR-85 P2c — the words for a test write the SERVICE'S SANDBOX refused.
///
/// A read-only file system on Linux is, in practice, the user unit's
/// sandbox (`roomler.service`: `ProtectHome=read-only`, with only the
/// daemon's own folders and `~/Videos` writable), so the Recordings view
/// names it as that rather than showing "Read-only file system (os error
/// 30)", which tells nobody what to do. `None` for any other refusal, which
/// keeps its own words. Nothing else in the rule changes: the recording
/// still falls back, and the view shows the reason beside the folder.
pub fn sandboxed(e: &anyhow::Error) -> Option<&'static str> {
    let read_only = e.chain().any(|c| {
        c.downcast_ref::<std::io::Error>()
            .is_some_and(|io| io.kind() == std::io::ErrorKind::ReadOnlyFilesystem)
    });
    (cfg!(target_os = "linux") && read_only).then_some(
        "read-only for the Roomler service (on a Linux desktop it runs sandboxed: it can write \
         only in ~/Videos and its own folders)",
    )
}

fn default_choice() -> FolderChoice {
    // #3866: on Linux the home and the Videos folder are this account's own
    // (`appdirs::own_folders`): root's own beneath `/root` for a root
    // command, whatever `HOME` it was given, and for a person what
    // `directories` names.
    #[cfg(target_os = "linux")]
    let (home, videos) = match roomler_node_core::appdirs::own_folders() {
        Some(own) => {
            let videos =
                roomler_node_core::appdirs::videos_dir(&own, |file| std::fs::read(file).ok());
            (Some(own.home), videos)
        }
        None => (None, None),
    };
    #[cfg(not(target_os = "linux"))]
    let home = directories::BaseDirs::new().map(|b| b.home_dir().to_path_buf());
    #[cfg(not(target_os = "linux"))]
    let videos = directories::UserDirs::new().and_then(|u| u.video_dir().map(Path::to_path_buf));
    let preferred = videos.map(|v| v.join("Roomler"));
    let alt = home.as_ref().map(|h| h.join("Roomler Recordings"));

    // Why the preferred folder was passed over — or it is the answer.
    let passed_over = match &preferred {
        Some(p) => match cloud_synced_reason(p) {
            Some(why) => why,
            None => match ensure_writable(p) {
                Ok(()) => {
                    return FolderChoice {
                        dir: p.clone(),
                        reason: None,
                    };
                }
                Err(e) => match sandboxed(&e) {
                    Some(sandbox) => format!("{} is {sandbox}", p.display()),
                    None => format!(
                        "{} refused a test write ({e:#}) — Controlled Folder Access, or a folder \
                         policy",
                        p.display()
                    ),
                },
            },
        },
        None => "this account has no Videos folder".into(),
    };
    if let Some(alt) = alt
        && ensure_writable(&alt).is_ok()
    {
        return FolderChoice {
            dir: alt,
            reason: Some(passed_over),
        };
    }
    let dir = data_dir().unwrap_or_else(std::env::temp_dir);
    FolderChoice {
        dir,
        // What passed the preferred folder over still says WHY: on a
        // sandboxed Linux service that is the one sentence that names the
        // cause (P2c: a localized Videos folder lands here).
        reason: Some(format!(
            "{passed_over}; no other folder of yours accepted a test write either, so the \
             recorder's own data folder"
        )),
    }
}

/// Why a folder must not be the DEFAULT: it sits inside a cloud-sync root or
/// on a network share. `None` = local.
pub fn cloud_synced_reason(dir: &Path) -> Option<String> {
    let roots: Vec<PathBuf> = ["OneDrive", "OneDriveCommercial", "OneDriveConsumer"]
        .iter()
        .filter_map(std::env::var_os)
        .map(PathBuf::from)
        .collect();
    cloud_synced_reason_in(dir, &roots)
}

/// [`cloud_synced_reason`] against explicit sync roots (testable without
/// touching the process environment).
fn cloud_synced_reason_in(dir: &Path, sync_roots: &[PathBuf]) -> Option<String> {
    let s = dir.to_string_lossy();
    if s.starts_with(r"\\") {
        return Some(format!("{} is on a network share", dir.display()));
    }
    sync_roots
        .iter()
        .find(|root| !root.as_os_str().is_empty() && starts_with_ci(dir, root))
        .map(|root| {
            format!(
                "Videos is inside OneDrive ({}) — recordings would be uploaded",
                root.display()
            )
        })
}

fn starts_with_ci(path: &Path, prefix: &Path) -> bool {
    let p = path.to_string_lossy().to_lowercase();
    let q = prefix.to_string_lossy().to_lowercase();
    let q = q.trim_end_matches(['\\', '/']);
    p == q || p.starts_with(&format!("{q}\\")) || p.starts_with(&format!("{q}/"))
}

/// Create `dir` if needed and prove it accepts a write: create a unique probe
/// file with `create_new`, write a byte, sync, delete. `metadata()` is not
/// evidence — Controlled Folder Access answers it and then refuses the write.
pub fn ensure_writable(dir: &Path) -> Result<()> {
    std::fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let probe = dir.join(format!(
        ".roomler-write-probe-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let result = (|| -> std::io::Result<()> {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&probe)?;
        f.write_all(b"r")?;
        f.sync_all()
    })();
    let _ = std::fs::remove_file(&probe);
    result.with_context(|| format!("test write in {}", dir.display()))
}

/// The file name for a recording started at `now` (local time), made unique
/// in `dir` by appending ` (2)`, ` (3)`, … — a recording never replaces
/// another one.
pub fn unique_recording_name(dir: &Path, now: chrono::DateTime<chrono::Local>) -> String {
    let stem = format!("Roomler Recording {}", now.format("%Y-%m-%d %H-%M-%S"));
    let taken = |name: &str| {
        dir.join(name).exists()
            || dir
                .join(PARTIAL_DIR)
                .join(format!("{name}{PARTIAL_SUFFIX}"))
                .exists()
    };
    let first = format!("{stem}.mp4");
    if !taken(&first) {
        return first;
    }
    (2u32..)
        .map(|n| format!("{stem} ({n}).mp4"))
        .find(|n| !taken(n))
        .unwrap_or(first)
}

/// The bytes this process may still write in `dir`, from the operating
/// system's own answer for that folder ([`crate::free_space::available`]), so a
/// folder on a tmpfs, a network mount or a mapped drive reads that volume's
/// room. `None` only when that query fails, for example when the folder is
/// gone, and every reader takes "can't tell" as stopping nothing.
///
/// #3355 — this used to match the folder against `sysinfo`'s mount list, which
/// leaves those mounts out, so a folder on one read the room of `/`, or none.
/// The query can block where the folder's own file system has stopped
/// answering, as the recording's writes there do, which is why the continue
/// gate asks it from a blocking thread.
pub fn available_space(dir: &Path) -> Option<u64> {
    crate::free_space::available(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "roomler-fr85-folder-{}-{}",
            std::process::id(),
            name
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// P1f — the unattended folder is made, locked to the daemon (0700), and
    /// tightened again when someone loosened it; a link on its path is
    /// refused, never followed.
    #[cfg(unix)]
    #[test]
    fn the_unattended_folder_is_made_locked_and_never_reached_through_a_link() {
        use std::os::unix::fs::PermissionsExt;
        let base = scratch("unattended");
        let dir = base.join("recordings");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        prepare_unattended(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o777)).unwrap();
        prepare_unattended(&dir).unwrap();
        assert_eq!(mode(&dir), 0o700, "a loosened folder is tightened again");

        let target = base.join("elsewhere");
        std::fs::create_dir(&target).unwrap();
        let link = base.join("linked");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(prepare_unattended(&link.join("recordings")).is_err());
        assert!(
            !target.join("recordings").exists(),
            "the folder was made through the link"
        );
    }

    #[test]
    fn a_writable_folder_passes_the_probe_and_keeps_nothing() {
        let d = scratch("probe");
        ensure_writable(&d).unwrap();
        assert_eq!(
            std::fs::read_dir(&d).unwrap().count(),
            0,
            "the probe file is removed"
        );
    }

    #[test]
    fn the_probe_creates_a_missing_folder() {
        let d = scratch("create").join("a").join("b");
        ensure_writable(&d).unwrap();
        assert!(d.is_dir());
    }

    // The `record_dir` validator's own tests live with it, in
    // `roomler_node_core::recording_dir`.

    #[test]
    fn names_never_collide() {
        let d = scratch("names");
        let now = chrono::Local::now();
        let a = unique_recording_name(&d, now);
        std::fs::write(d.join(&a), b"x").unwrap();
        let b = unique_recording_name(&d, now);
        assert_ne!(a, b);
        assert!(b.ends_with(" (2).mp4"), "{b}");
        // A partial with the next name also counts as taken.
        std::fs::create_dir_all(d.join(PARTIAL_DIR)).unwrap();
        std::fs::write(
            d.join(PARTIAL_DIR).join(format!("{b}{PARTIAL_SUFFIX}")),
            b"x",
        )
        .unwrap();
        let c = unique_recording_name(&d, now);
        assert!(c.ends_with(" (3).mp4"), "{c}");
    }

    #[test]
    fn a_onedrive_folder_is_not_a_default() {
        let root = PathBuf::from(r"C:\Users\someone\OneDrive - Contoso");
        let inside = root.join("Videos").join("Roomler");
        assert!(cloud_synced_reason_in(&inside, std::slice::from_ref(&root)).is_some());
        // Case-insensitive, as Windows paths are.
        let upper = PathBuf::from(r"C:\USERS\SOMEONE\ONEDRIVE - CONTOSO\Videos");
        assert!(cloud_synced_reason_in(&upper, std::slice::from_ref(&root)).is_some());
        // A sibling that merely shares a prefix is not inside it.
        let sibling = PathBuf::from(r"C:\Users\someone\OneDrive - Contoso Archive\Videos");
        assert!(cloud_synced_reason_in(&sibling, std::slice::from_ref(&root)).is_none());
        assert!(cloud_synced_reason_in(Path::new(r"C:\Users\someone\Videos"), &[root]).is_none());
    }

    #[test]
    fn a_network_share_is_not_a_default() {
        assert!(cloud_synced_reason_in(Path::new(r"\\nas\videos\Roomler"), &[]).is_some());
    }

    #[test]
    fn a_configured_folder_that_refuses_writes_falls_back_with_a_reason() {
        // A FILE where a folder is expected cannot be created or written into.
        let d = scratch("fallback");
        let not_a_dir = d.join("file");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let choice = resolve(Some(&not_a_dir));
        assert_ne!(choice.dir, not_a_dir);
        assert!(choice.reason.unwrap().contains("not writable"));
    }

    /// FR-85 P2c — a folder the service's sandbox keeps read-only is NAMED
    /// as that (on Linux, where the user unit is the sandbox), and every
    /// other refusal keeps its own words. Red when the sandbox is not
    /// recognised: the view then shows only "Read-only file system".
    #[test]
    fn a_read_only_folder_is_named_as_the_services_sandbox() {
        let erofs =
            anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem))
                .context("test write in /home/someone/Desktop/rec");
        let denied = anyhow::Error::new(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
            .context("test write in /home/someone/Desktop/rec");
        if cfg!(target_os = "linux") {
            let why = sandboxed(&erofs).expect("a read-only file system is the sandbox");
            assert!(
                why.contains("Roomler service") && why.contains("~/Videos"),
                "{why}"
            );
        } else {
            assert_eq!(
                sandboxed(&erofs),
                None,
                "only the Linux user unit sandboxes"
            );
        }
        assert_eq!(sandboxed(&denied), None, "a refusal of another kind");
    }

    #[test]
    fn free_space_is_reported_for_a_real_folder() {
        let d = scratch("space");
        assert!(available_space(&d).is_some_and(|b| b > 0));
    }

    /// #3355 — "can't tell" means only that the query failed, as it does for a
    /// folder that is gone. The old probe read whichever mount prefixed the path.
    #[test]
    fn a_folder_that_is_gone_reads_as_cant_tell() {
        let gone = scratch("space-gone").join("unplugged");
        assert_eq!(available_space(&gone), None);
    }

    /// FR-145 P3b — the unattended folder in the machine folder, made and
    /// sealed by handle at the end of a walk from `%ProgramData%`. On trees
    /// made by `machine_tree::test_support`, never the computer's own; they
    /// run on CI's elevated runner.
    #[cfg(windows)]
    mod in_the_machine_folder {
        use super::super::*;
        use roomler_node_core::machine_tree::test_support::*;

        /// The machine folder below a stand-in for `%ProgramData%` under
        /// `root`, it and its parent Administrators': the stand-in, and the
        /// folder.
        fn machine_folder(root: &Path) -> (PathBuf, PathBuf) {
            let pd = program_data(root);
            let folder = pd.join("roomler").join("roomler");
            std::fs::create_dir_all(&folder).unwrap();
            for dir in [pd.join("roomler"), folder.clone()] {
                assert!(
                    icacls(&dir, &["/setowner", "*S-1-5-32-544"]),
                    "{}",
                    dir.display()
                );
            }
            (pd, folder)
        }

        /// The names in `dir`, sorted; none when it is not there.
        fn entries_of(dir: &Path) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir)
                .map(|rd| {
                    rd.flatten()
                        .map(|e| e.file_name().to_string_lossy().into_owned())
                        .collect()
                })
                .unwrap_or_default();
            names.sort();
            names
        }

        /// SYSTEM and Administrators alone, the DACL protected.
        fn service_side_only(sddl: &str) -> bool {
            let entries = aces(sddl);
            protected(sddl)
                && !entries.is_empty()
                && entries
                    .iter()
                    .all(|ace| ace.ends_with(";SY") || ace.ends_with(";BA"))
        }

        /// Made with Administrators its owner and SYSTEM and Administrators
        /// alone on it; one someone loosened is sealed again. A junction where
        /// the machine folder goes is refused, and nothing is made where it
        /// leads.
        #[test]
        fn the_unattended_folder_is_made_sealed_below_the_machine_folder_it_holds() {
            if !elevated_or_skip("the unattended folder in the machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let (pd, folder) = machine_folder(root.path());
            let dir = folder.join("recordings");
            prepare_unattended_in(Some(&pd), &dir).unwrap();
            let made = sddl(&dir);
            assert!(
                owner(&made) == "BA" && service_side_only(&made),
                "made sealed: {made}"
            );
            assert!(icacls(&dir, &["/grant", "*S-1-5-32-545:(OI)(CI)F"]));
            prepare_unattended_in(Some(&pd), &dir).unwrap();
            let again = sddl(&dir);
            assert!(
                owner(&again) == "BA" && service_side_only(&again),
                "sealed again: {again}"
            );

            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let parent = pd.join("roomler");
            std::fs::create_dir(&parent).unwrap();
            assert!(icacls(&parent, &["/setowner", "*S-1-5-32-544"]));
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            junction(&parent.join("roomler"), &elsewhere);
            let made = prepare_unattended_in(Some(&pd), &parent.join("roomler").join("recordings"));
            assert!(made.is_err(), "refused");
            assert!(
                entries_of(&elsewhere).is_empty(),
                "nothing made where the junction leads: {:?}",
                entries_of(&elsewhere)
            );
        }

        /// FR-145 P3b — a machine folder, or its parent, that an account that
        /// is not an administrator owns is left as found: no unattended folder
        /// is made in it, and both keep their owner and DACL.
        #[test]
        fn the_unattended_folder_leaves_a_folder_or_parent_another_account_owns_as_found() {
            if !elevated_or_skip("the unattended folder in a folder another account owns") {
                return;
            }
            let other = another_account();
            for theirs in ["the machine folder", "the parent"] {
                let root = tempfile::tempdir().unwrap();
                let (pd, folder) = machine_folder(root.path());
                let parent = pd.join("roomler");
                let dir = if theirs == "the parent" {
                    &parent
                } else {
                    &folder
                };
                assert!(icacls(dir, &["/setowner", &format!("*{other}")]));
                let found = [sddl(&parent), sddl(&folder)];
                let made = prepare_unattended_in(Some(&pd), &folder.join("recordings"));
                assert!(made.is_err(), "{theirs}: refused: {made:?}");
                assert!(
                    entries_of(&folder).is_empty(),
                    "{theirs}: {:?}",
                    entries_of(&folder)
                );
                assert_eq!([sddl(&parent), sddl(&folder)], found, "{theirs}: as found");
            }
        }

        /// FR-145 P3b — an unattended folder that another account owns is
        /// never taken over where it is: it is moved aside whole, by its
        /// handle, holding what it held, and a sealed, empty one is made in
        /// its place.
        #[test]
        fn an_unattended_folder_another_account_owns_is_moved_aside_whole() {
            if !elevated_or_skip("an unattended folder another account owns") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let (pd, folder) = machine_folder(root.path());
            let dir = folder.join("recordings");
            std::fs::create_dir(&dir).unwrap();
            std::fs::write(dir.join("kept.mp4"), b"k").unwrap();
            assert!(icacls(
                &dir,
                &["/setowner", &format!("*{}", another_account())]
            ));
            prepare_unattended_in(Some(&pd), &dir).unwrap();
            let made = sddl(&dir);
            assert!(
                owner(&made) == "BA" && service_side_only(&made) && entries_of(&dir).is_empty(),
                "a sealed, empty folder in its place: {made} {:?}",
                entries_of(&dir)
            );
            let moved: Vec<String> = entries_of(&folder)
                .into_iter()
                .filter(|name| name.starts_with("recordings.moved-"))
                .collect();
            assert_eq!(moved.len(), 1, "{:?}", entries_of(&folder));
            assert_eq!(
                std::fs::read(folder.join(&moved[0]).join("kept.mp4")).unwrap(),
                b"k",
                "moved aside whole"
            );
        }
    }
}
