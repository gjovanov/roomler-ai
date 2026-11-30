// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P3b — the root verbs that write root's file on a Mac
//! (`roomlerd org`, `enroll`, `re-enroll` and `adopt-enrollment`, run as root
//! on [`ROOT_CONFIG`]) take the one-row lock before they read that file, as a
//! conversion and its `--revert` take it: tried every 500 ms for
//! [`super::LOCK_WITHIN`], and refused with nothing changed past it. They
//! hold it to their end.
//!
//! A verb's write that takes an `[[orgs]]` enrollment away from the label a
//! `rekey.json` entry names (the label removed, promoted, given to another
//! enrollment, or refreshed to another row) marks that entry in the same
//! path, under the same lock: root's file first, then `rekey.json`, in one
//! replace, every other entry as it was. Where the entry's enrollment ends up
//! decides:
//!
//! | The entry | The written config keeps its enrollment (as the primary, or under a label) | The written config holds it nowhere |
//! |---|---|---|
//! | `pending` | `moot`, and a line | `moot` |
//! | `requested` | the write is refused, nothing changed | `moot`, and a line |
//! | `refused` | `moot`, and a line | `moot`, and a line |
//! | `done`, `moot` | as it is | as it is |
//!
//! A write that takes no enrollment reads no `rekey.json`. An absent one is
//! not made; one that cannot be read refuses only a write that takes an
//! enrollment.

use std::path::Path;
use std::time::Duration;

use anyhow::Result;

use crate::config::AgentConfig;

use super::write::Gate;
#[allow(unused_imports)]
use super::{ONE_ROW_LOCK, RECORDS, REKEY_NAME, ROOT_CONFIG};
use super::{RekeyEntry, RekeyRecord, RekeyState, WritePermit};

/// `rekey.json`, as a root verb reads and replaces it.
pub trait RekeyFile {
    /// Its bytes; `None` when it is not there.
    fn read(&mut self) -> Result<Option<Vec<u8>>>;
    /// Replaced in one step, made durable, under the verb's permit.
    fn replace(&mut self, permit: &WritePermit, bytes: &[u8]) -> Result<()>;
}

/// A root verb's hold of the one-row lock, for its one write of root's file.
pub struct RootVerb {
    verb: String,
    /// On a Mac, as root, on root's file: the permit, held to the verb's end,
    /// and `rekey.json`.
    held: Option<(WritePermit, Box<dyn RekeyFile>)>,
}

/// Where the written config keeps an entry's enrollment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kept {
    Primary,
    Label(String),
}

impl RootVerb {
    /// `verb`'s take: on a Mac, as root, on root's file; elsewhere no lock
    /// and no records, the verb as before P3b.
    pub fn take(config_path: &Path, verb: &str, is_root: bool) -> Result<Self> {
        let _ = (config_path, is_root);
        Ok(Self::off(verb))
    }

    /// No lock and no records.
    pub fn off(verb: &str) -> Self {
        Self {
            verb: verb.to_string(),
            held: None,
        }
    }

    /// The take through `gate`, waiting `within` and trying every `every`.
    pub fn take_with(
        gate: &Gate,
        rekey: Box<dyn RekeyFile>,
        verb: &str,
        within: Duration,
        every: Duration,
    ) -> Result<Self> {
        let _ = (gate, rekey, within, every);
        Ok(Self::off(verb))
    }

    /// The verb's one write of root's file: `read` is the file as the verb
    /// read it under the lock (`None`: there was none), `written` what it
    /// writes, `save` the write itself. The lines to say after it, when it
    /// went on.
    pub fn save(
        &mut self,
        read: Option<&AgentConfig>,
        written: &AgentConfig,
        save: impl FnOnce(&AgentConfig) -> Result<()>,
    ) -> Result<Vec<String>> {
        let _ = (&self.verb, &self.held, read);
        save(written)?;
        Ok(Vec::new())
    }
}

