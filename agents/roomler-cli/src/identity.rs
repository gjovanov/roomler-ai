// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-159 P2: a tunnel client's own id, and the two ids an enrollment sends.
//!
//! Since FR-159 P1 the server keys a tunnel client's row by its `instance_id`:
//! 32 lowercase hex, made once, at random, by the client. An enrollment sends
//! it beside today's `machine_id`, the legacy hash ([`crate::cli`]), which is
//! how a row enrolled before FR-159 is found and claimed (D2). `roomler
//! enroll` and the setup wizard's tunnel role both take their two ids from
//! [`enroll_ids`].
//!
//! The id is kept in a file of its own beside the config,
//! `<config file name>.instance-id` ([`id_file_path`]), owner-only and replaced
//! atomically as the config is (D6). Not inside `config.toml`: every released
//! writer of that file replaces it whole or parses and saves it again, so an
//! older binary's next renewal would drop a key it does not know. Two config
//! files are two clients, with two ids.
//!
//! **The binding.** Beside the id the file keeps a hash of facts the OS gives
//! about the machine the id was made on ([`machine_facts`]). An enrollment
//! that finds a file bound to another machine (a copied or restored profile,
//! a renamed clone) makes a new id. A fact that cannot be read hashes as
//! empty, so a machine that never had one keeps its id.
//!
//! **Fail-open.** An id file that cannot be read or written means no
//! `instance_id` in the request: the client enrolls as an older client does,
//! and says why. `ROOMLER_TUNNEL_INSTANCE_ID=0` turns the id off the same way.

use std::path::{Path, PathBuf};

use crate::config::TunnelConfig;

/// The two ids an enrollment sends, and what the person is told about them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnrollIds {
    /// Today's hash, unchanged: every server keys by it, and a row enrolled
    /// before FR-159 is found by it.
    pub machine_id: String,
    /// This client's own id, 32 lowercase hex. `None` when the switch is off
    /// or the id file could not be read or written.
    pub instance_id: Option<String>,
    /// The id was made by this call: there was no file, or the one there was
    /// replaced. [`left_behind`] reads it with the answer.
    pub made_new: bool,
    /// Lines for the person: why there is no id, or why a new one was made.
    pub notes: Vec<String>,
}

/// The id file of the config at `config_path`: `<config file name>.instance-id`,
/// beside it.
pub fn id_file_path(config_path: &Path) -> PathBuf {
    let mut name = config_path.file_name().unwrap_or_default().to_os_string();
    name.push(".instance-id");
    config_path.with_file_name(name)
}

/// The two ids an enrollment of the config at `config_path` sends, for a
/// client named `machine_name`.
///
/// `config_path` is where the config belongs: `--config`, else
/// [`crate::config::default_config_path`]. On Windows that is the local
/// app-data folder even while a config that could not be moved yet is used
/// from the old place, so the id never follows a roaming profile to another
/// machine.
///
/// The id file is written BEFORE the request, so a request whose answer was
/// lost sends the same id when it is tried again.
pub fn enroll_ids(config_path: &Path, machine_name: &str) -> EnrollIds {
    ids_with(
        config_path,
        crate::cli::derive_machine_id(machine_name),
        true,
        String::new,
    )
}

