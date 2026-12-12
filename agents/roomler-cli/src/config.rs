// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! On-disk config for `roomler`.
//!
//! Mirrors `roomlerd`'s pattern: TOML file at the platform-specific
//! per-user config dir, populated by `roomler enroll` and read
//! by `forward` / `run` / `diagnose`. Env vars `ROOMLER_TUNNEL_SERVER`
//! and `ROOMLER_TUNNEL_TOKEN` override the file when both are set, so
//! CI / smoke tests don't need to drop a real file.
//!
//! FR-159 D6: on Windows the config is kept in the local app-data folder,
//! beside the client's own id ([`crate::identity`]). One found in the old
//! place, the roaming app-data folder, is moved there once
//! ([`settled_config`]).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

/// The config's file name, in either of its places.
const CONFIG_FILE: &str = "config.toml";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TunnelConfig {
    /// Base URL of the Roomler API (no trailing slash needed,
    /// e.g. `https://roomler.ai`). Used to derive the WS URL by
    /// rewriting the scheme to `wss://` and appending `/ws`.
    pub server_url: String,

    /// Long-lived `TunnelClient` JWT (audience = `tunnel-client`).
    /// Issued by `POST /api/tunnel-client/enroll` in exchange for
    /// the operator's `TunnelEnrollment` token.
    pub tunnel_client_token: String,

    /// Optional friendly name for diagnostics. Mirrors the agent's
    /// `machine_name`; populated by `enroll --name`.
    #[serde(default)]
    pub machine_name: String,

    /// FR-101 P1b — keep a plaintext `server_url` as written. Without it a
    /// remote `http://` URL is read as `https://`
    /// (`roomler_ai_remote_control::server_url`), so the token renewal, the
    /// self-update and the tunnel's socket all go over TLS. For a lab whose
    /// server serves no TLS; loopback is never promoted. The environment form
    /// is `ROOMLER_TUNNEL_ALLOW_PLAINTEXT=1`.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub allow_plaintext_server: bool,
}

impl TunnelConfig {
    /// FR-101 P1b — read `server_url` over TLS unless the owner kept
    /// plaintext; say so when it changed. Called by [`load`] on both of its
    /// paths, the file and the environment.
    fn secure_server_url(&mut self) {
        let s = roomler_ai_remote_control::server_url::secure(
            &self.server_url,
            self.allow_plaintext_server,
        );
        if s.promoted {
            tracing::warn!(
                was = %self.server_url,
                now = %s.url,
                "a plaintext server URL is read as TLS; set allow_plaintext_server = true \
                 (or ROOMLER_TUNNEL_ALLOW_PLAINTEXT=1) to keep plaintext"
            );
            self.server_url = s.url;
        }
    }
}

/// FR-101 P1b — the server URL an enrollment posts its token to and saves:
/// a remote `http://` is `https://`, as the agent's enrollment does, so the
/// token travels over TLS; loopback is left alone, and there is no plaintext
/// escape. Shared by `roomler enroll` and the setup wizard's tunnel role.
pub fn enrollment_server_url(raw: &str) -> String {
    let secured = roomler_ai_remote_control::server_url::secure(raw, false);
    if secured.promoted {
        tracing::warn!(
            original = %raw,
            "upgrading http:// to https:// — enrollment tokens must travel over TLS"
        );
    }
    secured.url.trim_end_matches('/').to_string()
}

// RETIRED-NAME-ANCHOR(4): ProjectDirs segment holding the ENROLLED credential on
// tunnel-only hosts.
/// Resolve the default per-user config path: where the config belongs, and
/// where [`load`] and [`save`] find it once [`settled_config`] has run.
///
/// - Windows (FR-159 D6): `%LOCALAPPDATA%\roomler\roomler-tunnel\config\config.toml`,
///   in the machine's local app-data folder, which does not roam
///   (`ProjectDirs::config_local_dir()`). A config found in the old place, the
///   same file in the roaming `%APPDATA%` (`config_dir()`), is moved here once.
/// - macOS: `~/Library/Application Support/ai.roomler.roomler-tunnel/config.toml`
///   (`ProjectDirs::config_dir()`).
/// - Linux (#3866): `roomler-tunnel/config.toml` in this account's own config
///   folder (`appdirs::own_folders`): root's own beneath `/root` for a root
///   command, whatever `HOME` it was given, and `$XDG_CONFIG_HOME` or
///   `~/.config` for a person's, the folder `ProjectDirs` names.
pub fn default_config_path() -> Result<PathBuf> {
    // RETIRED-NAME-ANCHOR(3): tunnel-only hosts keep their ENROLLED config here.
    // Renaming the segment orphans it, exactly as it would for appdirs::OLD_APP.
    // Migrating it needs the same new-then-old resolution appdirs has — P4, not a
    // drive-by. See docs/fr/FR-21.
    #[cfg(target_os = "linux")]
    let config_dir = roomler_node_core::appdirs::own_folders()
        .map(|own| own.config.join("roomler-tunnel"))
        .context("no platform config dir available for roomler-tunnel")?;
    #[cfg(windows)]
    let config_dir = tunnel_dirs()?.config_local_dir().to_path_buf();
    #[cfg(not(any(target_os = "linux", windows)))]
    let config_dir = tunnel_dirs()?.config_dir().to_path_buf();
    Ok(config_dir.join(CONFIG_FILE))
}

/// The tunnel client's `ProjectDirs`, on Windows and macOS.
#[cfg(not(target_os = "linux"))]
fn tunnel_dirs() -> Result<directories::ProjectDirs> {
    // RETIRED-NAME-ANCHOR(2): the frozen segment of `default_config_path`, which
    // both of Windows' places share.
    directories::ProjectDirs::from("ai", "roomler", "roomler-tunnel")
        .context("no platform config dir available for roomler-tunnel")
}

/// FR-159 D6: the old place of a Windows config, the same file in the roaming
/// app-data folder (`ProjectDirs::config_dir()`).
#[cfg(windows)]
fn roaming_config_path() -> Result<PathBuf> {
    Ok(tunnel_dirs()?.config_dir().join(CONFIG_FILE))
}

/// Where the config is used from, once FR-159 D6's move is settled, and what
/// the person is told about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settled {
    /// The config file to read and write.
    pub path: PathBuf,
    /// Said at info: the config moved, or a copy an earlier move left was
    /// removed.
    pub moved: Option<String>,
    /// Said as a warning: a move that could not be made, or a config in the
    /// old place that is not used.
    pub warning: Option<String>,
}

