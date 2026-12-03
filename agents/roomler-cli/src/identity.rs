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
//! **The binding.** Beside the id the file keeps a hash of each fact the OS
//! gives about the machine the id was made on ([`machine_facts`]), by the
//! fact's name. An enrollment that finds a file one of whose facts differs (a
//! copied or restored profile, a renamed clone) makes a new id. A fact this
//! machine does not have hashes as empty, so a machine that never had one
//! keeps its id. A fact that could not be read this time is left out of the
//! comparison, and nothing is written after such a read: an id is made only
//! when every fact was read.
//!
//! **Fail-open.** An id file that cannot be read or written means no
//! `instance_id` in the request: the client enrolls as an older client does,
//! and says why. `ROOMLER_TUNNEL_INSTANCE_ID=0` turns the id off the same way.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use roomler_node_core::machine::MacHardware;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::TunnelConfig;

/// A fact the binding hashes, by its name: `Ok` with its value, empty when
/// this machine has none, or `Err` with why it could not be read this time
/// (R4838's finding 2).
type Fact = (&'static str, Result<String, String>);

/// The tag the binding is hashed under, as `machine-id(5)` asks of any use of
/// the machine id: another product hashing the same facts gets another value,
/// and a later rule (`v2`) never matches a `v1` file.
const BINDING_TAG: &str = "roomler/tunnel-client-instance/v1";

/// What an enrollment says when it goes ahead without the client's own id.
const WITHOUT_ID: &str = "Enrolling without this client's own id, as an older client does";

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
    // The kill switch. Only `0` turns it off; the wizard drops the variable
    // when it runs elevated (`distrusted_variable`).
    let switch_on = std::env::var("ROOMLER_TUNNEL_INSTANCE_ID").as_deref() != Ok("0");
    ids_with(
        config_path,
        crate::cli::derive_machine_id(machine_name),
        switch_on,
        machine_facts,
    )
}

/// [`enroll_ids`] with what it reads from the system handed in: the switch,
/// and the facts of the machine it runs on, which are read only when the
/// switch is on. A test sets no variable and reads no machine.
fn ids_with(
    config_path: &Path,
    machine_id: String,
    switch_on: bool,
    facts: impl FnOnce() -> Vec<Fact>,
) -> EnrollIds {
    let mut ids = EnrollIds {
        machine_id,
        instance_id: None,
        made_new: false,
        notes: Vec::new(),
    };
    if !switch_on {
        ids.notes
            .push(format!("{WITHOUT_ID}: ROOMLER_TUNNEL_INSTANCE_ID=0."));
        return ids;
    }
    let file = id_file_path(config_path);
    // Each fact read, hashed under its name, and each that could not be read
    // this time, named with why (R4838's finding 2).
    let mut read = BTreeMap::new();
    let mut unread = Vec::new();
    for (name, value) in facts() {
        match value {
            Ok(value) => {
                read.insert(name.to_string(), fact_hash(name, &value));
            }
            Err(why) => unread.push(format!("{name} ({why})")),
        }
    }
    let unread = unread.join(", ");
    let replaced = match std::fs::read_to_string(&file) {
        // Only the facts read are compared: one that could not be read is
        // skipped, never hashed as empty.
        Ok(text) => match parse_id_file(&text) {
            Some(_) if read.is_empty() && !unread.is_empty() => {
                ids.notes.push(format!(
                    "{WITHOUT_ID}: none of this machine's facts could be read ({unread}), so {} \
                     cannot be checked.",
                    file.display()
                ));
                return ids;
            }
            Some(kept)
                if read
                    .iter()
                    .all(|(name, hash)| kept.bound_to.get(name) == Some(hash)) =>
            {
                ids.instance_id = Some(kept.instance_id);
                return ids;
            }
            Some(_) => format!(
                "{} was made on another machine, or before this machine was renamed",
                file.display()
            ),
            None => format!(
                "{} does not hold an id this client can read",
                file.display()
            ),
        },
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => {
            ids.notes.push(format!(
                "{WITHOUT_ID}: {} could not be read ({e}).",
                file.display()
            ));
            return ids;
        }
    };
    // A new id is bound to every fact, so it is made, and its file written,
    // only when every fact was read: the next enrollment that reads them all
    // makes it. A file from elsewhere is not sent either way.
    if !unread.is_empty() {
        let first = if replaced.is_empty() {
            String::new()
        } else {
            format!("{replaced}, and ")
        };
        ids.notes.push(format!(
            "{WITHOUT_ID}: {first}this machine's {unread} could not be read, so no id is made \
             this time."
        ));
        return ids;
    }
    let instance_id = match fresh_id() {
        Ok(id) => id,
        Err(e) => {
            ids.notes
                .push(format!("{WITHOUT_ID}: the OS gave no random bytes ({e})."));
            return ids;
        }
    };
    let kept = IdFile {
        instance_id,
        bound_to: read,
    };
    if let Err(e) = write_id_file(&file, &kept) {
        ids.notes.push(format!(
            "{WITHOUT_ID}: {} could not be written ({e:#}).",
            file.display()
        ));
        return ids;
    }
    if !replaced.is_empty() {
        ids.notes.push(format!(
            "{replaced}, so this client makes an id of its own."
        ));
    }
    ids.instance_id = Some(kept.instance_id);
    ids.made_new = true;
    ids
}