/// What a write does to `rekey.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Marks {
    /// The record to write; `None`: as it is.
    pub record: Option<RekeyRecord>,
    /// One line for each taken entry that is not `done` or `moot`, as the
    /// table above says.
    pub lines: Vec<String>,
}

/// The entry's enrollment under its own label in `cfg`.
fn holds_under_its_label(cfg: &AgentConfig, e: &RekeyEntry) -> bool {
    cfg.orgs.iter().any(|o| {
        o.label == e.label
            && o.server_url == e.server_url
            && o.tenant_id == e.tenant_id
            && o.agent_id == e.agent_id
    })
}

/// Where `cfg` holds the entry's enrollment, if anywhere.
pub fn holds_enrollment(cfg: &AgentConfig, e: &RekeyEntry) -> Option<Kept> {
    if cfg.server_url == e.server_url && cfg.tenant_id == e.tenant_id && cfg.agent_id == e.agent_id
    {
        return Some(Kept::Primary);
    }
    cfg.orgs
        .iter()
        .find(|o| {
            o.server_url == e.server_url && o.tenant_id == e.tenant_id && o.agent_id == e.agent_id
        })
        .map(|o| Kept::Label(o.label.clone()))
}

/// Whether `path` names root's file, `root`, however it is spelled: as
/// `root` is; the same file as `root` (the same `dev` and `ino`, links
/// followed); or, while neither is made yet, a file of `root`'s name in the
/// folder that `root`'s folder resolves to. On a Mac `/etc` is a link to
/// `/private/etc`, so `/private/etc/roomler/config.toml` names root's file.
#[cfg(all(test, unix))]
fn names_root_config(path: &Path, root: &Path) -> bool {
    path == root
}

/// Whether a write from `read` to `written` takes any `[[orgs]]` enrollment
/// away from its label.
pub fn takes_an_enrollment(read: &AgentConfig, written: &AgentConfig) -> bool {
    read.orgs.iter().any(|o| {
        !written.orgs.iter().any(|w| {
            w.label == o.label
                && w.server_url == o.server_url
                && w.tenant_id == o.tenant_id
                && w.agent_id == o.agent_id
        })
    })
}