/// FR-159 P2's seam: today's request, the legacy hash alone, and nothing
/// kept or said.
fn ids_with(
    _config_path: &Path,
    machine_id: String,
    _switch_on: bool,
    _binding: impl FnOnce() -> String,
) -> EnrollIds {
    EnrollIds {
        machine_id,
        instance_id: None,
        made_new: false,
        notes: Vec::new(),
    }
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// The seam: no binding yet.
fn binding_of(_facts: &[String]) -> String {
    String::new()
}

/// The seam: today's client says nothing of `keyed_by`.
pub fn keyed_note(_sent_instance_id: bool, _keyed_by: Option<&str>) -> Option<String> {
    None
}

/// The seam: today's client names no row it leaves.
pub fn left_behind(
    _made_new: bool,
    _before: Option<&TunnelConfig>,
    _now_row: &str,
) -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Master's legacy hash of `name` on a host whose variable reads `host`.
    fn legacy(name: &str, host: &str) -> String {
        crate::cli::legacy_machine_id(name, host, std::env::consts::OS, std::env::consts::ARCH)
    }

    /// The id the server keys the row by: the request's `instance_id`, else
    /// (an older client's request) its `machine_id`.
    fn key(ids: &EnrollIds) -> &str {
        ids.instance_id.as_deref().unwrap_or(&ids.machine_id)
    }

    /// A machine, by two made-up facts.
    fn machine(host: &str, id: &str) -> String {
        binding_of(&[host.to_string(), id.to_string()])
    }

    fn enroll(config: &Path, machine_id: String, bound_to: &str) -> EnrollIds {
        ids_with(config, machine_id, true, || bound_to.to_string())
    }

    /// One config folder, the host variable set and then not set: master's
    /// key is the legacy hash, which follows it; the client's own id does not.
    #[test]
    fn the_id_does_not_follow_the_host_variable() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let here = machine("host-1", "id-1");
        let with_it = enroll(&config, legacy("laptop", "build-host"), &here);
        let without_it = enroll(&config, legacy("laptop", "unknown"), &here);
        assert_ne!(
            with_it.machine_id, without_it.machine_id,
            "the legacy hash follows the variable, as on master"
        );
        assert_eq!(
            key(&with_it),
            key(&without_it),
            "the id followed the host variable"
        );
    }

    /// Two config files on one machine, one name and one environment: two
    /// clients, in two folders or side by side in one.
    #[test]
    fn two_config_files_on_one_machine_are_two_clients() {
        let (a, b) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let here = machine("host-1", "id-1");
        let one = enroll(
            &a.path().join("config.toml"),
            legacy("laptop", "unknown"),
            &here,
        );
        let two = enroll(
            &b.path().join("config.toml"),
            legacy("laptop", "unknown"),
            &here,
        );
        assert_ne!(key(&one), key(&two), "two folders, one id");
        let three = enroll(
            &a.path().join("work.toml"),
            legacy("laptop", "unknown"),
            &here,
        );
        assert_ne!(key(&one), key(&three), "two files in one folder, one id");
    }

    /// The typed name is the row's label, not its key.
    #[test]
    fn the_typed_name_does_not_enter_the_id() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let here = machine("host-1", "id-1");
        let first = enroll(&config, legacy("laptop", "unknown"), &here);
        let renamed = enroll(&config, legacy("work-laptop", "unknown"), &here);
        assert_eq!(key(&first), key(&renamed), "the id changed with the name");
    }

    /// A file bound to this machine is kept; one bound to another machine (a
    /// copied profile, a renamed clone) or not readable as one is replaced.
    #[test]
    fn a_file_bound_to_another_machine_is_replaced_and_one_bound_here_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let here = machine("host-1", "id-1");
        let made = enroll(&config, legacy("laptop", "unknown"), &here);
        let id = made.instance_id.clone().expect("an id is made");
        assert!(lower_hex(&id, 32), "not 32 lowercase hex: {id}");
        assert!(made.made_new && made.notes.is_empty(), "{made:?}");

        let kept = enroll(&config, legacy("laptop", "unknown"), &here);
        assert_eq!(kept.instance_id.as_deref(), Some(id.as_str()));
        assert!(!kept.made_new && kept.notes.is_empty(), "{kept:?}");

        let elsewhere = machine("host-2", "id-2");
        let replaced = enroll(&config, legacy("laptop", "unknown"), &elsewhere);
        let other = replaced.instance_id.clone().expect("a new id is made");
        assert_ne!(other, id, "the id followed the folder to another machine");
        assert!(replaced.made_new, "{replaced:?}");
        assert!(
            replaced.notes.iter().any(|n| n.contains("another machine")),
            "{:?}",
            replaced.notes
        );
        let kept_there = enroll(&config, legacy("laptop", "unknown"), &elsewhere);
        assert_eq!(kept_there.instance_id.as_deref(), Some(other.as_str()));

        std::fs::write(id_file_path(&config), "instance_id = \"not-an-id\"\n").unwrap();
        let unread = enroll(&config, legacy("laptop", "unknown"), &elsewhere);
        let fresh = unread.instance_id.clone().expect("a new id is made");
        assert!(lower_hex(&fresh, 32) && fresh != other, "{unread:?}");
        assert!(unread.made_new && !unread.notes.is_empty(), "{unread:?}");
    }

    /// A file that cannot be read or written: no `instance_id`, the request
    /// goes on with today's hash, and the person is told why.
    #[test]
    fn an_id_file_that_cannot_be_read_or_written_means_no_id_and_says_why() {
        let dir = tempfile::tempdir().unwrap();
        let here = machine("host-1", "id-1");

        // Cannot be read: a folder stands where the file goes.
        let config = dir.path().join("config.toml");
        std::fs::create_dir(id_file_path(&config)).unwrap();
        let unread = enroll(&config, legacy("laptop", "unknown"), &here);
        assert_eq!(unread.instance_id, None);
        assert_eq!(unread.machine_id, legacy("laptop", "unknown"));
        let named = id_file_path(&config).display().to_string();
        assert!(
            unread.notes.iter().any(|n| n.contains(&named)),
            "{:?}",
            unread.notes
        );
        assert!(id_file_path(&config).is_dir(), "it is left as it was");

        // Cannot be written: a file stands where the folder goes.
        std::fs::write(dir.path().join("blocked"), b"").unwrap();
        let blocked = dir.path().join("blocked").join("config.toml");
        let unwritten = enroll(&blocked, legacy("laptop", "unknown"), &here);
        assert_eq!(unwritten.instance_id, None);
        assert!(!unwritten.notes.is_empty(), "{unwritten:?}");

        // Where it can be written, there is an id.
        let control = enroll(
            &dir.path().join("ok").join("config.toml"),
            legacy("laptop", "unknown"),
            &here,
        );
        assert!(control.instance_id.is_some(), "{control:?}");
    }

    /// FR-103's rule for the config, kept for the id: owner-only, and
    /// replaced through a temp file that is never left behind.
    #[test]
    fn the_id_file_is_owner_only_and_replaced_atomically() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-1", "id-1"),
        );
        enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-2", "id-2"),
        );
        let left: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(left, ["config.toml.instance-id"], "no temp file is left");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(id_file_path(&config))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600, "owner-only, got {mode:o}");
        }
    }

    /// `ROOMLER_TUNNEL_INSTANCE_ID=0`: no id file is read or made, and the
    /// request carries no `instance_id`.
    #[test]
    fn the_switch_off_sends_no_id_and_makes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let off = ids_with(&config, legacy("laptop", "unknown"), false, || {
            panic!("the machine is read with the switch off")
        });
        assert_eq!(off.instance_id, None);
        assert!(!id_file_path(&config).exists());
        assert!(
            off.notes
                .iter()
                .any(|n| n.contains("ROOMLER_TUNNEL_INSTANCE_ID=0")),
            "{:?}",
            off.notes
        );
        let on = enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-1", "id-1"),
        );
        assert!(on.instance_id.is_some() && id_file_path(&config).exists());
    }

    /// AC5's client half: an answer without `keyed_by` was keyed the old way.
    #[test]
    fn an_answer_without_keyed_by_was_keyed_the_old_way() {
        assert!(keyed_note(true, None).is_some(), "an older server");
        assert!(
            keyed_note(true, Some("machine_id")).is_some(),
            "P1's switch off"
        );
        assert_eq!(keyed_note(true, Some("instance_id")), None);
        assert_eq!(keyed_note(false, None), None, "a request without an id");
    }

    /// A new id names the row the old token was for, unless the answer is
    /// that same row (a claim).
    #[test]
    fn a_new_id_names_the_client_it_leaves_behind() {
        let row = "6650a1b2c3d4e5f6a7b8c9d0";
        let now = "6650ffffffffffffffffffff";
        let before = TunnelConfig {
            server_url: "https://example.invalid".to_string(),
            tunnel_client_token: crate::credential::shaped_token(
                serde_json::json!({ "sub": row, "exp": 1 }),
            ),
            machine_name: "laptop".to_string(),
            allow_plaintext_server: false,
        };
        let said = left_behind(true, Some(&before), now).expect("the row left is named");
        assert!(said.contains("\"laptop\"") && said.contains(row), "{said}");
        assert_eq!(left_behind(true, Some(&before), row), None, "a claim");
        assert_eq!(left_behind(false, Some(&before), now), None, "a kept id");
        assert_eq!(left_behind(true, None, now), None, "no config before");
    }

    /// Each fact is hashed apart from the next, and a fact that cannot be
    /// read hashes as empty.
    #[test]
    fn the_binding_hashes_each_fact_apart_and_an_unread_one_as_empty() {
        let b = machine("host", "id");
        assert!(lower_hex(&b, 64), "not 64 lowercase hex: {b}");
        assert_eq!(b, machine("host", "id"));
        assert_ne!(machine("ab", ""), machine("a", "b"));
        assert_ne!(machine("host", ""), b);
        assert_eq!(machine("host", ""), machine("host", ""));
    }
}