/// [`default_config_path`], once a Windows config left in the old place has
/// been moved there (FR-159 D6), with what the move said.
///
/// The move is tried once per process, before anything reads or writes the
/// config or the id, and its lines are logged then. When it cannot be made,
/// the old place is used for this run and the move is tried again at the next
/// start. `ROOMLER_TUNNEL_CONFIG_MOVE=0` turns the move off
/// ([`settle_unless_off`]). Linux and macOS keep their paths: there it is
/// [`default_config_path`].
pub fn settled_config() -> Result<Settled> {
    #[cfg(windows)]
    {
        static SETTLED: std::sync::OnceLock<Option<Settled>> = std::sync::OnceLock::new();
        let settled = SETTLED.get_or_init(|| {
            let new = default_config_path().ok()?;
            let move_on = std::env::var("ROOMLER_TUNNEL_CONFIG_MOVE").as_deref() != Ok("0");
            let settled = match roaming_config_path() {
                Ok(old) => settle_unless_off(&old, &new, move_on),
                Err(_) => Settled {
                    path: new,
                    moved: None,
                    warning: None,
                },
            };
            if let Some(line) = &settled.moved {
                tracing::info!("{line}");
            }
            if let Some(line) = &settled.warning {
                tracing::warn!("{line}");
            }
            Some(settled)
        });
        if let Some(settled) = settled {
            return Ok(settled.clone());
        }
    }
    Ok(Settled {
        path: default_config_path()?,
        moved: None,
        warning: None,
    })
}

/// [`settled_config`]'s path: where [`load`], [`save`] and
/// [`save_renewed_token`] read and write when they are given none.
pub fn settled_config_path() -> Result<PathBuf> {
    settled_config().map(|settled| settled.path)
}

/// Where a config is now, moving nothing: [`default_config_path`] if one is
/// there, else, on Windows, the old place (FR-159 D6) if one is there. For a
/// probe that must change nothing, such as the setup wizard's.
pub fn found_config_path() -> Option<PathBuf> {
    let new = default_config_path().ok()?;
    if new.exists() {
        return Some(new);
    }
    #[cfg(windows)]
    {
        if let Ok(old) = roaming_config_path()
            && old.exists()
        {
            return Some(old);
        }
    }
    None
}

/// [`settle`], unless the move is turned off (`ROOMLER_TUNNEL_CONFIG_MOVE=0`,
/// `move_on` false). Then nothing is moved, copied or removed, and the config
/// is used from `new` when it holds one, else from `old`.
#[cfg_attr(not(windows), allow(dead_code))]
fn settle_unless_off(old: &Path, new: &Path, move_on: bool) -> Settled {
    if move_on {
        return settle(old, new);
    }
    settled_at(if new.is_file() { new } else { old }, None, None)
}

/// FR-159 D6: settle a config left in the old place, `old`, against the new
/// place, `new`. The new place always wins, and modification times decide
/// nothing. Nothing moves through a link, and what is not a regular file is
/// never moved or removed. Before anything in the old place is moved, copied,
/// removed or said not to be used, [`one_place`] tells whether the two are one.
///
/// | `old` | `new` | the result |
/// |---|---|---|
/// | nothing | anything | `new`, and nothing said |
/// | one place with `new`: one path, or folders that resolve to one | | `new`, nothing touched and nothing said. When the folders cannot be resolved, nothing is touched either: `new` is used when it holds a config, else `old`, and it is said |
/// | a regular file | nothing | moved: renamed, else copied (owner-only and atomic, as [`save`] writes) and then removed. When the copy cannot be made, `old` is used for this run, it is said, and the move is tried again at the next start. When the copy is made and `old` cannot be removed, it is said, and the copy is marked ([`copy_marker`]) |
/// | a regular file | a config | `new`. `old` is removed only when it is a copy: the marked bytes, unchanged, or with no mark a token byte-equal to `new`'s. A marked file whose bytes changed is not a copy, and its mark goes. Otherwise both are left, and the line that `old` is not used is said |
/// | a link or a folder | nothing | `old`, used where it is, and said |
/// | a link or a folder | a config | `new`, `old` left, and the line that it is not used said |
#[cfg_attr(not(windows), allow(dead_code))]
fn settle(old: &Path, new: &Path) -> Settled {
    let at_old = |warning: String| Settled {
        path: old.to_path_buf(),
        moved: None,
        warning: Some(warning),
    };
    let new_is_there = std::fs::symlink_metadata(new).is_ok();
    match std::fs::symlink_metadata(old) {
        Err(e) if e.kind() == ErrorKind::NotFound => settled_at(new, None, None),
        Err(_) if new_is_there => settled_at(new, None, None),
        Err(e) => at_old(format!(
            "{} could not be checked ({e}), so the tunnel client's config is not moved to {} \
             for now. The move is tried again at the next start.",
            old.display(),
            new.display()
        )),
        Ok(meta) if new_is_there => match one_place(old, new) {
            Ok(true) => settled_at(new, None, None),
            Ok(false) if meta.file_type().is_file() => both_places(old, new, OS_FILES),
            Ok(false) => settled_at(new, None, Some(not_used(old, new))),
            Err(e) => uncompared(old, new, &e),
        },
        Ok(meta) if !meta.file_type().is_file() => at_old(format!(
            "{} is a link or a folder, so it is used where it is and not moved to {}.",
            old.display(),
            new.display()
        )),
        Ok(_) => move_config(old, new, OS_FILES),
    }
}

/// R4838's finding 1: whether `old` and `new` are one file under two names:
/// one path, or one file name in folders that resolve to one folder (a link,
/// or two app-data folders set to one). Settled on that file, a move or a
/// removal of the old one's copy would remove the only config. An error when
/// a folder cannot be resolved: then the two cannot be told apart.
#[cfg_attr(not(windows), allow(dead_code))]
fn one_place(old: &Path, new: &Path) -> std::io::Result<bool> {
    if old == new {
        return Ok(true);
    }
    if old.file_name() != new.file_name() {
        return Ok(false);
    }
    let folder = |path: &Path| std::fs::canonicalize(path.parent().unwrap_or(path));
    Ok(folder(old)? == folder(new)?)
}