/// The id file: the id, and the hash of each fact of the machine it was made
/// on, by the fact's name ([`fact_hash`]).
#[derive(Serialize, Deserialize)]
struct IdFile {
    instance_id: String,
    bound_to: BTreeMap<String, String>,
}

/// The id file's text, or `None` when it is not one: a value of another shape
/// is replaced, as a missing one is.
fn parse_id_file(text: &str) -> Option<IdFile> {
    let file: IdFile = toml::from_str(text).ok()?;
    (lower_hex(&file.instance_id, 32) && file.bound_to.values().all(|hash| lower_hex(hash, 64)))
        .then_some(file)
}

fn lower_hex(s: &str, len: usize) -> bool {
    s.len() == len && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// 128 bits from the OS's random source, as 32 lowercase hex.
fn fresh_id() -> Result<String, String> {
    use rand::TryRngCore as _;
    let mut bytes = [0u8; 16];
    rand::rngs::OsRng
        .try_fill_bytes(&mut bytes)
        .map_err(|e| e.to_string())?;
    Ok(hex::encode(bytes))
}

/// Owner-only and atomic, as the config is written
/// ([`crate::config::write_private_atomic`]).
fn write_id_file(file: &Path, kept: &IdFile) -> anyhow::Result<()> {
    if let Some(parent) = file.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let text = toml::to_string(kept)?;
    crate::config::write_private_atomic(file, text.as_bytes())
}

/// SHA-256 of [`BINDING_TAG`], the fact's name and its value, each followed
/// by a 0 byte, as 64 lowercase hex. It stays on the machine: the server
/// never sees it.
fn fact_hash(name: &str, value: &str) -> String {
    let mut h = Sha256::new();
    for part in [BINDING_TAG, name, value] {
        h.update(part.as_bytes());
        h.update([0u8]);
    }
    hex::encode(h.finalize())
}

/// The facts the binding hashes, read from the OS and never from the
/// environment, each as a [`Fact`]: empty when this machine has none, an
/// error when it could not be read this time.
///
/// - Linux: `gethostname(3)`, and `/etc/machine-id` (else
///   `/var/lib/dbus/machine-id`; [`machine_id_from`]).
/// - macOS: the root half's facts (`read_mac_hardware`; [`mac_facts`]): the
///   `IOPlatformUUID`, and on a virtual Mac the permanent `en0` address.
///   Never the host name, which follows the network.
/// - Windows: the computer name, of the type the setup wizard pre-fills as a
///   device's name, and the `MachineGuid` (`read_windows_facts`).
fn machine_facts() -> Vec<Fact> {
    #[cfg(target_os = "linux")]
    {
        let host = roomler_node_core::machine::hostname().map_err(|e| e.to_string());
        let machine_id = machine_id_from(&[
            Path::new("/etc/machine-id"),
            Path::new("/var/lib/dbus/machine-id"),
        ]);
        vec![("host-name", host), ("machine-id", machine_id)]
    }
    #[cfg(target_os = "macos")]
    {
        mac_facts(roomler_node_core::machine::read_mac_hardware())
    }
    #[cfg(windows)]
    {
        let facts = roomler_node_core::machine::read_windows_facts();
        vec![
            ("computer-name", facts.computer_name),
            ("machine-guid", facts.machine_guid),
        ]
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
    {
        Vec::new()
    }
}

/// The Linux machine id: the first of `paths` that holds one. A file that is
/// not there, or holds nothing, is none; any other error is a read that
/// failed, and the fact could not be read.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn machine_id_from(paths: &[&Path]) -> Result<String, String> {
    for path in paths {
        match std::fs::read_to_string(path) {
            Ok(id) if !id.trim().is_empty() => return Ok(id.trim().to_string()),
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(format!("{}: {e}", path.display())),
        }
    }
    Ok(String::new())
}

/// The macOS facts from the root half's read: a read that failed could not
/// read either fact. The `en0` address is a virtual Mac's fact only, and one
/// the read did not find there could not be read: a virtual Mac that
/// enrolls has its network on `en0`.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn mac_facts(hw: Result<MacHardware, String>) -> Vec<Fact> {
    match hw {
        Ok(hw) => {
            let en0 = if hw.virtual_machine {
                hw.link_address
                    .ok_or_else(|| "en0's address was not found".to_string())
            } else {
                Ok(String::new())
            };
            vec![("platform-uuid", Ok(hw.platform_uuid)), ("en0", en0)]
        }
        Err(e) => vec![("platform-uuid", Err(e.clone())), ("en0", Err(e))],
    }
}

