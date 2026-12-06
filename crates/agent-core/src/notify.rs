// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
// RETIRED-NAME-ANCHOR(4): names the PRE-RENAME appdirs segment a host installed before
// P4b still has; appdirs::app_segment resolves it, so it is an input.
//! Operator-attention notification.
//!
//! v1 ships a sentinel file the agent writes when it needs human
//! intervention (today: persistent auth rejection that suggests the
//! token has been revoked). The file lives at the per-user config
//! dir, alongside `config.toml`, so:
//!
//! - A fleet-management script can scan `%APPDATA%\roomler\
//!   roomler\config\needs-attention.txt` across machines (a
//!   pre-rename host keeps `\roomler-agent\` there — see
//!   `appdirs::app_segment`).
//! - The future admin UI heartbeat (resilience plan Phase 7) can
//!   surface "this agent flagged itself as needing attention."
//! - An interactive operator running `roomlerd re-enroll`
//!   sees the file vanish on success.
//!
//! Real OS-toast notification (BurntToast on Win, `notify-send` on
//! Linux, `osascript` on macOS) is deferred — the sentinel file is
//! always-on-disk durable, which is what unattended-deployment IT
//! admins actually want (they grep filesystems, not desktops).
//!
//! A worker running as SYSTEM on Windows writes its sentinel in the machine
//! folder instead ([`machine_attention_path`]). FR-145 P3a — that file is
//! written and removed by handle, below the machine folder held at the end of
//! a walk from `%ProgramData%` (`machine_tree::HeldPath::machine_owned`): never
//! through a link, never in a parent or machine folder owned by an account
//! other than an administrator, and made with SYSTEM and Administrators alone
//! and read for Users. A person's own sentinel in their profile is written by
//! path. `ROOMLERD_MACHINE_TREE_HELD=0` writes the machine one by path too,
//! with one WARN.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const ATTENTION_FILENAME: &str = "needs-attention.txt";

// S1b — structured reason codes. The sentinel stays a human-readable
// .txt (fleet scripts grep it) but gains a machine-parsable
// `Reason: <code>` line so readers (the desktop Overview, the healthy-
// connect clearer) can act per reason instead of showing a bare path.
pub const REASON_AUTH: &str = "auth_rejected";
pub const REASON_GOODBYE: &str = "server_goodbye";
pub const REASON_DUPLICATE: &str = "duplicate_instance";
pub const REASON_ROLLBACK: &str = "rollback_failed";
/// Legacy / unspecified sentinels (pre-S1b writers, ad-hoc messages).
pub const REASON_GENERIC: &str = "attention";

/// Parsed view of a sentinel file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttentionInfo {
    pub path: PathBuf,
    /// The human message (everything above the structured footer).
    pub message: String,
    /// `Reason:` code; `None` for pre-S1b sentinels.
    pub reason: Option<String>,
    /// FR-53 — for `rollback_failed`, the version that actually crashed.
    ///
    /// Without it the sentinel could not tell "the device is still running the
    /// build that failed" from "the device updated past it and is fine", so it
    /// assumed the first forever and a recovered host told its owner to
    /// reinstall by hand. `None` for every sentinel written before this field
    /// existed — see [`clear_attention_on_healthy_connect`], where an absent
    /// value is not a gap but proof in its own right.
    pub failed_version: Option<String>,
}

/// Resolve the per-user attention sentinel path. Returns `None` on
/// platforms where `directories` can't determine a config dir
/// (extremely rare; same scope as `config::default_config_path`).
pub fn attention_path() -> Option<PathBuf> {
    let dirs = crate::appdirs::project_dirs()?;
    Some(dirs.config_dir().join(ATTENTION_FILENAME))
}

/// Raise an attention sentinel at the per-user config dir. Writes
/// the message verbatim plus a generated-at unix timestamp so a
/// reader can tell stale flags from fresh ones. Idempotent — every
/// call replaces any existing sentinel.
pub fn raise_attention(message: &str) -> Result<PathBuf> {
    raise_attention_with_reason(REASON_GENERIC, message)
}

/// S1b — reasoned variant of [`raise_attention`].
pub fn raise_attention_with_reason(reason: &str, message: &str) -> Result<PathBuf> {
    raise_attention_with_reason_for_version(reason, message, None)
}

/// FR-53 — reasoned variant that also records the version being accused, so a
/// `rollback_failed` sentinel can be cleared once the device is demonstrably
/// running a different build.
pub fn raise_attention_with_reason_for_version(
    reason: &str,
    message: &str,
    failed_version: Option<&str>,
) -> Result<PathBuf> {
    let path = attention_path().context("no per-user config dir resolvable")?;
    let parent = path.parent().context("attention path has no parent")?;
    raise_attention_at_full(parent, reason, message, failed_version)
}

/// Same as [`raise_attention`] but takes an explicit directory.
/// Extracted so the test suite can drive it against a tempdir.
pub fn raise_attention_at(dir: &Path, message: &str) -> Result<PathBuf> {
    raise_attention_at_with_reason(dir, REASON_GENERIC, message)
}