/// [`settle`] when [`one_place`] cannot tell: nothing is moved, copied or
/// removed. `new` is used when it holds a config, else `old`, and it is said.
#[cfg_attr(not(windows), allow(dead_code))]
fn uncompared(old: &Path, new: &Path, e: &std::io::Error) -> Settled {
    let path = if new.is_file() { new } else { old };
    Settled {
        path: path.to_path_buf(),
        moved: None,
        warning: Some(format!(
            "{} and {} could not be compared ({e}), so nothing is moved or removed for now, \
             and {} is used. The move is tried again at the next start.",
            old.display(),
            new.display(),
            path.display()
        )),
    }
}

#[cfg_attr(not(windows), allow(dead_code))]
fn settled_at(new: &Path, moved: Option<String>, warning: Option<String>) -> Settled {
    Settled {
        path: new.to_path_buf(),
        moved,
        warning,
    }
}

/// What the move does to the old place's file: rename it, or remove it. A
/// seam (R4838's finding 5), so that a test can refuse either; in use, the
/// OS's own ([`OS_FILES`]).
#[derive(Clone, Copy)]
#[cfg_attr(not(windows), allow(dead_code))]
struct MoveOps {
    rename: fn(&Path, &Path) -> std::io::Result<()>,
    remove: fn(&Path) -> std::io::Result<()>,
}

#[cfg_attr(not(windows), allow(dead_code))]
const OS_FILES: MoveOps = MoveOps {
    rename: |from, to| std::fs::rename(from, to),
    remove: |path| std::fs::remove_file(path),
};

/// [`settle`]'s move of the regular file `old` to `new`, where nothing is.
#[cfg_attr(not(windows), allow(dead_code))]
fn move_config(old: &Path, new: &Path, ops: MoveOps) -> Settled {
    let moved = Some(format!(
        "Moved the tunnel client's config from {} to {}, the local app-data folder, which \
         does not roam.",
        old.display(),
        new.display()
    ));
    let failed = |e: &dyn std::fmt::Display| Settled {
        path: old.to_path_buf(),
        moved: None,
        warning: Some(format!(
            "The tunnel client's config stays at {} for now: it could not be moved to {} \
             ({e}). The move is tried again at the next start.",
            old.display(),
            new.display()
        )),
    };
    if let Some(parent) = new.parent()
        && let Err(e) = std::fs::create_dir_all(parent)
    {
        return failed(&e);
    }
    // R4838's finding 1, with the new folder there: nothing in the old place
    // is touched before the two are known to be two.
    match one_place(old, new) {
        Ok(false) => {}
        Ok(true) => return settled_at(new, None, None),
        Err(e) => return uncompared(old, new, &e),
    }
    if (ops.rename)(old, new).is_ok() {
        return settled_at(new, moved, None);
    }
    // A rename fails across volumes (a redirected folder) and on a file held
    // open: a copy and then a removal make the same move.
    let bytes = match std::fs::read(old) {
        Ok(bytes) => bytes,
        // Gone meanwhile: another start moved it, or it was deleted.
        Err(e) if e.kind() == ErrorKind::NotFound => return settled_at(new, None, None),
        Err(e) => return failed(&e),
    };
    if let Err(e) = write_private_atomic(new, &bytes) {
        return failed(&e);
    }
    match remove_copy(old, new, &bytes, ops) {
        Ok(_) => settled_at(new, moved, None),
        Err(warning) => settled_at(new, moved, Some(warning)),
    }
}

/// [`settle`] when both places hold a config: `new` is used, and `old` is
/// removed only when it is a copy of `new`: the bytes a removal that failed
/// marked ([`copy_marker`]), or a config with `new`'s token byte for byte.
#[cfg_attr(not(windows), allow(dead_code))]
fn both_places(old: &Path, new: &Path, ops: MoveOps) -> Settled {
    let read = std::fs::read(old);
    let marker = copy_marker(new);
    if let Ok(marked) = std::fs::read_to_string(&marker) {
        match &read {
            Ok(bytes) if marked.trim() == digest(bytes) => {
                return copy_removed(old, new, bytes, ops);
            }
            // Other bytes (a writer from before P2): the mark goes, and the
            // rule for two configs decides.
            Ok(_) => {
                let _ = std::fs::remove_file(&marker);
            }
            // Not read this time: the mark is kept for the next start.
            Err(_) => {}
        }
    }
    // An unreadable or empty token counts as another client's.
    let token = |raw: &[u8], path: &Path| {
        let cfg = parse(std::str::from_utf8(raw).ok()?, path).ok()?;
        Some(cfg.tunnel_client_token).filter(|token| !token.is_empty())
    };
    let is = std::fs::read(new).ok().and_then(|raw| token(&raw, new));
    match read {
        Ok(bytes) if is.is_some() && token(&bytes, old) == is => {
            copy_removed(old, new, &bytes, ops)
        }
        // Gone meanwhile: nothing is left to settle.
        Err(e) if e.kind() == ErrorKind::NotFound => settled_at(new, None, None),
        _ => settled_at(new, None, Some(not_used(old, new))),
    }
}

/// [`both_places`]' removal of `old`, a copy of `new` whose bytes are
/// `bytes`, and what is said of it.
#[cfg_attr(not(windows), allow(dead_code))]
fn copy_removed(old: &Path, new: &Path, bytes: &[u8], ops: MoveOps) -> Settled {
    match remove_copy(old, new, bytes, ops) {
        Ok(true) => settled_at(
            new,
            Some(format!(
                "Removed {}, a copy of {} that an earlier move left.",
                old.display(),
                new.display()
            )),
            None,
        ),
        Ok(false) => settled_at(new, None, None),
        Err(warning) => settled_at(new, None, Some(warning)),
    }
}

/// Remove `old`, a copy of `new` whose bytes are `bytes`: `Ok(true)` once it
/// is removed, `Ok(false)` when it was gone, and either way its mark goes.
/// When it cannot be removed, its hash is kept beside `new` ([`copy_marker`])
/// and the warning is returned.
#[cfg_attr(not(windows), allow(dead_code))]
fn remove_copy(old: &Path, new: &Path, bytes: &[u8], ops: MoveOps) -> Result<bool, String> {
    let marker = copy_marker(new);
    let removed = match (ops.remove)(old) {
        Ok(()) => true,
        Err(e) if e.kind() == ErrorKind::NotFound => false,
        Err(e) => {
            let _ = write_private_atomic(&marker, format!("{}\n", digest(bytes)).as_bytes());
            return Err(format!(
                "{} could not be removed ({e}). It is a copy of {}, and it is removed at the \
                 next start.",
                old.display(),
                new.display()
            ));
        }
    };
    let _ = std::fs::remove_file(&marker);
    Ok(removed)
}