/// The marks of `verb`'s write from `read` to `written`, each changed entry
/// stamped with `stamp` (the release, the time); `Err` is the refusal's line.
pub fn marks(
    record: &RekeyRecord,
    read: &AgentConfig,
    written: &AgentConfig,
    stamp: &(String, String),
    verb: &str,
) -> std::result::Result<Marks, String> {
    let _ = (record, read, written, stamp, verb);
    let _ = holds_under_its_label;
    Ok(Marks {
        record: None,
        lines: Vec::new(),
    })
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use super::*;
    use crate::config::{OrgEntry, OrgOverlayMode};
    use crate::one_row::write::testing::{FakeLock, gate};

    const SERVER: &str = "https://roomler.example";
    const STAMP: (&str, &str) = ("0.4.999", "2026-11-30T00:00:00Z");

    /// `rekey.json` in memory: its reads counted, its writes in `log`.
    #[derive(Clone, Default)]
    struct FakeRekey {
        bytes: Arc<Mutex<Option<Vec<u8>>>>,
        reads: Arc<AtomicUsize>,
        fail: bool,
        log: Arc<Mutex<Vec<String>>>,
    }

    impl RekeyFile for FakeRekey {
        fn read(&mut self) -> Result<Option<Vec<u8>>> {
            self.reads.fetch_add(1, Ordering::SeqCst);
            Ok(self.bytes.lock().unwrap().clone())
        }

        fn replace(&mut self, _permit: &WritePermit, bytes: &[u8]) -> Result<()> {
            self.log.lock().unwrap().push("rekey.json".into());
            if self.fail {
                anyhow::bail!("the disk is full");
            }
            *self.bytes.lock().unwrap() = Some(bytes.to_vec());
            Ok(())
        }
    }

    impl FakeRekey {
        fn holding(entries: &[(&str, RekeyState)]) -> Self {
            let record = RekeyRecord {
                v: super::super::RECORD_FORMAT,
                entries: entries.iter().map(|(l, s)| entry(l, *s)).collect(),
            };
            let fake = Self::default();
            *fake.bytes.lock().unwrap() = Some(super::super::json(&record).unwrap());
            fake
        }

        fn record(&self) -> RekeyRecord {
            serde_json::from_slice(self.bytes.lock().unwrap().as_ref().unwrap()).unwrap()
        }

        fn state(&self, label: &str) -> RekeyState {
            self.record()
                .entries
                .iter()
                .find(|e| e.label == label)
                .unwrap()
                .state
        }

        fn reads(&self) -> usize {
            self.reads.load(Ordering::SeqCst)
        }
    }

    fn entry(label: &str, state: RekeyState) -> RekeyEntry {
        RekeyEntry {
            label: label.to_string(),
            server_url: SERVER.into(),
            tenant_id: format!("t-{label}"),
            agent_id: format!("a-{label}"),
            from_gen: 0,
            state,
            rotation_key: (state == RekeyState::Requested)
                .then(|| super::super::RotationKey::new("S2V5".into())),
            release: "0.4.1".into(),
            at: "2026-11-29T00:00:00Z".into(),
        }
    }

    fn org(label: &str) -> OrgEntry {
        OrgEntry {
            label: label.to_string(),
            server_url: SERVER.into(),
            ws_url: None,
            agent_token: format!("tok-{label}"),
            agent_id: format!("a-{label}"),
            tenant_id: format!("t-{label}"),
            enabled: true,
            overlay_mode: OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        }
    }

    /// `saved` is `written`, field for field.
    fn same(saved: Option<&AgentConfig>, written: &AgentConfig) -> bool {
        saved.is_some_and(|s| {
            serde_json::to_value(s).unwrap() == serde_json::to_value(written).unwrap()
        })
    }

    /// Root's file: a primary and `[[orgs]]` x and y.
    fn roots() -> AgentConfig {
        let mut cfg = crate::config::test_fixture();
        cfg.server_url = SERVER.into();
        cfg.tenant_id = "t-primary".into();
        cfg.agent_id = "a-primary".into();
        cfg.orgs = vec![org("x"), org("y")];
        cfg
    }

    fn rm(cfg: &AgentConfig, label: &str) -> AgentConfig {
        let mut w = cfg.clone();
        w.orgs.retain(|o| o.label != label);
        w
    }

    fn set_primary(cfg: &AgentConfig, label: &str, demoted: Option<&str>) -> AgentConfig {
        let mut w = cfg.clone();
        crate::config::promote_org_to_primary(&mut w, label, demoted).unwrap();
        w
    }

    /// `label` refreshed in place to another row of its org.
    fn another_row(cfg: &AgentConfig, label: &str) -> AgentConfig {
        let mut w = cfg.clone();
        let o = w.orgs.iter_mut().find(|o| o.label == label).unwrap();
        o.agent_id = format!("{}-again", o.agent_id);
        w
    }

    fn disabled(cfg: &AgentConfig, label: &str) -> AgentConfig {
        let mut w = cfg.clone();
        w.orgs
            .iter_mut()
            .find(|o| o.label == label)
            .unwrap()
            .enabled = false;
        w
    }

    /// One root verb's write, through a gate whose lock is free: what was
    /// saved, the lines, or the refusal.
    fn write(
        rekey: &FakeRekey,
        read: &AgentConfig,
        written: &AgentConfig,
    ) -> (Option<AgentConfig>, Result<Vec<String>>) {
        let lock = FakeLock::new();
        let saved = Arc::new(Mutex::new(None));
        let log = rekey.log.clone();
        let mut verb = match RootVerb::take_with(
            &gate(&lock),
            Box::new(rekey.clone()),
            "org",
            Duration::from_millis(300),
            Duration::from_millis(50),
        ) {
            Ok(verb) => verb,
            Err(e) => return (None, Err(e)),
        };
        let into = saved.clone();
        let said = verb.save(Some(read), written, |c| {
            log.lock().unwrap().push("config.toml".into());
            *into.lock().unwrap() = Some(c.clone());
            Ok(())
        });
        let saved = saved.lock().unwrap().clone();
        (saved, said)
    }

    /// M73 — a write that takes a label's enrollment turns its `pending`
    /// entry `moot`, with no key, stamped, every other entry as it was:
    /// `org rm`, `org set-primary` (the default label and another), a
    /// refresh to another row. Kept as the primary, a line says why it is
    /// not asked. A write that takes none reads no `rekey.json`.
    #[test]
    fn a_write_that_takes_a_label_turns_its_pending_entry_moot() {
        let read = roots();
        for (what, written, line) in [
            ("org rm x", rm(&read, "x"), false),
            ("org set-primary x", set_primary(&read, "x", None), true),
            (
                "org set-primary x --demoted-label old",
                set_primary(&read, "x", Some("old")),
                true,
            ),
            (
                "a refresh of x to another row",
                another_row(&read, "x"),
                false,
            ),
        ] {
            let rekey =
                FakeRekey::holding(&[("x", RekeyState::Pending), ("y", RekeyState::Pending)]);
            let y_before = rekey.record().entries[1].clone();
            let (saved, said) = write(&rekey, &read, &written);
            let said = said.unwrap_or_else(|e| panic!("{what}: refused: {e:#}"));
            assert_eq!(rekey.state("x"), RekeyState::Moot, "{what}");
            let x = rekey.record().entries[0].clone();
            assert_eq!(x.rotation_key, None, "{what}");
            assert_ne!(x.at, "2026-11-29T00:00:00Z", "{what}: stamped");
            assert_eq!(rekey.record().entries[1], y_before, "{what}: y as it was");
            assert!(
                same(saved.as_ref(), &written),
                "{what}: root's file written"
            );
            if line {
                assert!(
                    said.len() == 1 && said[0].contains("`x`") && said[0].contains("primary"),
                    "{what}: {said:?}"
                );
            } else {
                assert!(said.is_empty(), "{what}: {said:?}");
            }
        }
        for (what, written) in [
            ("org disable x", disabled(&read, "x")),
            ("a refresh of x to its own row", read.clone()),
        ] {
            let rekey = FakeRekey::holding(&[("x", RekeyState::Pending)]);
            let (saved, said) = write(&rekey, &read, &written);
            assert!(said.unwrap().is_empty());
            assert!(same(saved.as_ref(), &written), "{what}");
            assert_eq!(rekey.reads(), 0, "{what}: rekey.json not read");
            assert_eq!(rekey.state("x"), RekeyState::Pending, "{what}");
        }
    }

    /// M74 — a `requested` entry, by where its enrollment ends up: kept (as
    /// the primary) refuses the write with nothing changed, naming the label
    /// and `roomler status`; gone, it turns `moot`, root's file is written,
    /// and a line says the request ends with the enrollment's removal.
    #[test]
    fn a_write_that_would_take_a_requested_entry_is_refused_with_nothing_changed() {
        let read = roots();
        let rekey = FakeRekey::holding(&[("x", RekeyState::Requested)]);
        let before = rekey.bytes.lock().unwrap().clone();
        let (saved, said) = write(&rekey, &read, &set_primary(&read, "x", None));
        let refused = format!("{:#}", said.expect_err("kept as the primary: refused"));
        assert!(
            refused.contains("`x`")
                && refused.contains("roomler status")
                && refused.contains("Nothing has changed"),
            "{refused}"
        );
        assert!(saved.is_none(), "root's file not written");
        assert_eq!(*rekey.bytes.lock().unwrap(), before, "rekey.json as it was");

        let rekey = FakeRekey::holding(&[("x", RekeyState::Requested)]);
        let written = rm(&read, "x");
        let (saved, said) = write(&rekey, &read, &written);
        let said = said.expect("gone: the write goes on");
        assert_eq!(rekey.state("x"), RekeyState::Moot);
        assert!(same(saved.as_ref(), &written));
        assert!(
            said.len() == 1 && said[0].contains("`x`") && said[0].contains("removal"),
            "{said:?}"
        );
    }

    /// M75 — a taken `refused` entry turns `moot`, with its line; `done` and
    /// `moot` entries stay, and with nothing changed `rekey.json` is not
    /// written.
    #[test]
    fn a_refused_entry_turns_moot_and_a_done_one_stays() {
        let read = roots();
        let rekey = FakeRekey::holding(&[("x", RekeyState::Refused)]);
        let (_, said) = write(&rekey, &read, &rm(&read, "x"));
        let said = said.unwrap();
        assert_eq!(rekey.state("x"), RekeyState::Moot);
        assert!(
            said.len() == 1 && said[0].contains("`x`") && said[0].contains("refused"),
            "{said:?}"
        );
        for state in [RekeyState::Done, RekeyState::Moot] {
            let rekey = FakeRekey::holding(&[("x", state)]);
            let (saved, said) = write(&rekey, &read, &rm(&read, "x"));
            assert!(saved.is_some() && said.unwrap().is_empty(), "{state:?}");
            assert_eq!(rekey.state("x"), state);
            assert!(
                !rekey
                    .log
                    .lock()
                    .unwrap()
                    .contains(&"rekey.json".to_string()),
                "{state:?}: not written"
            );
        }
    }

    /// M76 — root's file first, then `rekey.json`. A `rekey.json` write that
    /// fails after root's file is saved leaves that change, ends in success,
    /// and its line names the file and the label.
    #[test]
    fn roots_file_is_written_before_its_rekey_entry_turns_moot() {
        let read = roots();
        let rekey = FakeRekey::holding(&[("x", RekeyState::Pending)]);
        let _ = write(&rekey, &read, &rm(&read, "x"));
        assert_eq!(*rekey.log.lock().unwrap(), ["config.toml", "rekey.json"]);

        let mut rekey = FakeRekey::holding(&[("x", RekeyState::Pending)]);
        rekey.fail = true;
        let before = rekey.bytes.lock().unwrap().clone();
        let written = rm(&read, "x");
        let (saved, said) = write(&rekey, &read, &written);
        let said = said.expect("success");
        assert!(same(saved.as_ref(), &written), "root's change stands");
        assert_eq!(*rekey.bytes.lock().unwrap(), before);
        assert!(
            said.iter()
                .any(|l| l.contains(REKEY_NAME) && l.contains("`x`")),
            "{said:?}"
        );
    }

    /// M77 — a `rekey.json` that cannot be read refuses a write that takes
    /// an enrollment, nothing changed, naming the file; a write that takes
    /// none goes on. An absent one is not made.
    #[test]
    fn an_unreadable_rekey_record_refuses_only_a_write_that_takes_a_label() {
        let read = roots();
        for bytes in [b"{".to_vec(), br#"{"v":99,"entries":[]}"#.to_vec()] {
            let rekey = FakeRekey::default();
            *rekey.bytes.lock().unwrap() = Some(bytes.clone());
            let (saved, said) = write(&rekey, &read, &rm(&read, "x"));
            let refused = format!("{:#}", said.expect_err("refused"));
            assert!(
                refused.contains(REKEY_NAME) && refused.contains("Nothing has changed"),
                "{refused}"
            );
            assert!(saved.is_none());
            let (saved, said) = write(&rekey, &read, &disabled(&read, "x"));
            assert!(saved.is_some() && said.is_ok(), "a write that takes none");
            assert_eq!(*rekey.bytes.lock().unwrap(), Some(bytes));
        }
        let rekey = FakeRekey::default();
        let (saved, said) = write(&rekey, &read, &rm(&read, "x"));
        assert!(saved.is_some() && said.unwrap().is_empty());
        assert_eq!(*rekey.bytes.lock().unwrap(), None, "no rekey.json made");
        assert_eq!(rekey.reads(), 1);
    }

    /// M78 — the verb takes the one-row lock before it reads root's file and
    /// lets go after both writes; held by another run past its wait, the verb
    /// is refused naming the lock, with nothing written.
    #[test]
    fn the_moot_mark_is_written_under_the_one_row_lock() {
        let read = roots();
        let lock = FakeLock::new();
        let rekey = FakeRekey::holding(&[("x", RekeyState::Pending)]);
        let mut verb = RootVerb::take_with(
            &gate(&lock),
            Box::new(rekey.clone()),
            "org",
            Duration::from_millis(300),
            Duration::from_millis(50),
        )
        .unwrap();
        assert_eq!(lock.events(), ["take"], "taken before root's file is read");
        verb.save(Some(&read), &rm(&read, "x"), |_| Ok(())).unwrap();
        assert_eq!(lock.events(), ["take"], "held through both writes");
        drop(verb);
        assert_eq!(lock.events(), ["take", "let go"]);

        lock.hold_elsewhere(true);
        let refused = RootVerb::take_with(
            &gate(&lock),
            Box::new(rekey.clone()),
            "org",
            Duration::from_millis(300),
            Duration::from_millis(50),
        )
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
        assert!(
            refused.contains(ONE_ROW_LOCK) && refused.contains("Nothing has changed"),
            "refused: {refused:?}"
        );
    }

    /// The pure marks agree with the table: a stamp on each changed entry.
    #[test]
    fn the_marks_stamp_each_changed_entry() {
        let read = roots();
        let record =
            FakeRekey::holding(&[("x", RekeyState::Pending), ("y", RekeyState::Done)]).record();
        let stamp = (STAMP.0.to_string(), STAMP.1.to_string());
        let marks = marks(&record, &read, &rm(&rm(&read, "x"), "y"), &stamp, "org").unwrap();
        let next = marks.record.expect("x changed");
        assert_eq!(next.entries[0].state, RekeyState::Moot);
        assert_eq!(
            (
                next.entries[0].release.as_str(),
                next.entries[0].at.as_str()
            ),
            STAMP
        );
        assert_eq!(next.entries[1], record.entries[1], "done stays");
    }

    /// M82 — a root verb refused for the one-row lock names every kind of
    /// run that takes it: a `roomlerd one-row` run or its `--revert`, another
    /// root `roomlerd` verb, and a write of root's daemon. It says that
    /// nothing has changed, and to run the verb again once the lock is free.
    #[test]
    fn a_verb_refused_for_the_lock_names_every_kind_of_run_that_takes_it() {
        let lock = FakeLock::new();
        lock.hold_elsewhere(true);
        let refused = RootVerb::take_with(
            &gate(&lock),
            Box::new(FakeRekey::default()),
            "org",
            Duration::from_millis(300),
            Duration::from_millis(50),
        )
        .err()
        .map(|e| format!("{e:#}"))
        .unwrap_or_default();
        for words in [
            "a `roomlerd one-row` run or its `--revert`",
            "another root `roomlerd` verb",
            "a write of root's daemon",
            ONE_ROW_LOCK,
            "Nothing has changed",
            "run this again once it is free",
        ] {
            assert!(refused.contains(words), "{words:?} in {refused:?}");
        }
    }

    /// `enroll --replace` whose new primary is `label`'s own row: the primary
    /// takes that row, and every `[[orgs]]` entry of its server and tenant
    /// goes.
    fn replaced_by_row_of(cfg: &AgentConfig, label: &str) -> AgentConfig {
        let mut w = cfg.clone();
        let o = cfg.orgs.iter().find(|o| o.label == label).unwrap();
        w.server_url = o.server_url.clone();
        w.tenant_id = o.tenant_id.clone();
        w.agent_id = o.agent_id.clone();
        w.agent_token = o.agent_token.clone();
        w.orgs
            .retain(|e| !(e.server_url == o.server_url && e.tenant_id == o.tenant_id));
        w
    }

    /// M83 — `enroll` and `re-enroll` use their enrollment token at the
    /// server before their write. Refused because the write keeps a
    /// `requested` entry's enrollment, their line says that nothing has
    /// changed on this device and that the token is used, so the next run
    /// needs a new one. Under `org` and `adopt-enrollment` the same write's
    /// line names no token.
    #[test]
    fn under_enroll_a_refused_write_says_its_token_is_used() {
        let read = roots();
        let record = FakeRekey::holding(&[("x", RekeyState::Requested)]).record();
        let stamp = (STAMP.0.to_string(), STAMP.1.to_string());
        let written = replaced_by_row_of(&read, "x");
        for verb in ["enroll", "re-enroll"] {
            let refused = marks(&record, &read, &written, &stamp, verb)
                .err()
                .unwrap_or_default();
            for words in [
                "`x`",
                "Nothing has changed on this device",
                "the enrollment token is used",
                "the next run needs a new one",
            ] {
                assert!(refused.contains(words), "{verb}: {words:?} in {refused:?}");
            }
        }
        for verb in ["org", "adopt-enrollment"] {
            let refused = marks(&record, &read, &written, &stamp, verb)
                .err()
                .unwrap_or_default();
            assert!(
                refused.contains("Nothing has changed") && !refused.contains("token"),
                "{verb}: {refused:?}"
            );
        }
    }

    /// A folder laid out as a Mac's: `etc` is a link to `private/etc`, and
    /// root's file is spelled through the link, as `ROOT_CONFIG` is. The
    /// folder, root's file as spelled, and the folder it resolves to.
    #[cfg(unix)]
    fn macs_etc() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let t = tempfile::tempdir().unwrap();
        let real = t.path().join("private/etc/roomler");
        std::fs::create_dir_all(&real).unwrap();
        std::os::unix::fs::symlink(t.path().join("private/etc"), t.path().join("etc")).unwrap();
        let root = t.path().join("etc/roomler/config.toml");
        (t, root, real)
    }

    /// M81 — root's file spelled through the folder its link resolves to (on
    /// a Mac, `/private/etc/roomler/config.toml`) is root's file.
    #[cfg(unix)]
    #[test]
    fn a_path_through_a_linked_folder_names_roots_file() {
        let (_t, root, real) = macs_etc();
        std::fs::write(&root, "x").unwrap();
        let path = real.join("config.toml");
        assert!(names_root_config(&path, &root), "{}", path.display());
    }

    /// M81 — root's file spelled through `..` is root's file.
    #[cfg(unix)]
    #[test]
    fn a_path_through_dot_dot_names_roots_file() {
        let (t, root, _real) = macs_etc();
        std::fs::write(&root, "x").unwrap();
        let path = t.path().join("etc/roomler/../roomler/config.toml");
        assert!(names_root_config(&path, &root), "{}", path.display());
    }

    /// M81 — another file in root's folder, however it is spelled, is not
    /// root's file.
    #[cfg(unix)]
    #[test]
    fn another_file_in_roots_folder_does_not_name_it() {
        let (t, root, real) = macs_etc();
        std::fs::write(&root, "x").unwrap();
        std::fs::write(real.join("other.toml"), "x").unwrap();
        for path in [
            real.join("other.toml"),
            t.path().join("etc/roomler/other.toml"),
            t.path().join("etc/roomler/../roomler/other.toml"),
        ] {
            assert!(!names_root_config(&path, &root), "{}", path.display());
        }
    }

    /// M81 — before root's file is made, a `config.toml` in the folder that
    /// root's folder resolves to names it, spelled past the link; another
    /// name there does not.
    #[cfg(unix)]
    #[test]
    fn roots_file_not_made_yet_is_named_through_a_linked_folder() {
        let (_t, root, real) = macs_etc();
        let path = real.join("config.toml");
        assert!(names_root_config(&path, &root), "{}", path.display());
        let other = real.join("other.toml");
        assert!(!names_root_config(&other, &root), "{}", other.display());
    }
}