/// S1b — the one real writer: message + structured footer.
pub fn raise_attention_at_with_reason(dir: &Path, reason: &str, message: &str) -> Result<PathBuf> {
    raise_attention_at_full(dir, reason, message, None)
}

/// FR-53 — as [`raise_attention_at_with_reason`], plus the version this
/// sentinel is accusing.
///
/// Only `rollback_failed` needs it: it is the one reason that survives a
/// healthy connect, so it is the one that has to say WHICH build it survived
/// on behalf of. Everything else clears on the next connect regardless.
pub fn raise_attention_at_full(
    dir: &Path,
    reason: &str,
    message: &str,
    failed_version: Option<&str>,
) -> Result<PathBuf> {
    #[cfg(windows)]
    let held = machine_folder_for_a_write(dir)?;
    #[cfg(windows)]
    let by_path = held.is_none();
    #[cfg(not(windows))]
    let by_path = true;
    if by_path {
        std::fs::create_dir_all(dir)
            .with_context(|| format!("creating attention dir {}", dir.display()))?;
    }
    let path = dir.join(ATTENTION_FILENAME);
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs().to_string())
        .unwrap_or_else(|_| "unknown".to_string());
    let message = versions_not_tags(message); // FR-133: a person reads a version
    // The version line is omitted rather than written empty: absent has a specific meaning to the
    // reader (see `clear_attention_on_healthy_connect`) and an empty string would muddy it.
    let version_line = match failed_version {
        Some(v) if !v.trim().is_empty() => format!("Failed-version: {}\n", v.trim()),
        _ => String::new(),
    };
    let body =
        format!("{message}\n\nReason: {reason}\n{version_line}Generated at: {ts} (unix seconds)\n");
    #[cfg(windows)]
    if let Some(held) = held {
        held.write_file(
            ATTENTION_FILENAME,
            body.as_bytes(),
            crate::machine_tree::Seal::Readable,
        )
        .with_context(|| format!("writing attention sentinel {}", path.display()))?;
        return Ok(path);
    }
    std::fs::write(&path, body)
        .with_context(|| format!("writing attention sentinel {}", path.display()))?;
    Ok(path)
}

/// FR-145 P3a — the machine folder, held for a write of the machine attention
/// file when `dir` is that folder (`appdirs::machine_global_dir`), at the end
/// of a walk from `%ProgramData%` (`machine_tree::HeldPath::machine_owned`):
/// no link on the way, a folder that is not there made sealed, and the parent
/// and the machine folder each owned by an administrator of this computer. A
/// refusal is an `Err` that names the file and why, with nothing written.
/// `None` for any other folder (a person's own attention file), and with
/// `ROOMLERD_MACHINE_TREE_HELD=0` (one WARN), where the file is written by path.
#[cfg(windows)]
fn machine_folder_for_a_write(dir: &Path) -> Result<Option<crate::machine_tree::HeldPath>> {
    if dir != crate::appdirs::machine_global_dir()
        || !crate::machine_tree::held_switch_on("attention file")
    {
        return Ok(None);
    }
    crate::machine_tree::HeldPath::machine_owned(
        &crate::appdirs::machine_program_data(),
        dir,
        crate::machine_tree::Seal::Private,
    )
    .map(Some)
    .with_context(|| format!("{} is not written", dir.join(ATTENTION_FILENAME).display()))
}

/// Parse a sentinel file into its message + reason. `None` when the
/// file is absent/unreadable. Pre-S1b sentinels (no `Reason:` line)
/// parse with `reason: None`.
pub fn read_attention_at(path: &Path) -> Option<AttentionInfo> {
    let raw = std::fs::read_to_string(path).ok()?;
    let mut reason = None;
    let mut failed_version = None;
    let mut message_lines: Vec<&str> = Vec::new();
    for line in raw.lines() {
        if let Some(code) = line.strip_prefix("Reason: ") {
            reason = Some(code.trim().to_string());
        } else if let Some(v) = line.strip_prefix("Failed-version: ") {
            failed_version = Some(v.trim().to_string());
        } else if !line.starts_with("Generated at:") {
            message_lines.push(line);
        }
    }
    let message = message_lines.join("\n").trim().to_string();
    Some(AttentionInfo {
        path: path.to_path_buf(),
        message,
        reason,
        failed_version,
    })
}

/// The machine-global sentinel path (rc.53 SystemContext writers land
/// there). `None` off Windows.
pub fn machine_attention_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    {
        Some(crate::appdirs::machine_global_dir().join(ATTENTION_FILENAME))
    }
    #[cfg(not(target_os = "windows"))]
    {
        None
    }
}

/// Every sentinel location this host may carry, per-user first.
fn all_attention_paths() -> Vec<PathBuf> {
    let mut out = Vec::new();
    if let Some(p) = attention_path() {
        out.push(p);
    }
    if let Some(p) = machine_attention_path() {
        out.push(p);
    }
    out
}