/// R4838's finding 8: the mark of a copy that is left in the old place
/// because its removal failed, `<config file name>.old-copy` beside `new`. It
/// holds the copy's hash, so that a later start still knows that file for a
/// copy after `new` has changed (a renewed token), and removes it while its
/// bytes are unchanged.
#[cfg_attr(not(windows), allow(dead_code))]
fn copy_marker(new: &Path) -> PathBuf {
    let mut name = new.file_name().unwrap_or_default().to_os_string();
    name.push(".old-copy");
    new.with_file_name(name)
}

/// The SHA-256 of `bytes`, in lowercase hex.
#[cfg_attr(not(windows), allow(dead_code))]
fn digest(bytes: &[u8]) -> String {
    use sha2::{Digest as _, Sha256};
    hex::encode(Sha256::digest(bytes))
}

/// The line for what the old place holds when it is not used, said once per
/// start until the person deletes one of the two: the next start then
/// settles the one that is left, as if it had been alone.
#[cfg_attr(not(windows), allow(dead_code))]
fn not_used(old: &Path, new: &Path) -> String {
    format!(
        "{old} is not used: this tunnel client uses {new}. Delete {old} to keep using {new}, \
         or delete {new} to use {old} instead.",
        old = old.display(),
        new = new.display(),
    )
}

/// The config at `path`, read best-effort: `None` when there is none or it
/// does not parse. For what an enrollment replaces (FR-159), never for
/// connecting: [`load`] says why a config cannot be used.
pub fn read_file(path: &Path) -> Option<TunnelConfig> {
    let raw = std::fs::read_to_string(path).ok()?;
    parse(&raw, path).ok()
}

/// Parse a tunnel config, saying where it stopped and nothing of the file (#3086):
/// a `toml` error quotes the line it stopped at, and its message can quote a
/// value. The file holds the client's token, and `main` prints a returned error
/// whole, so the parser's error ends here with no source to reach. The one message
/// kept is the schema's word for a key it wanted, which no file can put there.
/// The daemon's config has its own (`roomler_node_core::config`), and this crate
/// does not depend on that one.
fn parse(raw: &str, path: &Path) -> Result<TunnelConfig> {
    toml::from_str(raw).map_err(|e: toml::de::Error| {
        let mut said = format!("parsing tunnel config {}: TOML parse error", path.display());
        if let Some(before) = e.span().and_then(|span| raw.get(..span.start)) {
            let line = before.matches('\n').count() + 1;
            let column = before.rsplit('\n').next().unwrap_or("").chars().count() + 1;
            said.push_str(&format!(" at line {line}, column {column}"));
        }
        if let Some(field) = e
            .message()
            .strip_prefix("missing field `")
            .and_then(|rest| rest.strip_suffix('`'))
            && field
                .chars()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            said.push_str(&format!(": missing field `{field}`"));
        }
        anyhow::anyhow!(said)
    })
}

/// Load config from `path` (or [`settled_config_path`]). Env-var overrides
/// short-circuit the file read when BOTH `ROOMLER_TUNNEL_SERVER` and
/// `ROOMLER_TUNNEL_TOKEN` are set — useful for CI / smoke tests where
/// dropping a file is more friction than setting two env vars.
pub fn load(path: Option<PathBuf>) -> Result<TunnelConfig> {
    if let (Ok(server), Ok(token)) = (
        std::env::var("ROOMLER_TUNNEL_SERVER"),
        std::env::var("ROOMLER_TUNNEL_TOKEN"),
    ) {
        let mut cfg = TunnelConfig {
            server_url: server,
            tunnel_client_token: token,
            machine_name: std::env::var("ROOMLER_TUNNEL_NAME").unwrap_or_default(),
            allow_plaintext_server: std::env::var("ROOMLER_TUNNEL_ALLOW_PLAINTEXT")
                .is_ok_and(|v| v == "1"),
        };
        cfg.secure_server_url();
        return Ok(cfg);
    }

    let resolved = match path {
        Some(p) => p,
        None => settled_config_path()?,
    };
    if !resolved.exists() {
        bail!(
            "tunnel-client config not found at {}. Run `roomler enroll --server <url> --token <jwt> --name <label>` first.",
            resolved.display()
        );
    }
    let s = std::fs::read_to_string(&resolved)
        .with_context(|| format!("reading tunnel config {}", resolved.display()))?;
    let mut cfg = parse(&s, &resolved)?;
    cfg.secure_server_url();
    if cfg.tunnel_client_token.is_empty() {
        bail!(
            "tunnel-client config at {} has empty tunnel_client_token. Re-run `roomler enroll`.",
            resolved.display()
        );
    }
    Ok(cfg)
}

/// Is the config coming from `ROOMLER_TUNNEL_SERVER` + `ROOMLER_TUNNEL_TOKEN`
/// rather than a file? Then [`load`] never reads one, and nothing may be
/// saved to one on its behalf.
pub fn from_environment() -> bool {
    std::env::var("ROOMLER_TUNNEL_SERVER").is_ok() && std::env::var("ROOMLER_TUNNEL_TOKEN").is_ok()
}

/// Persist `cfg` to `path` (or [`settled_config_path`]). Creates the parent
/// directory if absent. Idempotent overwrite.
///
/// FR-103 — atomic and private: a crash mid-write leaves the previous file,
/// never a torn one holding half a credential, and the file is owner-only
/// (`0600` on Unix; on Windows the per-user profile directory's ACL). It
/// holds a long-lived token.
pub fn save(cfg: &TunnelConfig, path: Option<&Path>) -> Result<PathBuf> {
    let target = match path {
        Some(p) => p.to_path_buf(),
        None => settled_config_path()?,
    };
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating tunnel config dir {}", parent.display()))?;
    }
    let serialised = toml::to_string_pretty(cfg).context("serialising tunnel config")?;
    write_private_atomic(&target, serialised.as_bytes())
        .with_context(|| format!("writing tunnel config {}", target.display()))?;
    Ok(target)
}