/// AC5's client half: the line an answer earns, by its `keyed_by`, for a
/// request that carried an `instance_id` (`sent_instance_id`). A server older
/// than FR-159 never sends `keyed_by`, and one with its switch off answers
/// `machine_id`: either way the row was keyed the old way, and the client
/// keeps its id for the next enrollment. A request without an id is answered
/// as today, and earns nothing.
pub fn keyed_note(sent_instance_id: bool, keyed_by: Option<&str>) -> Option<String> {
    if !sent_instance_id {
        return None;
    }
    match keyed_by {
        None | Some("machine_id") => Some(
            "The server keyed this client the old way, by its machine_id: it is an older \
             server, or its instance ids are switched off. This client keeps its own id, and \
             its next enrollment against a server that reads it claims the row."
                .to_string(),
        ),
        Some(_) => None,
    }
}

/// The line a new id earns when the config it replaces held another row's
/// token: that row stays in the organization's list. It may be stale (the
/// folder that held the old id was lost), or another machine's (two
/// machines that shared a row split, and the other one kept it), so the line
/// names it and leaves the removal to the person.
///
/// `before` is the config this enrollment replaces, `now_row` the answer's
/// `tunnel_client_id`, and `keyed_by` the answer's own. The old token's `sub`
/// names its row; it is read without verifying
/// ([`crate::credential::unverified_subject`]), only to name it. The line
/// says the client enrolled with an id of its own only when the server keyed
/// it by that id (R4838's finding 7): an older server, or one with its switch
/// off, keyed it the old way.
pub fn left_behind(
    made_new: bool,
    keyed_by: Option<&str>,
    before: Option<&TunnelConfig>,
    now_row: &str,
) -> Option<String> {
    if !made_new {
        return None;
    }
    let before = before?;
    let row = crate::credential::unverified_subject(&before.tunnel_client_token)?;
    if row == now_row {
        return None;
    }
    let name = if before.machine_name.is_empty() {
        String::new()
    } else {
        format!(" \"{}\"", before.machine_name)
    };
    let enrolled = if keyed_by == Some("instance_id") {
        "This client enrolled with an id of its own"
    } else {
        "This client enrolled"
    };
    Some(format!(
        "{enrolled}, as tunnel client {now_row}. The tunnel client this config held \
         before{name} ({row}) stays in the organization's list: remove it there if no other \
         machine uses it."
    ))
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

    /// A machine, by two made-up facts, both read.
    fn machine(host: &str, id: &str) -> Vec<Fact> {
        vec![
            ("host-name", Ok(host.to_string())),
            ("machine-id", Ok(id.to_string())),
        ]
    }

    /// A read that failed this time.
    fn refused() -> Result<String, String> {
        Err("refused".to_string())
    }

    fn enroll(config: &Path, machine_id: String, facts: &[Fact]) -> EnrollIds {
        let facts = facts.to_vec();
        ids_with(config, machine_id, true, move || facts)
    }

    fn file_bytes(config: &Path) -> Vec<u8> {
        std::fs::read(id_file_path(config)).unwrap()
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

    /// FR-103's rule for the config, kept for the id: replaced through a temp
    /// file that is never left behind, and owner-only. The mode is checked on
    /// Unix; on Windows the file takes its folder's access, which this test
    /// does not read.
    #[test]
    fn the_id_file_is_replaced_atomically_and_its_unix_mode_is_owner_only() {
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
        let keyed = Some("instance_id");
        let said = left_behind(true, keyed, Some(&before), now).expect("the row left is named");
        assert!(said.contains("\"laptop\"") && said.contains(row), "{said}");
        assert_eq!(
            left_behind(true, keyed, Some(&before), row),
            None,
            "a claim"
        );
        assert_eq!(
            left_behind(false, keyed, Some(&before), now),
            None,
            "a kept id"
        );
        assert_eq!(
            left_behind(true, keyed, None, now),
            None,
            "no config before"
        );
    }

    /// R4838's finding 7: the line says the client enrolled with an id of its
    /// own only when the server keyed the row by it. Keyed the old way (an
    /// older server, or its switch off), the row left behind is still named.
    #[test]
    fn the_line_credits_the_clients_own_id_only_when_the_server_keyed_by_it() {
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
        let own = left_behind(true, Some("instance_id"), Some(&before), now).unwrap();
        assert!(
            own.contains("an id of its own") && own.contains(row),
            "{own}"
        );
        for old_way in [None, Some("machine_id"), Some("instance_id_v2")] {
            let said = left_behind(true, old_way, Some(&before), now).expect("the row is named");
            assert!(
                !said.contains("an id of its own") && said.contains(row) && said.contains(now),
                "{old_way:?}: {said}"
            );
        }
    }

    // ── R4838's finding 2: a fact that could not be read this time ─────────

    /// With a file, a failed read keeps the id and the file's bytes: the
    /// facts read still match it. With not one fact read, no id is sent,
    /// nothing is written, and the person is told why.
    #[test]
    fn a_failed_read_with_a_file_keeps_the_id_and_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let made = enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-1", "id-1"),
        );
        let before = file_bytes(&config);
        let one_unread = [
            ("host-name", Ok("host-1".to_string())),
            ("machine-id", refused()),
        ];
        let kept = enroll(&config, legacy("laptop", "unknown"), &one_unread);
        assert_eq!(kept.instance_id, made.instance_id, "{:?}", kept.notes);
        assert!(!kept.made_new && kept.notes.is_empty(), "{kept:?}");
        assert_eq!(file_bytes(&config), before, "the file was written");

        let none_read = [("host-name", refused()), ("machine-id", refused())];
        let unchecked = enroll(&config, legacy("laptop", "unknown"), &none_read);
        assert_eq!(unchecked.instance_id, None);
        assert!(
            unchecked.notes.iter().any(|n| n.contains("could be read")),
            "{:?}",
            unchecked.notes
        );
        assert_eq!(file_bytes(&config), before, "the file was written");
    }

    /// With no file, a failed read sends no id and writes no file; the next
    /// enrollment that reads every fact makes the id.
    #[test]
    fn a_failed_read_with_no_file_sends_no_id_and_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let one_unread = [
            ("host-name", Ok("host-1".to_string())),
            ("machine-id", refused()),
        ];
        let first = enroll(&config, legacy("laptop", "unknown"), &one_unread);
        assert_eq!(first.instance_id, None);
        assert_eq!(first.machine_id, legacy("laptop", "unknown"));
        assert!(!id_file_path(&config).exists(), "a file was written");
        assert!(
            first
                .notes
                .iter()
                .any(|n| n.contains("machine-id (refused) could not be read")),
            "{:?}",
            first.notes
        );
        let next = enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-1", "id-1"),
        );
        assert!(next.instance_id.is_some() && id_file_path(&config).exists());
    }

    /// A file made on another machine is still caught when one of its two
    /// facts could not be read: the other one differs. No id is sent, since
    /// one made now could not be kept, and the file is not written.
    #[test]
    fn a_file_from_another_machine_is_caught_with_one_fact_unread() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-1", "id-1"),
        );
        let before = file_bytes(&config);
        let elsewhere = [
            ("host-name", Ok("host-2".to_string())),
            ("machine-id", refused()),
        ];
        let caught = enroll(&config, legacy("laptop", "unknown"), &elsewhere);
        assert_eq!(caught.instance_id, None, "{:?}", caught.notes);
        assert!(
            caught.notes.iter().any(|n| n.contains("another machine")),
            "{:?}",
            caught.notes
        );
        assert_eq!(file_bytes(&config), before, "the file was written");
    }

    /// A fact this machine does not have hashes as empty, so a machine that
    /// never had one keeps its id; each fact is hashed under its own name.
    #[test]
    fn an_absent_fact_hashes_as_empty() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let without = machine("host-1", "");
        let made = enroll(&config, legacy("laptop", "unknown"), &without);
        let text = std::fs::read_to_string(id_file_path(&config)).unwrap();
        let file = parse_id_file(&text).expect("a well-formed file");
        assert_eq!(
            file.bound_to.get("machine-id"),
            Some(&fact_hash("machine-id", ""))
        );
        let again = enroll(&config, legacy("laptop", "unknown"), &without);
        assert_eq!(again.instance_id, made.instance_id, "{:?}", again.notes);
        let appeared = enroll(
            &config,
            legacy("laptop", "unknown"),
            &machine("host-1", "id-1"),
        );
        assert_ne!(
            appeared.instance_id, made.instance_id,
            "a new fact was missed"
        );
        assert_ne!(fact_hash("host-name", "x"), fact_hash("machine-id", "x"));
        assert!(lower_hex(&fact_hash("host-name", "x"), 64));
    }

    /// The readers tell a fact this machine does not have from one that
    /// could not be read: Linux's machine id, and the macOS facts.
    #[test]
    fn the_readers_tell_a_fact_not_there_from_one_not_read() {
        let dir = tempfile::tempdir().unwrap();
        let (etc, dbus) = (dir.path().join("etc-id"), dir.path().join("dbus-id"));
        let paths = [etc.as_path(), dbus.as_path()];
        assert_eq!(machine_id_from(&paths), Ok(String::new()), "no file");
        std::fs::write(&dbus, "abc\n").unwrap();
        assert_eq!(machine_id_from(&paths), Ok("abc".to_string()));
        std::fs::create_dir(&etc).unwrap();
        assert!(machine_id_from(&paths).is_err(), "a failed read was none");

        let mac = |virtual_machine, link_address: Option<&str>| MacHardware {
            platform_uuid: "uuid".to_string(),
            virtual_machine,
            link_address: link_address.map(str::to_string),
        };
        let read = |facts: Vec<Fact>| -> Vec<Result<String, String>> {
            facts.into_iter().map(|(_, value)| value).collect()
        };
        assert!(
            read(mac_facts(Err("ioreg".into())))
                .iter()
                .all(Result::is_err)
        );
        assert_eq!(
            read(mac_facts(Ok(mac(false, None)))),
            [Ok("uuid".to_string()), Ok(String::new())]
        );
        assert_eq!(
            read(mac_facts(Ok(mac(true, Some("aa:bb"))))),
            [Ok("uuid".to_string()), Ok("aa:bb".to_string())]
        );
        assert!(read(mac_facts(Ok(mac(true, None))))[1].is_err());
    }
}