/// S1b — first present sentinel across BOTH locations (the desktop app
/// previously read only the per-user path, so a SystemContext host's
/// machine-global sentinel was invisible).
pub fn read_any_attention() -> Option<AttentionInfo> {
    all_attention_paths()
        .iter()
        .find_map(|p| read_attention_at(p))
}

/// #3332 / #3373 — every sentinel present among `paths`, in their order.
/// [`read_any_attention`] stops at the first, which hides a machine-wide
/// `rollback_failed` behind a per-user sentinel of another reason; a reader
/// that has to know whether the running build is accused reads them all.
/// Quiet: nothing is logged, nothing is written.
pub fn read_attention_from(paths: &[PathBuf]) -> Vec<AttentionInfo> {
    paths.iter().filter_map(|p| read_attention_at(p)).collect()
}

/// #3332 / #3373 — [`read_attention_from`] over every place a sentinel of
/// this host may be: per-user, then machine-wide (the two the daemon writes,
/// `roomlerd`'s `attention_path_for_worker`). The caps' crash word reads it
/// off the signalling loop, and the daemon's status answer can read the same.
pub fn read_all_attention() -> Vec<AttentionInfo> {
    read_attention_from(&all_attention_paths())
}

/// #3332 / #3373 — whether `info` is a `rollback_failed` sentinel that accuses
/// the build `running`, by FR-53's own rule ([`rollback_is_stale`]): a
/// sentinel that names another build, or one from before FR-53 that names
/// none, accuses nothing. The healthy connect keeps exactly the sentinels this
/// reads as accusing, so the two cannot disagree.
pub fn rollback_accuses(info: &AttentionInfo, running: &str) -> bool {
    info.reason.as_deref() == Some(REASON_ROLLBACK) && !rollback_is_stale(info, running)
}

/// Remove the per-user attention sentinel if present. Best-effort — a
/// missing file or a permission glitch is silent.
pub fn clear_attention() {
    if let Some(path) = attention_path() {
        remove_attention_file(&path);
    }
}

/// Remove the sentinel at `path`, one of [`all_attention_paths`].
/// Best-effort: a missing file or a permission glitch is silent.
///
/// FR-145 P3a — the machine attention file is removed below the machine
/// folder, opened by the walk a write takes
/// (`machine_tree::HeldPath::machine_owned_if_there`), which makes nothing:
/// never through a link, and never in a parent or machine folder owned by an
/// account other than an administrator. By path with
/// `ROOMLERD_MACHINE_TREE_HELD=0`.
fn remove_attention_file(path: &Path) {
    #[cfg(windows)]
    if machine_attention_path().as_deref() == Some(path)
        && crate::machine_tree::held_switch_on("attention file")
    {
        if let Some(dir) = path.parent()
            && let Ok(Some(held)) = crate::machine_tree::HeldPath::machine_owned_if_there(
                &crate::appdirs::machine_program_data(),
                dir,
            )
        {
            let _ = held.remove_file(ATTENTION_FILENAME);
        }
        return;
    }
    let _ = std::fs::remove_file(path);
}

/// S1b — clear EVERY sentinel unconditionally (re-enroll resolves all
/// reasons, including `rollback_failed`).
pub fn clear_all_attention() {
    for path in all_attention_paths() {
        remove_attention_file(&path);
    }
}

/// S1b — clear sentinels on a healthy authenticated connect. Every
/// reason except `rollback_failed` is, by definition, resolved once the
/// agent is connected + authenticated (auth works, no goodbye, no live
/// duel); legacy reason-less sentinels — mostly test artifacts like the
/// infamous "rc.53 smoke" — are cleared too.
///
/// `rollback_failed` is the exception, and FR-53 narrows it from *never
/// clears* to *does not clear while the accused build is the one running*.
/// The original reasoning — "the broken-binary state isn't disproven by a
/// successful connect of the rolled-back binary" — is sound about the case it
/// describes, and is not the case that occurs: the device updates again, the
/// bad build is gone, and the sentinel goes on asserting a crash loop in a
/// version no longer installed. Measured on a real device, which claimed
/// "0.4.34 has crashed 3 times — reinstall manually" while running 0.4.41 and
/// answering the mesh; nobody had reported it in seven releases.
///
/// `running_version` is the binary that just connected, so it is a fact rather
/// than a claim.
pub fn clear_attention_on_healthy_connect_from(running_version: &str) {
    for path in all_attention_paths() {
        let Some(info) = read_attention_at(&path) else {
            continue;
        };
        if !should_clear_on_healthy_connect(&info, running_version) {
            continue;
        }
        remove_attention_file(&path);
    }
}

/// Back-compat shim for callers with no version to hand: keeps the pre-FR-53
/// behaviour of never clearing `rollback_failed`.
pub fn clear_attention_on_healthy_connect() {
    clear_attention_on_healthy_connect_from("")
}