/// FR-103 — save a renewed token, compare-and-swap: only while the file still
/// holds `renewed_from`. A file holding a different token was re-enrolled
/// meanwhile (`roomler enroll`), and its token wins: nothing is written and
/// an error says why. Every other field is kept as the FILE has it.
pub fn save_renewed_token(
    cfg: &TunnelConfig,
    renewed_from: &str,
    path: Option<&Path>,
) -> Result<()> {
    let target = match path {
        Some(p) => p.to_path_buf(),
        None => settled_config_path()?,
    };
    let current = std::fs::read_to_string(&target)
        .with_context(|| format!("reading tunnel config {}", target.display()))?;
    let mut on_disk = parse(&current, &target)?;
    if on_disk.tunnel_client_token != renewed_from {
        bail!(
            "{} was re-enrolled while the token was being renewed; keeping its token",
            target.display()
        );
    }
    on_disk.tunnel_client_token = cfg.tunnel_client_token.clone();
    save(&on_disk, Some(&target)).map(|_| ())
}

/// Write `bytes` to `target` through an owner-only temp file beside it,
/// synced, then renamed over the target.
pub(crate) fn write_private_atomic(target: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write as _;
    let tmp = {
        let mut name = target.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".tmp-{}", std::process::id()));
        target.with_file_name(name)
    };
    // A leftover from a crashed run of the same pid would fail `create_new`.
    let _ = std::fs::remove_file(&tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        opts.mode(0o600);
    }
    let written = (|| -> std::io::Result<()> {
        let mut f = opts.open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written.and_then(|()| std::fs::rename(&tmp, target)) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e.into());
    }
    Ok(())
}