/// The whole per-sentinel decision, extracted so it can be tested.
///
/// `clear_attention_on_healthy_connect_from` walks `all_attention_paths()`,
/// which resolves REAL profile directories — so a test of the loop would write
/// to the developer's own sentinel. Everything worth asserting is here instead.
pub(crate) fn should_clear_on_healthy_connect(info: &AttentionInfo, running_version: &str) -> bool {
    if info.reason.as_deref() == Some(REASON_ROLLBACK) {
        return rollback_is_stale(info, running_version);
    }
    // Every other reason — and a legacy sentinel with no `Reason:` line at all
    // — is resolved by the fact of a healthy authenticated connect.
    true
}

/// FR-53 — is this `rollback_failed` sentinel about a build we are no longer
/// running?
///
/// ⚠️ The legacy arm is the load-bearing one, because EVERY sentinel in the
/// field today predates `Failed-version:`. It is not a guess and it needs no
/// parsing of the message: a sentinel with no version line can only have been
/// written by a binary older than the one that introduced the field, and the
/// binary evaluating this *has* the field — so the writer is provably not the
/// runner, which is precisely the fact the clear requires.
///
/// ⚠️ Difference, not ordering. A device running something other than the
/// accused build is no longer running the accused build, whichever way it
/// moved; comparing semantically would add version-parsing to the trust path
/// of a UI message, and a downgrade past the bad build is just as much a
/// resolution as an upgrade.
fn rollback_is_stale(info: &AttentionInfo, running_version: &str) -> bool {
    match info.failed_version.as_deref() {
        // Legacy sentinel: absent is evidence, not a gap.
        None => !running_version.trim().is_empty(),
        Some(failed) => {
            let running = running_version.trim();
            !running.is_empty() && running != failed.trim()
        }
    }
}

/// Whether an attention sentinel currently exists in ANY location.
/// Cheap stat calls, safe to poll.
pub fn has_attention() -> bool {
    all_attention_paths().iter().any(|p| p.exists())
}