/// Convert `server_url` into the WS URL the agent dials. Honours
/// `http://` → `ws://` and `https://` → `wss://`. Trims any trailing
/// slash so we don't end up with `//ws`.
pub fn derive_ws_url(server_url: &str) -> Result<String> {
    let trimmed = server_url.trim_end_matches('/');
    let ws = if let Some(rest) = trimmed.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = trimmed.strip_prefix("http://") {
        format!("ws://{rest}")
    } else if trimmed.starts_with("ws://") || trimmed.starts_with("wss://") {
        trimmed.to_string()
    } else {
        bail!("server_url must be http(s):// or ws(s)://, got {server_url}");
    };
    Ok(format!("{ws}/ws"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(token: &str) -> TunnelConfig {
        TunnelConfig {
            server_url: "https://example.invalid".to_string(),
            tunnel_client_token: token.to_string(),
            machine_name: "box".to_string(),
            allow_plaintext_server: false,
        }
    }

    /// FR-103 — the save leaves no temp file behind and, on Unix, an
    /// owner-only file: it holds a long-lived token.
    #[test]
    fn save_is_atomic_and_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        save(&cfg("tok-1"), Some(&path)).unwrap();
        save(&cfg("tok-2"), Some(&path)).unwrap();
        assert_eq!(
            load(Some(path.clone())).unwrap().tunnel_client_token,
            "tok-2"
        );
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left.len(), 1, "no temp file left behind: {left:?}");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "owner-only, got {mode:o}");
        }
    }

    /// FR-103 — a renewed token is saved only over the token it renewed: a
    /// file re-enrolled meanwhile keeps its own, and every other field stays
    /// as the file has it.
    #[test]
    fn a_renewed_token_never_overwrites_a_re_enrollment() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut on_disk = cfg("old");
        on_disk.machine_name = "named-on-disk".to_string();
        save(&on_disk, Some(&path)).unwrap();

        save_renewed_token(&cfg("renewed"), "old", Some(&path)).unwrap();
        let after = load(Some(path.clone())).unwrap();
        assert_eq!(after.tunnel_client_token, "renewed");
        assert_eq!(after.machine_name, "named-on-disk");

        save(&cfg("re-enrolled"), Some(&path)).unwrap();
        let err = save_renewed_token(&cfg("renewed-again"), "renewed", Some(&path)).unwrap_err();
        assert!(err.to_string().contains("re-enrolled"), "{err:#}");
        assert_eq!(load(Some(path)).unwrap().tunnel_client_token, "re-enrolled");
    }

    /// #3086 — `main` returns this error, so the terminal gets its whole chain,
    /// and a `toml` error quotes the line it stopped at, or the value itself:
    /// a typo on `tunnel_client_token` printed the token. Both readers of the
    /// file, each in every form the error can be printed.
    #[test]
    fn a_config_that_does_not_parse_prints_no_value() {
        // Shaped like a token, and not one. Built at run time, because the secret
        // scanner reads a literal of this shape as a live credential.
        let segment = |word: &str| format!("eyJ{}", word.repeat(3));
        let t = [
            segment("notreal"),
            segment("alsofake"),
            "nosignature".repeat(2),
        ]
        .join(".");
        let head = "server_url = \"https://example.invalid\"\nmachine_name = \"box\"\n";
        let shapes = [
            (
                "an unterminated string",
                format!("tunnel_client_token = \"{t}"),
            ),
            ("no quotes at all", format!("tunnel_client_token = {t}")),
            ("a value with no key", t.clone()),
            ("an array of it", format!("tunnel_client_token = [\"{t}\"]")),
            (
                "a string where a bool belongs",
                format!("tunnel_client_token = \"x\"\nallow_plaintext_server = \"{t}\""),
            ),
        ];
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        for (shape, line) in shapes {
            std::fs::write(&path, format!("{head}{line}\n")).unwrap();
            let loaded = load(Some(path.clone())).expect_err(shape);
            let renewed = save_renewed_token(&cfg("new"), "old", Some(&path)).expect_err(shape);
            for err in [loaded, renewed] {
                for text in [format!("{err}"), format!("{err:#}"), format!("{err:?}")] {
                    assert!(
                        t.split('.').all(|part| !text.contains(part)),
                        "{shape}: the error carries a value from the file: {text}"
                    );
                }
                assert!(
                    format!("{err:#}").contains("parsing tunnel config"),
                    "{err:#}"
                );
            }
        }

        // What is left says where, and names a lost key in the schema's own word.
        std::fs::write(&path, format!("{head}tunnel_client_token = \"oops\n")).unwrap();
        let err = format!("{:#}", load(Some(path.clone())).unwrap_err());
        assert!(err.contains("line 3"), "{err}");
        std::fs::write(&path, head).unwrap();
        let err = format!("{:#}", load(Some(path.clone())).unwrap_err());
        assert!(err.contains("missing field `tunnel_client_token`"), "{err}");
    }

    #[test]
    fn derive_ws_url_https_becomes_wss() {
        assert_eq!(
            derive_ws_url("https://roomler.ai").unwrap(),
            "wss://roomler.ai/ws"
        );
    }

    #[test]
    fn derive_ws_url_strips_trailing_slash() {
        assert_eq!(
            derive_ws_url("https://roomler.ai/").unwrap(),
            "wss://roomler.ai/ws"
        );
    }

    #[test]
    fn derive_ws_url_http_becomes_ws() {
        assert_eq!(
            derive_ws_url("http://localhost:3000").unwrap(),
            "ws://localhost:3000/ws"
        );
    }

    #[test]
    fn derive_ws_url_passes_ws_through() {
        assert_eq!(
            derive_ws_url("wss://roomler.ai").unwrap(),
            "wss://roomler.ai/ws"
        );
    }

    #[test]
    fn derive_ws_url_rejects_unknown_scheme() {
        assert!(derive_ws_url("ftp://example.com").is_err());
    }

    #[test]
    fn save_then_load_roundtrips() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tunnel.toml");
        let cfg = TunnelConfig {
            server_url: "https://test.example".to_string(),
            tunnel_client_token: "test-jwt".to_string(),
            machine_name: "test-laptop".to_string(),
            allow_plaintext_server: false,
        };
        save(&cfg, Some(&path)).unwrap();
        let loaded = load(Some(path)).unwrap();
        assert_eq!(loaded.server_url, cfg.server_url);
        assert_eq!(loaded.tunnel_client_token, cfg.tunnel_client_token);
        assert_eq!(loaded.machine_name, cfg.machine_name);
    }

    /// FR-101 P1b — a saved plaintext URL to a remote host is read as TLS,
    /// so the tunnel dials `wss://`; loopback stays as written, and so does
    /// everything under the owner's escape. Tested through a file: a test
    /// that set `ROOMLER_TUNNEL_*` would race every other test here.
    #[test]
    fn a_plaintext_server_url_is_read_as_tls_unless_loopback_or_kept() {
        let tmp = tempfile::tempdir().unwrap();
        let load_with = |name: &str, server: &str, allow: bool| {
            let path = tmp.path().join(format!("{name}.toml"));
            let cfg = TunnelConfig {
                server_url: server.to_string(),
                tunnel_client_token: "jwt".to_string(),
                machine_name: String::new(),
                allow_plaintext_server: allow,
            };
            save(&cfg, Some(&path)).unwrap();
            load(Some(path)).unwrap()
        };
        let remote = load_with("remote", "http://roomler.ai", false);
        assert_eq!(remote.server_url, "https://roomler.ai");
        assert_eq!(
            derive_ws_url(&remote.server_url).unwrap(),
            "wss://roomler.ai/ws"
        );
        let local = load_with("local", "http://127.0.0.1:3000", false);
        assert_eq!(
            derive_ws_url(&local.server_url).unwrap(),
            "ws://127.0.0.1:3000/ws"
        );
        let lab = load_with("lab", "http://lab.example:3000", true);
        assert_eq!(lab.server_url, "http://lab.example:3000");
    }

    /// FR-101 P1b — `roomler enroll` and the wizard's tunnel role post the
    /// token over TLS, whatever the owner's escape says; loopback stays.
    #[test]
    fn an_enrollment_posts_its_token_over_tls() {
        assert_eq!(
            enrollment_server_url("http://roomler.ai/"),
            "https://roomler.ai"
        );
        assert_eq!(
            enrollment_server_url("HTTP:roomler.ai"),
            "https://roomler.ai"
        );
        assert_eq!(
            enrollment_server_url("https://roomler.ai/"),
            "https://roomler.ai"
        );
        assert_eq!(
            enrollment_server_url("http://127.0.0.1:3000/"),
            "http://127.0.0.1:3000"
        );
    }

    #[test]
    fn load_rejects_empty_token() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("tunnel.toml");
        let cfg = TunnelConfig {
            server_url: "https://test.example".to_string(),
            tunnel_client_token: String::new(),
            machine_name: String::new(),
            allow_plaintext_server: false,
        };
        save(&cfg, Some(&path)).unwrap();
        let err = load(Some(path)).unwrap_err();
        assert!(
            err.to_string().contains("empty tunnel_client_token"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn load_missing_file_has_helpful_error() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("nonexistent.toml");
        let err = load(Some(path)).unwrap_err();
        assert!(err.to_string().contains("roomler enroll"));
    }

    // ── FR-159 D6: the move, in a test's own folders ───────────────────────

    /// The old place and the new, as the real two are: one folder each.
    fn places() -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("Roaming").join("config").join(CONFIG_FILE);
        let new = dir.path().join("Local").join("config").join(CONFIG_FILE);
        (dir, old, new)
    }

    fn token_at(path: &Path) -> String {
        load(Some(path.to_path_buf())).unwrap().tunnel_client_token
    }

    fn nothing_said(path: &Path) -> Settled {
        Settled {
            path: path.to_path_buf(),
            moved: None,
            warning: None,
        }
    }

    /// Make `path` older by `secs`.
    fn age(path: &Path, secs: u64) {
        let file = std::fs::OpenOptions::new().write(true).open(path).unwrap();
        let then = std::time::SystemTime::now() - std::time::Duration::from_secs(secs);
        file.set_modified(then).unwrap();
    }

    /// `settled` says that what `old` holds is not used, and names it.
    fn says_not_used(settled: &Settled, old: &Path) -> bool {
        settled
            .warning
            .as_deref()
            .is_some_and(|w| w.contains(&old.display().to_string()) && w.contains("is not used"))
    }

    /// Windows keeps the config in the local app-data folder, which does not
    /// roam; the old place is the roaming one's same file.
    #[cfg(windows)]
    #[test]
    fn the_windows_config_is_kept_in_the_local_app_data_folder() {
        let dirs = tunnel_dirs().unwrap();
        let local = dirs.config_local_dir().join(CONFIG_FILE);
        let roaming = dirs.config_dir().join(CONFIG_FILE);
        assert!(local != roaming, "the two app-data folders are one");
        assert!(
            default_config_path().unwrap() == local,
            "the config is not in the local app-data folder"
        );
        assert!(
            roaming_config_path().unwrap() == roaming,
            "the old place is not the roaming folder's"
        );
    }

    /// Only the old place holds a config: it moves, no copy is left, and the
    /// next start has nothing to do.
    #[test]
    fn a_config_only_in_the_old_place_moves_and_leaves_no_copy() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new);
        assert_eq!(token_at(&new), "tok");
        assert!(!old.exists(), "a copy was left in the old place");
        assert!(
            settled.moved.is_some() && settled.warning.is_none(),
            "{settled:?}"
        );
        assert_eq!(settle(&old, &new), nothing_said(&new));
    }

    /// Only the new place holds a config: it is used, and not touched.
    #[test]
    fn a_config_already_in_the_new_place_is_left_as_it_is() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        let before = std::fs::read(&new).unwrap();
        assert_eq!(settle(&old, &new), nothing_said(&new));
        assert_eq!(std::fs::read(&new).unwrap(), before);
    }

    /// The move cannot be made: the old place's config is used for this run,
    /// and the person is told why and that it is tried again.
    #[test]
    fn a_move_that_fails_keeps_the_old_config_in_use_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join("Roaming").join(CONFIG_FILE);
        save(&cfg("tok"), Some(&old)).unwrap();
        // A file stands where the new place's folder goes.
        std::fs::write(dir.path().join("Local"), b"").unwrap();
        let new = dir.path().join("Local").join("config").join(CONFIG_FILE);
        let settled = settle(&old, &new);
        assert_eq!(settled.path, old);
        assert_eq!(token_at(&old), "tok");
        let said = settled.warning.expect("the failed move is said");
        assert!(
            said.contains(&old.display().to_string()) && said.contains("next start"),
            "{said}"
        );
    }

    /// Both places, the old one a copy of the new (a removal after the copy
    /// failed): the copy is removed.
    #[test]
    fn both_places_with_one_token_remove_the_old_copy() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        save(&cfg("tok"), Some(&old)).unwrap();
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new);
        assert!(!old.exists(), "the copy is still there");
        assert_eq!(token_at(&new), "tok");
        assert!(settled.warning.is_none(), "{settled:?}");
    }

    /// Both places, another client in the old one: both are left, the new
    /// one is used, and the old one is named.
    #[test]
    fn both_places_with_another_client_leave_both_and_say_so() {
        let (_dir, old, new) = places();
        save(&cfg("tok-new"), Some(&new)).unwrap();
        save(&cfg("tok-old"), Some(&old)).unwrap();
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new);
        assert_eq!(token_at(&old), "tok-old");
        assert_eq!(token_at(&new), "tok-new");
        assert!(says_not_used(&settled, &old), "{settled:?}");
    }

    /// An old file written after the new one changes neither answer:
    /// modification times decide nothing.
    #[test]
    fn an_old_file_newer_than_the_new_one_changes_neither_answer() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        save(&cfg("tok"), Some(&old)).unwrap();
        age(&new, 3_600);
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new);
        assert!(!old.exists(), "a copy is removed, however new it is");

        let (_dir, old, new) = places();
        save(&cfg("tok-new"), Some(&new)).unwrap();
        save(&cfg("tok-old"), Some(&old)).unwrap();
        age(&new, 3_600);
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new, "the newer old file won");
        assert_eq!(token_at(&new), "tok-new");
        assert_eq!(token_at(&old), "tok-old");
        assert!(says_not_used(&settled, &old), "{settled:?}");
    }

    /// Both places, one row, a fresh token in the old one (an older client
    /// that enrolled again): not a copy, so both are left.
    #[test]
    fn both_places_with_one_row_and_a_fresh_token_leave_both() {
        let row = "6650a1b2c3d4e5f6a7b8c9d0";
        let token = |iat: i64| {
            crate::credential::shaped_token(serde_json::json!({ "sub": row, "iat": iat }))
        };
        let (_dir, old, new) = places();
        save(&cfg(&token(1)), Some(&new)).unwrap();
        save(&cfg(&token(2)), Some(&old)).unwrap();
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new);
        assert_eq!(token_at(&old), token(2));
        assert_eq!(token_at(&new), token(1));
        assert!(says_not_used(&settled, &old), "{settled:?}");
    }

    /// An old file whose token cannot be read counts as another client's.
    #[test]
    fn an_old_config_that_cannot_be_read_counts_as_another_clients() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        std::fs::create_dir_all(old.parent().unwrap()).unwrap();
        std::fs::write(&old, "not a config [").unwrap();
        let settled = settle(&old, &new);
        assert_eq!(settled.path, new);
        assert!(old.exists(), "what could not be read was removed");
        assert!(says_not_used(&settled, &old), "{settled:?}");
    }

    /// What is not a regular file is never moved or removed: alone it is used
    /// where it is, and beside a config in the new place it is not used.
    #[test]
    fn what_is_not_a_regular_file_is_never_moved_or_removed() {
        let (_dir, old, new) = places();
        std::fs::create_dir_all(&old).unwrap();
        let alone = settle(&old, &new);
        assert_eq!(alone.path, old);
        assert!(old.is_dir() && !new.exists());
        assert!(alone.warning.is_some(), "{alone:?}");
        save(&cfg("tok"), Some(&new)).unwrap();
        let beside = settle(&old, &new);
        assert_eq!(beside.path, new);
        assert!(old.is_dir());
        assert!(says_not_used(&beside, &old), "{beside:?}");

        // A link to a config elsewhere: the link stays a link, and what it
        // names stays where it is.
        #[cfg(unix)]
        {
            let (dir, old, new) = places();
            let elsewhere = dir.path().join("elsewhere.toml");
            save(&cfg("tok"), Some(&elsewhere)).unwrap();
            std::fs::create_dir_all(old.parent().unwrap()).unwrap();
            std::os::unix::fs::symlink(&elsewhere, &old).unwrap();
            let settled = settle(&old, &new);
            assert_eq!(settled.path, old);
            let kind = std::fs::symlink_metadata(&old).unwrap().file_type();
            assert!(kind.is_symlink(), "the link was replaced");
            assert!(elsewhere.exists() && !new.exists());
        }
    }

    // ── R4838's finding 1: the old and the new place are one ───────────────

    /// One path for both places: the one config is kept, with its bytes.
    #[test]
    fn one_path_for_both_places_keeps_the_config() {
        let (_dir, _old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        let before = std::fs::read(&new).unwrap();
        assert_eq!(settle(&new, &new), nothing_said(&new));
        assert_eq!(std::fs::read(&new).unwrap(), before, "the config changed");
    }

    /// The old folder is a link to the new one: one place under two names,
    /// so the one config is kept, with its bytes.
    #[cfg(unix)]
    #[test]
    fn an_old_folder_that_links_to_the_new_one_keeps_the_config() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        let before = std::fs::read(&new).unwrap();
        let old_folder = old.parent().unwrap();
        std::fs::create_dir_all(old_folder.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(new.parent().unwrap(), old_folder).unwrap();
        assert_eq!(settle(&old, &new), nothing_said(&new));
        assert_eq!(std::fs::read(&new).unwrap(), before, "the config changed");
    }

    /// Folders that cannot be resolved: nothing is touched, the new place is
    /// used when it holds a config, else the old, and it is said.
    #[test]
    fn places_that_cannot_be_compared_are_left_as_they_are() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        let e = std::io::Error::from(ErrorKind::PermissionDenied);
        let alone = uncompared(&old, &new, &e);
        assert_eq!(alone.path, old);
        let said = alone.warning.unwrap_or_default();
        assert!(said.contains("could not be compared"), "{said}");
        save(&cfg("tok"), Some(&new)).unwrap();
        assert_eq!(uncompared(&old, &new, &e).path, new);
        assert!(old.exists() && new.exists(), "a place was touched");
    }

    /// `ROOMLER_TUNNEL_CONFIG_MOVE=0`: nothing is moved, copied or removed,
    /// and the new place is used when it holds a config, else the old.
    #[test]
    fn the_move_switched_off_moves_copies_and_removes_nothing() {
        // Only the old place: used where it is, and nothing is made.
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        let before = std::fs::read(&old).unwrap();
        assert_eq!(settle_unless_off(&old, &new, false), nothing_said(&old));
        assert_eq!(std::fs::read(&old).unwrap(), before);
        assert!(!new.parent().unwrap().exists(), "the new place was made");

        // Both places, the old one a copy that the move would remove: both kept.
        save(&cfg("tok"), Some(&new)).unwrap();
        assert_eq!(settle_unless_off(&old, &new, false), nothing_said(&new));
        assert_eq!(std::fs::read(&old).unwrap(), before, "the copy was touched");
        assert_eq!(token_at(&new), "tok");

        // Neither place: the old one, where a client from before the move looks.
        let (_dir, old, new) = places();
        assert_eq!(settle_unless_off(&old, &new, false), nothing_said(&old));

        // Switched on, the move is made.
        save(&cfg("tok"), Some(&old)).unwrap();
        assert_eq!(settle_unless_off(&old, &new, true).path, new);
        assert!(!old.exists(), "a copy was left in the old place");
    }

    // ── R4838's findings 5 and 8: a rename or a removal the OS refuses ─────

    fn refused_rename(_: &Path, _: &Path) -> std::io::Result<()> {
        Err(ErrorKind::PermissionDenied.into())
    }

    fn refused_remove(_: &Path) -> std::io::Result<()> {
        Err(ErrorKind::PermissionDenied.into())
    }

    /// A rename the OS refuses (a folder on another volume, a file held
    /// open): the move is made as a copy, and the old file is removed.
    #[test]
    fn a_refused_rename_is_made_as_a_copy_and_the_old_file_removed() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        let ops = MoveOps {
            rename: refused_rename,
            ..OS_FILES
        };
        let settled = move_config(&old, &new, ops);
        assert_eq!(settled.path, new);
        assert_eq!(token_at(&new), "tok");
        assert!(!old.exists(), "a copy was left in the old place");
        assert!(
            settled.moved.is_some() && settled.warning.is_none(),
            "{settled:?}"
        );
    }

    /// The copy is made but the old file cannot be removed: it is said, and
    /// the next start removes it.
    #[test]
    fn a_refused_removal_is_said_and_the_next_start_removes_the_copy() {
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        let refused = MoveOps {
            rename: refused_rename,
            remove: refused_remove,
        };
        let settled = move_config(&old, &new, refused);
        assert_eq!(settled.path, new);
        assert_eq!(token_at(&new), "tok");
        assert!(old.exists());
        assert!(copy_marker(&new).exists(), "the copy is not marked");
        let said = settled.warning.unwrap_or_default();
        assert!(
            said.contains(&old.display().to_string()) && said.contains("next start"),
            "{said}"
        );

        let next = settle(&old, &new);
        assert_eq!(next.path, new);
        assert!(!old.exists(), "the copy is still there");
        assert!(!copy_marker(&new).exists(), "the mark stayed");
        assert!(next.warning.is_none(), "{next:?}");
    }

    /// A renewal between the failed removal and the next start: the copy is
    /// still removed, and its mark with it. The same for a copy that a later
    /// start found and could not remove.
    #[test]
    fn a_copy_left_behind_is_removed_after_a_renewal() {
        let refused = MoveOps {
            rename: refused_rename,
            remove: refused_remove,
        };
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        assert!(move_config(&old, &new, refused).warning.is_some());
        save_renewed_token(&cfg("tok-renewed"), "tok", Some(&new)).unwrap();
        let next = settle(&old, &new);
        assert_eq!(next.path, new);
        assert!(!old.exists(), "the copy outlived the renewal");
        assert!(!copy_marker(&new).exists(), "the mark stayed");
        assert_eq!(token_at(&new), "tok-renewed");
        assert!(next.warning.is_none(), "{next:?}");

        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&new)).unwrap();
        save(&cfg("tok"), Some(&old)).unwrap();
        assert!(both_places(&old, &new, refused).warning.is_some());
        save_renewed_token(&cfg("tok-renewed"), "tok", Some(&new)).unwrap();
        assert_eq!(settle(&old, &new).path, new);
        assert!(!old.exists(), "the copy outlived the renewal");
        assert!(!copy_marker(&new).exists(), "the mark stayed");
    }

    /// The marked copy changed before the next start (a writer from before
    /// P2 enrolled there): it is left alone and said not to be used, and its
    /// mark goes.
    #[test]
    fn a_marked_copy_whose_bytes_changed_is_left_alone() {
        let refused = MoveOps {
            rename: refused_rename,
            remove: refused_remove,
        };
        let (_dir, old, new) = places();
        save(&cfg("tok"), Some(&old)).unwrap();
        assert!(move_config(&old, &new, refused).warning.is_some());
        save(&cfg("tok-other"), Some(&old)).unwrap();
        let next = settle(&old, &new);
        assert_eq!(next.path, new);
        assert_eq!(token_at(&old), "tok-other");
        assert_eq!(token_at(&new), "tok");
        assert!(says_not_used(&next, &old), "{next:?}");
        assert!(!copy_marker(&new).exists(), "the mark stayed");
    }
}