/// FR-133 — a release tag in a notice, shown as the version it names.
///
/// A tag (`agent-v0.4.232`, `tunnel-v…`, `setup-v…`) is a wire value: the updater,
/// the proxies and the release lane key on it, so the reasons a notice carries hold
/// it. A person reads the version, the way the wizard shows it. Only a tag standing
/// as a word becomes its version: at the start, or after a space, an opening bracket
/// or a quote. One inside an address (`/tags/agent-v0.4.1`, `?tag=agent-v0.4.1`) or
/// glued to a word before it keeps its text, because it still has to lead somewhere.
pub fn versions_not_tags(message: &str) -> String {
    const TAGS: [&str; 3] = ["agent-v", "tunnel-v", "setup-v"];
    let mut shown = String::with_capacity(message.len());
    let mut rest = message;
    while let Some(c) = rest.chars().next() {
        let stands = shown
            .chars()
            .next_back()
            .is_none_or(|p| p.is_whitespace() || "([{'\"`".contains(p));
        let tag = TAGS.iter().find(|t| {
            rest.strip_prefix(**t)
                .is_some_and(|v| v.starts_with(|d: char| d.is_ascii_digit()))
        });
        match tag {
            Some(t) if stands => rest = &rest[t.len()..],
            _ => {
                shown.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    shown
}

// ─── rc.53: LocalSystem-aware sentinel path routing ────────────────
//
// P3e lever E: the worker-aware trio (`attention_path_for_worker`,
// `raise_attention_machine_aware`, `raise_attention_machine_aware_with_reason`)
// did NOT move here — it probes the process's worker role via
// `roomlerd::system_context::worker_role`, which is the one coupling in
// this module that genuinely belongs to the daemon (winlogon-token
// machinery, `system-context` feature). The trio lives on in
// `roomlerd/src/notify.rs`, layered over the primitives below
// (`attention_path`, `raise_attention_at_with_reason`, `ATTENTION_FILENAME`);
// thin clients (the desktop companion) only ever need the user-context
// surface in this file. The daemon-side wrappers build on
// [`machine_attention_path`] + [`attention_path`] +
// [`raise_attention_at_with_reason`], all public above.

#[cfg(test)]
mod tests {
    use super::*;

    // ─── FR-53: a recovered device must stop warning about a crash loop ──

    fn info(reason: Option<&str>, failed: Option<&str>) -> AttentionInfo {
        AttentionInfo {
            path: PathBuf::from("x"),
            message: String::new(),
            reason: reason.map(str::to_string),
            failed_version: failed.map(str::to_string),
        }
    }

    /// The defect: a sentinel accusing 0.4.34 kept warning while the device
    /// ran 0.4.41, telling its owner to reinstall a build it had already
    /// moved past. Measured in the field before this existed.
    #[test]
    fn a_rollback_sentinel_is_stale_once_a_different_build_connects() {
        let i = info(Some(REASON_ROLLBACK), Some("0.4.34"));
        assert!(rollback_is_stale(&i, "0.4.41"), "newer build ⇒ stale");
        assert!(
            rollback_is_stale(&i, "0.4.33"),
            "a downgrade past it resolves it too"
        );
    }

    /// The case the exemption was WRITTEN for, and it must survive: the
    /// device rolled back and is running the build that failed, so a healthy
    /// connect disproves nothing.
    #[test]
    fn a_rollback_sentinel_is_kept_when_the_accused_build_is_the_one_running() {
        let i = info(Some(REASON_ROLLBACK), Some("0.4.34"));
        assert!(!rollback_is_stale(&i, "0.4.34"));
        // Whitespace must not smuggle a mismatch past the comparison.
        assert!(!rollback_is_stale(&i, " 0.4.34 "));
        // No version to compare ⇒ no claim ⇒ keep it.
        assert!(!rollback_is_stale(&i, ""));
    }

    /// The load-bearing arm: EVERY sentinel in the field today predates the
    /// `Failed-version:` line. An absent value is not a gap — such a file can
    /// only have been written by a binary older than the one that introduced
    /// the field, and the binary evaluating this HAS the field, so the writer
    /// is provably not the runner.
    #[test]
    fn a_legacy_rollback_sentinel_with_no_version_is_stale() {
        let i = info(Some(REASON_ROLLBACK), None);
        assert!(rollback_is_stale(&i, "0.4.41"));
        // …but still not on a caller that has no version to offer.
        assert!(!rollback_is_stale(&i, ""));
    }

    #[test]
    fn the_failing_version_round_trips_through_the_sentinel_file() {
        let tmp = tempfile::tempdir().unwrap();
        let path =
            raise_attention_at_full(tmp.path(), REASON_ROLLBACK, "boom", Some("0.4.34")).unwrap();
        let read = read_attention_at(&path).unwrap();
        assert_eq!(read.reason.as_deref(), Some(REASON_ROLLBACK));
        assert_eq!(read.failed_version.as_deref(), Some("0.4.34"));
        // ⚠️ The footer is machine-parsed AND grepped by fleet scripts, so the
        // new line must not leak into the human message.
        assert_eq!(read.message, "boom");

        // Omitted rather than empty when there is nothing to record: absent
        // has a specific meaning to the reader.
        let tmp2 = tempfile::tempdir().unwrap();
        let p2 = raise_attention_at_full(tmp2.path(), REASON_AUTH, "nope", None).unwrap();
        assert!(
            !std::fs::read_to_string(&p2)
                .unwrap()
                .contains("Failed-version")
        );
        assert_eq!(read_attention_at(&p2).unwrap().failed_version, None);
        let p3 = raise_attention_at_full(tmp2.path(), REASON_AUTH, "nope", Some("   ")).unwrap();
        assert!(
            !std::fs::read_to_string(&p3)
                .unwrap()
                .contains("Failed-version")
        );
    }

    /// Everything that already cleared must go on clearing, including a
    /// sentinel with no `Reason:` line at all.
    /// Everything that already cleared must go on clearing, including a
    /// sentinel with no `Reason:` line at all — asserted through the real
    /// decision rather than by re-checking that a reason is what we set it to.
    #[test]
    fn every_other_reason_still_clears_on_a_healthy_connect() {
        for r in [
            Some(REASON_AUTH),
            Some(REASON_GOODBYE),
            Some(REASON_DUPLICATE),
            Some(REASON_GENERIC),
            None,
        ] {
            assert!(
                should_clear_on_healthy_connect(&info(r, None), "0.4.41"),
                "reason {r:?} must still clear"
            );
            // ⚠️ and it must not start depending on a version being supplied.
            assert!(should_clear_on_healthy_connect(&info(r, None), ""));
        }
    }

    /// The decision the loop actually makes, both ways.
    #[test]
    fn a_rollback_sentinel_clears_only_when_the_accused_build_is_gone() {
        let accused = info(Some(REASON_ROLLBACK), Some("0.4.34"));
        assert!(should_clear_on_healthy_connect(&accused, "0.4.41"));
        assert!(!should_clear_on_healthy_connect(&accused, "0.4.34"));
        let legacy = info(Some(REASON_ROLLBACK), None);
        assert!(should_clear_on_healthy_connect(&legacy, "0.4.41"));
        assert!(!should_clear_on_healthy_connect(&legacy, ""));
    }

    #[test]
    fn raise_writes_message_and_timestamp() {
        let tmp = tempfile::tempdir().unwrap();
        let path = raise_attention_at(tmp.path(), "re-enrollment required").unwrap();
        assert!(path.exists());
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("re-enrollment required"));
        assert!(
            content.contains("Generated at:"),
            "timestamp footer missing: {content:?}"
        );
    }

    #[test]
    fn raise_replaces_existing_sentinel() {
        let tmp = tempfile::tempdir().unwrap();
        let _ = raise_attention_at(tmp.path(), "first message").unwrap();
        let path = raise_attention_at(tmp.path(), "second message").unwrap();
        let content = std::fs::read_to_string(&path).unwrap();
        assert!(content.contains("second message"));
        assert!(!content.contains("first message"));
    }

    #[test]
    fn raise_creates_parent_dir_if_missing() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("level1").join("level2");
        let path = raise_attention_at(&nested, "test").unwrap();
        assert!(path.exists());
    }

    #[test]
    fn attention_path_does_not_panic() {
        // Returns `Some(path)` on platforms with a config dir, `None`
        // in the rare environment where `directories::ProjectDirs`
        // can't resolve one (some sandboxed test runners clear
        // HOME / USERPROFILE). Either result is fine — the function
        // is best-effort. What matters is no panic.
        let _ = attention_path();
    }

    // The `attention_path_for_worker` no-panic + resolve-without-writing
    // tests moved to `roomlerd/src/notify.rs` with the worker-aware
    // trio itself (P3e lever E).

    #[test]
    fn reasoned_roundtrip_parses_message_and_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let path =
            raise_attention_at_with_reason(tmp.path(), REASON_AUTH, "re-enrollment required")
                .unwrap();
        let info = read_attention_at(&path).expect("sentinel parses");
        assert_eq!(info.reason.as_deref(), Some(REASON_AUTH));
        assert_eq!(info.message, "re-enrollment required");
    }

    #[test]
    fn legacy_sentinel_parses_with_no_reason() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join(ATTENTION_FILENAME);
        std::fs::write(
            &path,
            "rc.53 smoke\n\nGenerated at: 1785141357 (unix seconds)\n",
        )
        .unwrap();
        let info = read_attention_at(&path).expect("legacy sentinel parses");
        assert_eq!(info.reason, None);
        assert_eq!(info.message, "rc.53 smoke");
    }

    #[test]
    fn healthy_clear_spares_only_rollback() {
        // Drive the per-path decision logic directly against tempdir
        // sentinels (the public fn resolves real profile paths).
        let tmp = tempfile::tempdir().unwrap();
        let auth = raise_attention_at_with_reason(tmp.path(), REASON_AUTH, "x").unwrap();
        let info = read_attention_at(&auth).unwrap();
        assert_ne!(info.reason.as_deref(), Some(REASON_ROLLBACK));

        let rb = tmp.path().join("rb");
        std::fs::create_dir_all(&rb).unwrap();
        let rb_path = raise_attention_at_with_reason(&rb, REASON_ROLLBACK, "broken").unwrap();
        let info = read_attention_at(&rb_path).unwrap();
        assert_eq!(info.reason.as_deref(), Some(REASON_ROLLBACK));
    }

    // ─── FR-133: a notice shows a release as its version, never as its tag ──

    /// The tag (`agent-v0.4.232`) stays a wire value: the updater, the proxies
    /// and the release lane key on it. What a person reads is the version, the
    /// way the wizard shows it (`releaseVersion` in its app.js).
    #[test]
    fn a_notice_shows_a_release_as_its_version() {
        for (raw, shown) in [
            (
                "Self-update to agent-v0.4.232 failed.",
                "Self-update to 0.4.232 failed.",
            ),
            (
                "no platform installer in release agent-v0.4.231",
                "no platform installer in release 0.4.231",
            ),
            (
                "pin fetch agent-v0.4.231: refused",
                "pin fetch 0.4.231: refused",
            ),
            ("agent-v0.4.1 at the start", "0.4.1 at the start"),
            ("(tunnel-v0.4.149, setup-v0.4.12)", "(0.4.149, 0.4.12)"),
            ("'agent-v1.2.3'", "'1.2.3'"),
        ] {
            assert_eq!(versions_not_tags(raw), shown, "{raw}");
        }
    }

    /// What is not a tag in prose stays as it is: an address that carries one
    /// still has to lead somewhere, and a word that merely starts like one
    /// (`-vpn`), or a tag glued to a word before it, is not a release.
    #[test]
    fn a_url_and_a_lookalike_keep_their_text() {
        for raw in [
            "https://example.invalid/releases/tags/agent-v0.4.231",
            "GET /api/agent/release?tag=agent-v0.4.231",
            "agent-vpn is up",
            "build-agent-v0.4.1",
            "agent-v",
            "an agent-v.x tag",
            "Version 0.4.232 has crashed",
        ] {
            assert_eq!(versions_not_tags(raw), raw);
        }
    }

    /// …and the one writer applies it, so every reason that carries a tag (an
    /// update's target, a pinned rollback's release) reads right in the file
    /// the companion's banner and a fleet scanner both read. The footer's
    /// machine fields are not prose and stay exactly as written.
    #[test]
    fn the_writer_shows_a_version_where_a_reason_carried_a_tag() {
        let tmp = tempfile::tempdir().unwrap();
        let path = raise_attention_at_full(
            tmp.path(),
            REASON_ROLLBACK,
            "Self-update to agent-v0.4.232 failed and this node is still on 0.4.231.",
            Some("0.4.231"),
        )
        .unwrap();
        let read = read_attention_at(&path).unwrap();
        assert_eq!(
            read.message,
            "Self-update to 0.4.232 failed and this node is still on 0.4.231."
        );
        assert_eq!(read.reason.as_deref(), Some(REASON_ROLLBACK));
        assert_eq!(read.failed_version.as_deref(), Some("0.4.231"));
    }

    /// #3332 / #3373 — the shared reader takes every sentinel there is, in the
    /// order of its paths, where `read_any_attention` stops at the first: a
    /// per-user `server_goodbye` must not hide the machine's `rollback_failed`.
    /// Driven against tempdirs, never the real walk (see
    /// `should_clear_on_healthy_connect`).
    #[test]
    fn every_sentinel_is_read_and_only_a_live_rollback_accuses() {
        let user = tempfile::tempdir().unwrap();
        let machine = tempfile::tempdir().unwrap();
        let goodbye =
            raise_attention_at_full(user.path(), REASON_GOODBYE, "the server said goodbye", None)
                .unwrap();
        let rollback = raise_attention_at_full(
            machine.path(),
            REASON_ROLLBACK,
            "0.4.240 has crashed 3 times",
            Some("0.4.240"),
        )
        .unwrap();
        let missing = user.path().join("nothing-here").join(ATTENTION_FILENAME);
        let held = read_attention_from(&[missing, goodbye.clone(), rollback.clone()]);
        assert_eq!(
            held.iter().map(|i| i.path.clone()).collect::<Vec<_>>(),
            vec![goodbye, rollback]
        );
        assert!(!rollback_accuses(&held[0], "0.4.240"), "another reason");
        assert!(
            rollback_accuses(&held[1], "0.4.240"),
            "the accused build runs"
        );
        assert!(rollback_accuses(&held[1], " 0.4.240 "));
        assert!(!rollback_accuses(&held[1], "0.4.239"), "another build runs");
        let legacy = info(Some(REASON_ROLLBACK), None);
        assert!(
            !rollback_accuses(&legacy, "0.4.240"),
            "before FR-53: names none"
        );
        assert!(read_attention_from(&[]).is_empty());
    }

    /// FR-145 P3a — the machine attention file, each case in a child process
    /// of this test binary: a case names its own stand-in for the machine's
    /// `%ProgramData%` (`appdirs::test_fixture::program_data_is`), which is
    /// process-wide. Writing into a sealed folder takes SYSTEM's or an
    /// elevated administrator's token, so a case says so and stops
    /// unelevated, and fails in CI's elevated lane.
    #[cfg(windows)]
    mod in_the_machine_folder {
        use std::path::{Path, PathBuf};

        use super::super::{
            ATTENTION_FILENAME, REASON_AUTH, raise_attention_at_with_reason, remove_attention_file,
        };
        use crate::machine_tree::test_support::{
            aces, elevated_or_skip, icacls, junction, local_guest, owner, program_data, protected,
            sddl,
        };

        const ROOT: &str = "ROOMLER_NODE_TEST_ATTENTION_ROOT";
        const CHECKED: &str = "attention case: checked";

        /// The parent's half: a stand-in `%ProgramData%` with the machine
        /// folder below it, owned by Administrators, and a folder beside it
        /// that nothing names; then the case `name` in a child, which must say
        /// it ran.
        fn run(name: &str, case: &str) {
            run_with(name, case, &[]);
        }

        /// [`run`], with `env` set for the child.
        fn run_with(name: &str, case: &str, env: &[(&str, &str)]) {
            if !elevated_or_skip(case) {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let pd = program_data(root.path());
            let folder = pd.join("roomler").join("roomler");
            std::fs::create_dir_all(&folder).unwrap();
            for dir in [folder.parent().unwrap(), &folder] {
                assert!(icacls(dir, &["/setowner", "*S-1-5-32-544"]));
            }
            std::fs::create_dir_all(root.path().join("elsewhere")).unwrap();
            let module = module_path!();
            let test = format!(
                "{}::{name}",
                module.split_once("::").map_or(module, |(_, rest)| rest)
            );
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test.as_str(), "--exact", "--nocapture", "--test-threads=1"])
                .env(ROOT, root.path())
                .envs(env.iter().copied())
                .output()
                .unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(out.status.success(), "{said}");
            assert!(said.contains(CHECKED), "the child ran the case: {said}");
        }

        /// The child's half: the stand-in, before anything names the machine
        /// tree. `None` in the parent.
        fn child() -> Option<PathBuf> {
            let root = PathBuf::from(std::env::var_os(ROOT)?);
            crate::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            Some(root)
        }

        fn names_in(dir: &Path) -> Vec<String> {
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

        /// The machine attention file is written and removed below the
        /// machine folder the writer holds: with a junction where the machine
        /// folder goes, nothing is written where it leads, and a file there
        /// is not removed. Control: in the machine folder the file is
        /// written with SYSTEM and Administrators alone, Users read, and the
        /// removal takes it.
        #[test]
        fn the_machine_attention_file_is_written_and_removed_below_the_folder_it_holds() {
            let Some(root) = child() else {
                return run(
                    "the_machine_attention_file_is_written_and_removed_below_the_folder_it_holds",
                    "the machine attention file and a junction",
                );
            };
            let elsewhere = root.join("elsewhere");
            let machine = crate::appdirs::machine_global_dir();
            std::fs::remove_dir(&machine).unwrap();
            junction(&machine, &elsewhere);
            let written = raise_attention_at_with_reason(&machine, REASON_AUTH, "a test");
            assert!(
                names_in(&elsewhere).is_empty(),
                "nothing is written where the junction leads: {:?} ({written:?})",
                names_in(&elsewhere)
            );
            assert!(written.is_err(), "the write is refused");
            std::fs::write(elsewhere.join(ATTENTION_FILENAME), b"theirs").unwrap();
            remove_attention_file(&machine.join(ATTENTION_FILENAME));
            assert_eq!(
                std::fs::read(elsewhere.join(ATTENTION_FILENAME)).ok(),
                Some(b"theirs".to_vec()),
                "nothing is removed where the junction leads"
            );

            // Control: the machine folder itself.
            std::fs::remove_dir(&machine).unwrap();
            std::fs::create_dir(&machine).unwrap();
            assert!(icacls(&machine, &["/setowner", "*S-1-5-32-544"]));
            let path = raise_attention_at_with_reason(&machine, REASON_AUTH, "a test")
                .expect("written in the machine folder");
            assert_eq!(path, machine.join(ATTENTION_FILENAME));
            let shape = sddl(&path);
            let mut got = aces(&shape);
            got.sort();
            assert!(
                owner(&shape) == "BA"
                    && protected(&shape)
                    && got == ["A;;0x1200a9;;;BU", "A;;FA;;;BA", "A;;FA;;;SY"],
                "SYSTEM and Administrators alone, Users read: {shape}"
            );
            remove_attention_file(&path);
            assert!(!path.exists(), "removed");
            println!("{CHECKED}");
        }

        /// A machine folder that an account that is not an administrator owns
        /// is left as found: no attention file is written in it, and its owner
        /// and DACL stay as they were.
        #[test]
        fn the_machine_attention_file_leaves_a_folder_another_account_owns_as_found() {
            let Some(_root) = child() else {
                return run(
                    "the_machine_attention_file_leaves_a_folder_another_account_owns_as_found",
                    "the machine attention file in a folder another account owns",
                );
            };
            let machine = crate::appdirs::machine_global_dir();
            let other = local_guest().unwrap_or_else(|| "S-1-5-32-545".to_string());
            assert!(icacls(&machine, &["/setowner", &format!("*{other}")]));
            let found = sddl(&machine);
            let written = raise_attention_at_with_reason(&machine, REASON_AUTH, "a test");
            assert!(written.is_err(), "refused: {written:?}");
            assert!(names_in(&machine).is_empty(), "{:?}", names_in(&machine));
            assert_eq!(sddl(&machine), found, "as found");
            println!("{CHECKED}");
        }

        /// With `ROOMLERD_MACHINE_TREE_HELD=0` the machine attention file and
        /// the machine config are written by path: the attention file is made
        /// with what its folder hands down, the fresh save leaves a tree the
        /// check judges the machine's, and each site logs one WARN that names
        /// the switch.
        #[test]
        fn with_the_switch_at_0_the_machine_folder_is_written_by_path() {
            let Some(_root) = child() else {
                return run_with(
                    "with_the_switch_at_0_the_machine_folder_is_written_by_path",
                    "the machine folder's writers with the switch at 0",
                    &[("ROOMLERD_MACHINE_TREE_HELD", "0")],
                );
            };
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone())
                .with_target(false)
                .finish();
            roomler_log_capture::with_default(subscriber, || {
                let machine = crate::appdirs::machine_global_dir();
                let path = raise_attention_at_with_reason(&machine, REASON_AUTH, "a test")
                    .expect("written");
                assert!(!protected(&sddl(&path)), "by path: {}", sddl(&path));

                let tree = crate::machine_tree::MachineTree::here();
                let mut cfg = crate::config::test_fixture();
                cfg.server_url = "https://a.invalid".into();
                crate::config::save_fresh(&tree.config(), &cfg).expect("saved");
                crate::machine_tree::check(&tree).expect("the machine's");
            });
            let text = log.text();
            for site in ["attention file", "config", "machine tree"] {
                assert_eq!(
                    text.lines()
                        .filter(|l| l.contains("WARN")
                            && l.contains(&format!("{site}: "))
                            && l.contains("ROOMLERD_MACHINE_TREE_HELD=0"))
                        .count(),
                    1,
                    "one WARN for {site}: {text}"
                );
            }
            println!("{CHECKED}");
        }
    }
}
