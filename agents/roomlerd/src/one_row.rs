// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-43 P3c — `sudo roomlerd one-row`: a person's one command that makes a
//! two-row Mac one row (`docs/fr/FR-43-macos-single-enrollment.md`, "P3c — a
//! person's one command"). FR-147 P1 — root's side of it
//! (`docs/fr/FR-147-root-out-of-homes-macos.md`): a root step of ours changes
//! nothing inside a person's home. What changes there is done by that person's
//! own process, `roomlerd one-row-home <verb>` ([`crate::one_row_home`]), which
//! root starts with the person's uid and gid alone, and root keeps its records
//! in its own tree, [`RECORDS`].
//!
//! A two-row Mac has a root half (`com.roomler.daemon`, on [`ROOT_CONFIG`]) and
//! a per-user half, each with an enrollment of its own. The command takes every
//! enrollment off the people's files. One the root already holds (the same
//! server and tenant) is **retired**: its row reads offline, and a person
//! deletes it. One the root does not hold is **moved** into the root's
//! `[[orgs]]` with its token and WireGuard key unchanged, so it keeps its row.
//! The root then runs both switches (`macos_supervise_gui_worker`,
//! `macos_one_row`), and its worker, holding no enrollment, serves every org's
//! sessions (P3a, P3b).
//!
//! | Step | Root | The person's process | If it fails |
//! |---|---|---|---|
//! | Read | root, macOS, the root half enrolled and connected, a person at the console; lists `/Users`, `stat`s each entry, reads each owner's account and UUID | `read`, one per uid, in uid order, 30 s each: owners, modes and kinds, the config's and the plist's bytes, any old copy's name, and the bytes of the config an older release kept (FR-155 P2) | stops; nothing has changed. R1 to R5 refuse here |
//! | Plan | retired or moved, for each enrollment; `--dry-run` stops here | | stops; nothing has changed. An ephemeral enrollment refuses here (#4312): a person's, and the root half's where one-row would restart; `--revert` refuses an ephemeral root file before its restart |
//! | Keep | root's kept copy, `root.json`, then one folder per uid under [`RECORDS`], its `record.json` last | | puts back what it did, and stops |
//! | LaunchAgent | booted out by label | | the same |
//! | Read again | where an agent's save as it stopped moved only its own run state, that person's files kept again, `record.json` last ([`since_read`], #4097) | `read` again, for each person whose agent was booted out | the same; anything else that moved stops it here |
//! | `rekey.json` | FR-155 P3-4: one `pending` entry per moved enrollment whose token's generation reads ([`rekey_record`]) | | the same; the undo removes it first |
//! | Root's file | both switches on, moved enrollments appended to `[[orgs]]` | | the same |
//! | People's files | | `convert`, over the bytes root kept last: identity blanked, `[[orgs]]` emptied, every other key kept, the new file kept as its `.prev` too (#4184); the plist removed. A `.prev` it cannot replace stops it before the config (exit 1) | `put-back` for every person started, answered or not, but one whose process refused before any change ([`before_any_change`]) |
//! | Restart | `launchctl kickstart -k`, which ends live sessions | | puts everything back, and restarts |
//! | Verify | within 60 s: connected, the worker attached, `screen-capture` | | the same, and says what it saw |
//! | Report | each retired row, and where a person deletes it. FR-155 P3-4: then the one-row lock is let go, and within [`REKEY_WITHIN`] where each moved enrollment's new credentials stand ([`settle`]) | | |
//!
//! Root's records go only after a restart answered, so a stop part-way leaves
//! what the next `--revert` reads; an undo that could not put root's file back
//! starts no agent, keeps them all, and past the Restart step leaves the Mac
//! converted. `--revert` puts root's file back first, then each person in uid
//! order, through `put-back` from the records, or `put-back-legacy` on a Mac an
//! older release converted. One who fails is named and keeps their record, the
//! others go on, and it exits 1; when nobody's `read` answers and nothing else
//! is left, it exits 1 before it asks and restarts nothing.
//!
//! FR-155 P2 — the half `--revert` gives back holds root's current
//! credentials: before root's file goes back, each kept config takes the
//! token, WireGuard key and key epoch root's file holds for each of its
//! enrollments ([`splice_current`]: the same server host, tenant and agent
//! id), made durable first. Root keeps a spliced config again, `record.json`
//! last ([`keep_again`]); on a Mac an older release converted, the person's
//! own process writes theirs (`refresh-legacy`). P2b: root writes the spliced
//! config and its `record.json` in full to `next.json` before that keep and
//! removes it after ([`keep_spliced`]), so a stop at any point of it leaves
//! the person's folder with a `record.json` that parses or a complete
//! `next.json`, and a revert run again puts `next.json` in place before
//! anything else ([`put_next`]). With `ROOMLERD_ONE_ROW_SPLICE=0`, a revert
//! that would splice is refused before anything changes. The undo gives the
//! same splice, from root's file as it reads it before that file goes back.
//!
//! FR-155 P3 — `rekey.json` in [`RECORDS`] ([`RekeyRecord`]) is one of root's
//! records: each enrollment a conversion moved, and where root's daemon stands
//! with its new credentials. A conversion run again names it among the
//! leftovers. `--revert` reads it in its plan and is refused before anything
//! changes while an entry is `requested` ([`rekey_in_flight`]) or while it is
//! a file this release cannot read; it removes it last, after `root.json` and
//! root's kept file. `--revert` holds the one-row lock ([`ONE_ROW_LOCK`]) from
//! before its read to its end, and the conversion from before its read to its
//! report (P3-4, below), in the process that applies; a `--dry-run` takes
//! none. A run that finds the lock held waits for it [`LOCK_WITHIN`] at most,
//! then is refused with nothing changed.
//!
//! FR-155 P3-4 — the conversion writes `rekey.json` after the second read and
//! before root's file ([`rekey_record`]): one `pending` entry for each moved
//! enrollment whose token's generation reads
//! ([`crate::jwt_introspect::generation`]), named as root's file names it after
//! the move, from which root's daemon gives each its new credentials
//! ([`crate::credential_rotation`]). With `ROOMLERD_CREDENTIAL_ROTATION=0`
//! ([`Host::rekey_on`]) it writes none, and converts as before P3. Its undo
//! removes it first. Once its report is said, the conversion lets go of the
//! one-row lock, which root's daemon's looks take, and reads `Status` for
//! [`REKEY_WITHIN`] at most to say where each moved enrollment's new
//! credentials stand ([`settle`]). Nothing it reads there undoes the
//! conversion, and it ends in success either way.
//!
//! The command cannot delete a row: a device holds no user credential, and
//! `POST /api/agent/self/unenroll` refuses a permanent row on purpose. A row it
//! retires reads offline until a person deletes it, and until then `--revert`
//! puts the two rows back.
//!
//! #4379 — the root daemon's sweep, after a conversion ([`sweep`]): once the
//! daemon has run [`crate::config::CLEAN_RUN_THRESHOLD_SECS`], and only while
//! root's tree holds a conversion's records (its kept copy, `root.json` or a uid
//! folder under [`RECORDS`]), one `blank-prev` child per person, in uid order,
//! console or not. Each is handed the server and tenant of every enrollment
//! root's file holds ([`held_orgs`]) and replaces the config's `.prev` where it
//! holds one: a conversion before #4184 kept the outgoing, enrolled config
//! there, and a load restores that copy when the config does not load. One line
//! per person in [`LOG`]; a child that fails is its line, and the next person
//! goes on. No record of it is kept: the next start of the daemon asks again.
//!
//! FR-155 P4 — at the same start, past the same gate and before that sweep
//! ([`existing`]): on a converted Mac with no `rekey.json`, root's daemon
//! writes one, once and under the one-row lock, with a `pending` entry for each
//! moved enrollment root's records name: by a person's kept config, else by
//! what root's kept file does not hold. Never root's primary enrollment, nor
//! one root's kept file held. With neither kept file, a `--revert` begun, a
//! file it cannot read or `ROOMLERD_CREDENTIAL_ROTATION=0`, it records
//! nothing, and the next start looks again; with
//! `ROOMLERD_ONE_ROW_REKEY_EXISTING=0` it reads nothing.
//!
//! The planner, the refusals' lines and the spawn and bootstrap plans are pure,
//! and every effect goes through [`Host`], whose effects name no path in a home:
//! a person's take `(account, verb, stdin)`, root's a [`RootFile`]. So the
//! sequence, its undo and the revert run in tests on every platform. Only the
//! macOS host touches a real Mac.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use tunnel_core::localapi::{Credentials as StatusCredentials, DaemonInstance, NodeStatus};

use crate::config::{AgentConfig, OrgEntry, OrgOverlayMode, PRIMARY_ORG_LABEL, sanitize_org_label};
use crate::one_row_home::Verb;

/// The root half's file, as `com.roomler.daemon.plist` passes it.
pub const ROOT_CONFIG: &str = "/etc/roomler/config.toml";
/// The extension of every copy the command keeps.
pub const KEPT_EXT: &str = "pre-one-row";
/// The per-user LaunchAgent's plist, in `~/Library/LaunchAgents`.
pub const AGENT_PLIST: &str = "com.roomler.agent.plist";
/// How long the verify waits for the restarted daemon to show one row.
pub const VERIFY_WITHIN: Duration = Duration::from_secs(60);
/// How long the daemon that leaves may take to make way for the next one.
pub const RESTART_WITHIN: Duration = Duration::from_secs(30);
/// Between two reads while waiting: of the daemon's status, or of `ps` (#4092).
const POLL: Duration = Duration::from_millis(500);

/// `path` with `.pre-one-row` after it: `config.toml` → `config.toml.pre-one-row`.
pub fn kept_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".");
    name.push(KEPT_EXT);
    PathBuf::from(name)
}

/// FR-147 — root's own tree for the records of a conversion (D4): root:wheel
/// 700, each file 600.
pub const RECORDS: &str = "/etc/roomler/one-row";
/// FR-147 — the command's log, beside the daemon's.
pub const LOG: &str = "/var/log/roomler/one-row.log";
/// FR-147 — the format of root's records. A self-update can land between a
/// conversion and its revert, so a later release reads this one.
pub const RECORD_FORMAT: u32 = 1;
/// FR-155 P2b — the name of [`RootFile::Next`] in a person's folder.
pub const NEXT_NAME: &str = "next.json";
/// FR-155 P3 — the name of [`RootFile::Rekey`] in [`RECORDS`].
pub const REKEY_NAME: &str = "rekey.json";
/// FR-155 P3 — the one-row lock: `flock(LOCK_EX)` on this file, beside the
/// records' folder. `--revert` holds it from its read to its end, and the
/// conversion from its read to its report (P3-4); root's daemon takes it
/// without waiting for each look of a re-key.
pub const ONE_ROW_LOCK: &str = "/etc/roomler/one-row.lock";
/// FR-155 P3 — how long a conversion or a revert waits for the one-row lock
/// before it refuses, with nothing changed.
pub const LOCK_WITHIN: Duration = Duration::from_secs(60);
/// FR-155 P3-4 (D6) — how long the conversion waits, once its report is said
/// and the one-row lock let go, for root's daemon to give each moved
/// enrollment its new credentials.
pub const REKEY_WITHIN: Duration = Duration::from_secs(90);
/// FR-155 P3-4 (D6) — the most one `Status` read of that wait takes: the
/// bound the Mac's host gives each read (`MacHost::status`). The wait starts
/// no read that this bound could carry past [`REKEY_WITHIN`].
pub const STATUS_WITHIN: Duration = Duration::from_secs(5);
/// FR-147 — the section of the docs a refusal names where it prints no
/// command, in the package's words (`packaging/macos/postinstall:259`).
pub const INSTALL_DOC: &str =
    "docs/installation.md, section \"Which account each step of the package's script writes as\"";

/// FR-155 P3-2 — proof that this process holds the one-row lock
/// ([`ONE_ROW_LOCK`]) through an open of its own. It has no public
/// constructor: on a Mac, root's records make one as they take the lock
/// ([`crate::credential_rotation::Records::try_lock`]), and dropping it lets
/// go of the lock. What root's daemon writes for a re-key, `rekey.json` and
/// root's file, takes it.
pub struct WritePermit {
    /// The lock as it is held: let go as this drops.
    _held: Box<dyn Send + Sync>,
}

/// Hand-written: it names the permit and nothing it holds.
impl std::fmt::Debug for WritePermit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("WritePermit")
    }
}

impl WritePermit {
    /// A stand-in's permit: `held` drops as the permit does, which is how a
    /// fake lets go of its lock.
    #[cfg(test)]
    pub(crate) fn for_test(held: impl Send + Sync + 'static) -> Self {
        Self {
            _held: Box::new(held),
        }
    }

    /// FR-155 P3b — a permit that holds no lock: what [`write::Gate`] gives
    /// where no write takes the one-row lock (off a Mac's root daemon, the
    /// switch at 0) and where the lock file cannot be used. Private to this
    /// module's tree, so only a take makes a permit.
    fn unlocked() -> Self {
        Self {
            _held: Box::new(()),
        }
    }
}

/// FR-155 P3b (D2) — root's daemon's config writes take the one-row lock.
pub mod write;

/// FR-155 P3b — the root verbs that write root's file take it too, and mark
/// the `rekey.json` entries their write takes.
pub mod root_verb;

/// FR-155 P4 — a Mac converted by an earlier release gets its `rekey.json` at
/// root's daemon's start.
pub mod existing;

/// FR-147 — a file of root's own that the command reads or writes. No
/// variant leads into a home: [`root_path`] maps each one under
/// `/etc/roomler` or `/var/log/roomler`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RootFile {
    /// Root's file, [`ROOT_CONFIG`].
    Config,
    /// Root's file as it was before the conversion, beside it.
    Kept,
    /// `root.json`: what root's kept copy is ([`RootRecord`]).
    RootRecord,
    /// One of the files root keeps for a person, under their uid.
    Person { uid: u32, part: Part },
    /// FR-155 P2b — [`NEXT_NAME`] under a person's uid ([`NextRecord`]): the
    /// config and `record.json` a revert's step 2 keeps next, written in full
    /// before that folder changes and removed once it holds them.
    Next { uid: u32 },
    /// FR-155 P3 — [`REKEY_NAME`] in [`RECORDS`] ([`RekeyRecord`]): each
    /// enrollment the conversion moved, and where its new credentials stand.
    Rekey,
    /// The command's own log.
    Log,
}

/// FR-147 — what root keeps of one person: the files of
/// `/etc/roomler/one-row/<uid>/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Part {
    /// The person's config, as their child read it.
    Config,
    /// The LaunchAgent plist's bytes.
    Plist,
    /// `record.json` ([`PersonRecord`]), written last: it commits the uid.
    Record,
    /// `after.json` ([`AfterRecord`]).
    After,
}

impl Part {
    pub const ALL: [Part; 4] = [Part::Config, Part::Plist, Part::Record, Part::After];

    fn name(self) -> &'static str {
        match self {
            Part::Config => "config.toml",
            Part::Plist => AGENT_PLIST,
            Part::Record => "record.json",
            Part::After => "after.json",
        }
    }
}

/// FR-147 — the one function that names a path for a [`RootFile`]: each is
/// under `/etc/roomler` or `/var/log/roomler`, root's own tree.
pub fn root_path(file: RootFile) -> PathBuf {
    match file {
        RootFile::Config => PathBuf::from(ROOT_CONFIG),
        RootFile::Kept => kept_path(Path::new(ROOT_CONFIG)),
        RootFile::RootRecord => Path::new(RECORDS).join("root.json"),
        RootFile::Person { uid, part } => person_records(uid).join(part.name()),
        RootFile::Next { uid } => person_records(uid).join(NEXT_NAME),
        RootFile::Rekey => Path::new(RECORDS).join(REKEY_NAME),
        RootFile::Log => PathBuf::from(LOG),
    }
}

/// FR-147 — the folder of one person's records, `/etc/roomler/one-row/<uid>`.
pub fn person_records(uid: u32) -> PathBuf {
    Path::new(RECORDS).join(uid.to_string())
}

/// FR-147 — what a name directly under [`RECORDS`] is to root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordName {
    /// A person's folder, named by their uid as the number itself.
    Uid(u32),
    /// One of root's own records, read by its [`RootFile`].
    Record,
    /// Anything else: a temporary file an interrupted write left.
    Stray,
}

/// FR-147 — what `name` is under [`RECORDS`]; `folder` when it is a folder,
/// read without following a link (a link named like a uid is a stray).
/// FR-155 P3: `rekey.json` is one of root's records, as `root.json` is.
pub fn record_name(name: &str, folder: bool) -> RecordName {
    match name.parse::<u32>() {
        Ok(uid) if folder && uid.to_string() == name => RecordName::Uid(uid),
        _ if name == "root.json" || name == REKEY_NAME => RecordName::Record,
        _ => RecordName::Stray,
    }
}

/// `bytes`' sha256, as 64 lowercase hex digits.
pub fn sha256_hex(bytes: &[u8]) -> String {
    use sha2::Digest as _;
    hex::encode(sha2::Sha256::digest(bytes))
}

/// FR-147 — `root.json`: what root's kept copy is, so a revert checks it
/// before it puts it back.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootRecord {
    pub v: u32,
    pub kept_sha256: String,
    pub kept_len: u64,
    /// Root's `macos_supervise_gui_worker` before the conversion: whether
    /// `--revert` bootstraps the console person's agent
    /// ([`bootstrap_after_revert`]).
    pub macos_supervise_gui_worker: bool,
    /// The release that wrote it, and when (UTC).
    pub release: String,
    pub at: String,
}

/// FR-155 P3 — `rekey.json`: each enrollment a conversion moved, and where
/// root's daemon stands with its new credentials (`v` is [`RECORD_FORMAT`]).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RekeyRecord {
    pub v: u32,
    pub entries: Vec<RekeyEntry>,
}

/// FR-155 P3 — one moved enrollment of [`RekeyRecord`].
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RekeyEntry {
    /// Root's `[[orgs]]` label for it.
    pub label: String,
    pub server_url: String,
    pub tenant_id: String,
    pub agent_id: String,
    /// The token generation (the `gen` claim) the conversion moved.
    pub from_gen: u32,
    pub state: RekeyState,
    /// Only while [`RekeyState::Requested`]: the key each request of this
    /// rotation sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rotation_key: Option<RotationKey>,
    /// The release that wrote this entry's state, and when (UTC).
    pub release: String,
    pub at: String,
}

/// FR-155 P3 — where a moved enrollment's new credentials stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RekeyState {
    /// Recorded; root's daemon has not asked for them.
    Pending,
    /// Asked for with the entry's rotation key; no answer saved yet.
    Requested,
    /// Root's file holds a token of a generation above `from_gen`.
    Done,
    /// The server answered 401.
    Refused,
    /// Root's file no longer holds the enrollment, or a `--revert` began
    /// while the entry was `pending` (FR-155 P3-2, R1).
    Moot,
}

/// FR-155 P3 — a rotation key: the standard base64 of 32 random bytes, which
/// `POST /api/agent/self/rotate` takes. A secret, as the token is: its
/// `Debug` never shows it.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub struct RotationKey(String);

impl std::fmt::Debug for RotationKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RotationKey(<redacted>)")
    }
}

impl RotationKey {
    pub fn new(text: String) -> Self {
        Self(text)
    }

    /// The key's text, for the request that sends it.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// FR-147 — one of a person's two files as Read found it.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FileRecord {
    pub existed: bool,
    pub sha256: Option<String>,
    pub len: Option<u64>,
    /// Its permission bits, as the child read them.
    pub mode: Option<u32>,
}

impl FileRecord {
    /// A file of `bytes` and `mode`, or none.
    pub fn of(file: Option<(&[u8], u32)>) -> FileRecord {
        match file {
            Some((bytes, mode)) => FileRecord {
                existed: true,
                sha256: Some(sha256_hex(bytes)),
                len: Some(bytes.len() as u64),
                mode: Some(mode),
            },
            None => FileRecord {
                existed: false,
                sha256: None,
                len: None,
                mode: None,
            },
        }
    }

    /// Whether `stored` is the file this records: there exactly when it
    /// existed, with its length and sha256.
    pub fn matches(&self, stored: Option<&[u8]>) -> bool {
        match (self.existed, stored) {
            (false, None) => true,
            (true, Some(bytes)) => {
                self.len == Some(bytes.len() as u64)
                    && self.sha256.as_deref() == Some(sha256_hex(bytes).as_str())
            }
            _ => false,
        }
    }
}

/// FR-147 — `record.json`: one person's conversion. Written last of the
/// uid's files, so a uid folder without one that parses is a Keep that never
/// finished.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PersonRecord {
    pub v: u32,
    pub uid: u32,
    /// The account's UUID: a revert gives back only to the account the files
    /// were taken from (D7).
    pub uuid: String,
    /// The account's name then, for display.
    pub name: String,
    /// Which name the roomler folder had.
    pub segment: crate::one_row_home::Segment,
    pub config: FileRecord,
    pub plist: FileRecord,
    pub release: String,
    pub at: String,
}

/// FR-147 — `after.json`: what `convert` wrote, so a revert says when the
/// person changed it since.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AfterRecord {
    pub v: u32,
    /// The sha256 `convert` reported for the config it wrote.
    pub config_sha256: Option<String>,
}

/// FR-155 P2b — `next.json`: what a revert's step 2 keeps of a person next,
/// in full: the spliced config's text and the `record.json` that names it.
/// Root writes it before it changes their folder and removes it once that
/// folder holds both ([`keep_spliced`]), so every stop leaves the folder
/// with a `record.json` that parses or this file complete. No `Debug`: the
/// config holds tokens and keys.
#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NextRecord {
    pub v: u32,
    pub config: String,
    pub record: PersonRecord,
}

/// One account's half on this Mac, as its own `read` child reported it. FR-147:
/// nothing of it is a path root opens; the account's home is display text.
#[derive(Debug, Clone)]
pub struct Person {
    pub account: Account,
    /// Its config, from the bytes its child read ([`crate::config::parse_text`]).
    pub config: Option<AgentConfig>,
    /// `~/Library/LaunchAgents/com.roomler.agent.plist` is there.
    pub has_plist: bool,
    /// What its child reported.
    pub seen: crate::one_row_home::ReadAnswer,
}

/// What Read found, which is all the rest needs.
#[derive(Debug, Clone)]
pub struct Read {
    pub root: AgentConfig,
    pub people: Vec<Person>,
    /// `(uid, line)`: an owner under `/Users` Read left alone, with why.
    pub left_alone: Vec<(u32, String)>,
    /// The root daemon's `Status`, before anything changed.
    pub status: NodeStatus,
    /// Whose session the worker serves, and the verify needs.
    pub console_uid: u32,
}

/// FR-147 — an account as root reads it in the account database. Its home is
/// display text and an argument: root opens nothing in it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Account {
    pub uid: u32,
    /// `pw_gid`: the person's child runs with this group and no other.
    pub gid: u32,
    /// `pw_name`: for display, for `dseditgroup` and an administrator's line.
    pub name: String,
    /// `pw_dir`, as text.
    pub home: String,
    /// The account's UUID (`mbr_uid_to_uuid`), which decides whose a record
    /// is (D7).
    pub uuid: String,
}

/// FR-147 — an entry of `/Users` as root's `stat` reads it: links followed,
/// nothing resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UsersEntry {
    pub name: String,
    pub uid: u32,
    pub dev: u64,
    pub ino: u64,
}

/// FR-147 — whom Read starts a child for, and whom it leaves alone.
#[derive(Debug, Clone, Default)]
pub struct Asked {
    /// One account per distinct owner uid, in uid order.
    pub accounts: Vec<Account>,
    /// `(uid, line)`: an owner left alone, with why.
    pub left_alone: Vec<(u32, String)>,
}

fn entry_names(entries: &[UsersEntry], uid: u32) -> String {
    let names: Vec<String> = entries
        .iter()
        .filter(|e| e.uid == uid)
        .map(|e| format!("/Users/{}", e.name))
        .collect();
    names.join(" and ")
}

/// FR-147 — the owners of `/Users`' entries that Read starts a `read` child
/// for: one per distinct uid, in uid order. Left alone, and said: uid 0, a
/// uid under 500, a uid with no account (D3: no process of a person's can be
/// started for it), and an account whose primary group is 0. Pure over
/// root's reads.
pub fn accounts_to_ask(entries: &[UsersEntry], account: impl Fn(u32) -> Option<Account>) -> Asked {
    let mut uids: Vec<u32> = entries.iter().map(|e| e.uid).collect();
    uids.sort_unstable();
    uids.dedup();
    let mut asked = Asked::default();
    for uid in uids {
        let why = if uid == 0 {
            "it is root's".to_string()
        } else if uid < 500 {
            format!("uid {uid} is under 500, a system account's")
        } else {
            match account(uid) {
                None => format!(
                    "no account has uid {uid}, so no process of a person's can be started for it"
                ),
                Some(a) if a.gid == 0 => {
                    format!("{}'s primary group is 0 (wheel)", a.name)
                }
                Some(a) => {
                    asked.accounts.push(a);
                    continue;
                }
            }
        };
        asked.left_alone.push((
            uid,
            format!("left alone: {}: {why}", entry_names(entries, uid)),
        ));
    }
    asked
}

/// FR-147 — whether any entry owned by `account` leads to the home its child
/// reported (the device and inode root's `stat` read), and a line for each
/// that does not, which is left alone. A link to a home on another volume
/// leads there; an entry another account's folder sits behind does not.
pub fn entries_of_home(
    entries: &[UsersEntry],
    account: &Account,
    home: &crate::one_row_home::HomeEntry,
) -> (bool, Vec<(u32, String)>) {
    let id = home.dev.zip(home.ino);
    let mut leads = false;
    let mut alone = Vec::new();
    for e in entries.iter().filter(|e| e.uid == account.uid) {
        if id == Some((e.dev, e.ino)) {
            leads = true;
        } else {
            alone.push((
                account.uid,
                format!(
                    "left alone: /Users/{}: owned by {} (uid {}), but it does not lead to that \
                     account's home, {}",
                    e.name, account.name, account.uid, account.home
                ),
            ));
        }
    }
    (leads, alone)
}

/// What happens to one of a person's enrollments.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Fate {
    /// The root half holds this server and tenant: the row goes, by a person's
    /// delete.
    Retired,
    /// Nobody else on this Mac holds it: it moves into the root's `[[orgs]]`
    /// as `label`, and keeps its row.
    Moved { label: String },
}

/// One enrollment in a person's file.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Item {
    pub user: String,
    /// `None` for the file's primary, else its `[[orgs]]` label.
    pub org: Option<String>,
    /// The name the row was enrolled with.
    pub name: String,
    pub server_url: String,
    pub tenant_id: String,
    pub agent_id: String,
    pub fate: Fate,
}

/// The migration, before anything changes.
#[derive(Debug, Clone)]
pub struct Plan {
    pub items: Vec<Item>,
    /// The root's file after it.
    pub root_after: AgentConfig,
    /// Each person whose file changes, by index into [`Read::people`], with
    /// the file it becomes.
    pub people_after: Vec<(usize, AgentConfig)>,
    /// FR-147 — each person whose config is blanked or whose plist goes, by
    /// their own process.
    pub converts: Vec<Convert>,
    /// What a person should know before saying yes.
    pub notes: Vec<String>,
    /// FR-155 P3-4 — each moved enrollment `rekey.json` records, in the order
    /// of [`Plan::items`]: every moved one whose token's generation reads.
    /// Empty with `ROOMLERD_CREDENTIAL_ROTATION=0` ([`migrate`]).
    pub rekey: Vec<PlannedRekey>,
}

/// FR-155 P3-4 — one moved enrollment whose new credentials root's daemon
/// asks for: named as root's `[[orgs]]` entry names it after the move, which
/// is how root's daemon finds it in root's file, with the generation (the
/// `gen` claim) of the token the conversion moves.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct PlannedRekey {
    pub label: String,
    pub server_url: String,
    pub tenant_id: String,
    pub agent_id: String,
    pub from_gen: u32,
}

/// FR-147 — one person's `convert`, on the bytes Read kept of each file:
/// their sha256, `none` where Read found nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Convert {
    /// Index into [`Read::people`].
    pub person: usize,
    pub config: crate::one_row_home::Expect,
    pub plist: crate::one_row_home::Expect,
}

impl Plan {
    pub fn moved_labels(&self) -> Vec<String> {
        self.items
            .iter()
            .filter_map(|i| match &i.fate {
                Fate::Moved { label } => Some(label.clone()),
                Fate::Retired => None,
            })
            .collect()
    }

    pub fn retired(&self) -> impl Iterator<Item = &Item> {
        self.items.iter().filter(|i| i.fate == Fate::Retired)
    }

    /// FR-155 P3-4 — the labels `rekey.json` records, in plan order.
    pub fn rekey_labels(&self) -> Vec<String> {
        self.rekey.iter().map(|r| r.label.clone()).collect()
    }
}

/// Which of the root's enrollments holds a server and tenant, and what a
/// retirement there leaves behind.
struct Held {
    label: String,
    runs_overlay: bool,
    enabled: bool,
}

fn held_by(root: &AgentConfig, server_url: &str, tenant_id: &str) -> Option<Held> {
    if root.is_primary_identity(server_url, tenant_id) {
        return Some(Held {
            label: PRIMARY_ORG_LABEL.to_string(),
            runs_overlay: root.overlay_enabled,
            enabled: true,
        });
    }
    root.orgs
        .iter()
        .find(|o| o.server_url == server_url && o.tenant_id == tenant_id)
        .map(|o| Held {
            label: o.label.clone(),
            runs_overlay: o.overlay_mode != OrgOverlayMode::Off,
            enabled: o.enabled,
        })
}

/// `want` sanitized, or with `-2`, `-3`… when the root already has it. Always
/// a label [`AgentConfig::partition_runnable_orgs`] accepts.
fn free_label(root: &AgentConfig, want: &str) -> String {
    let base = sanitize_org_label(want).unwrap_or_else(|| "org".to_string());
    if root.find_org(&base).is_none() {
        return base;
    }
    // Room for the suffix inside the 32 characters a label may have.
    let stem: String = base.chars().take(28).collect();
    let stem = stem.trim_end_matches('-');
    (2u32..)
        .map(|n| format!("{stem}-{n}"))
        .find(|label| root.find_org(label).is_none())
        .expect("finitely many labels are taken")
}

/// The host part of a server URL, which names a moved primary as `enroll`
/// names a new secondary.
fn host_of(server_url: &str) -> &str {
    server_url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .split('/')
        .next()
        .unwrap_or(server_url)
}

/// A person's primary enrollment as an entry of the root's `[[orgs]]`: the same
/// token, agent id and WireGuard key, so the row and any address it had stay
/// its own. Its overlay starts off. The root's owner decides a root org's
/// overlay (`roomlerd org overlay`), and a migration that quietly brought up a
/// TUN or a listener would change the root's network under it.
fn moved_primary(person: &AgentConfig, label: &str) -> OrgEntry {
    OrgEntry {
        label: label.to_string(),
        server_url: person.server_url.clone(),
        ws_url: person.ws_url.clone(),
        agent_token: person.agent_token.clone(),
        agent_id: person.agent_id.clone(),
        tenant_id: person.tenant_id.clone(),
        enabled: true,
        overlay_mode: OrgOverlayMode::Off,
        overlay_wg_secret_key: person.overlay_wg_secret_key.clone(),
        overlay_wg_key_epoch: person.overlay_wg_key_epoch,
        overlay_advertised_routes: person.overlay_advertised_routes.clone(),
        overlay_exit_node_enabled: false,
        advertise_routes: person.advertise_routes.clone(),
        netstack_socks_port: None,
    }
}

/// A person's `[[orgs]]` entry as one of the root's, under `label`, its overlay
/// off for the reason [`moved_primary`] gives.
fn moved_org(entry: &OrgEntry, label: &str) -> OrgEntry {
    OrgEntry {
        label: label.to_string(),
        overlay_mode: OrgOverlayMode::Off,
        overlay_exit_node_enabled: false,
        netstack_socks_port: None,
        ..entry.clone()
    }
}

/// A person's file with no enrollment left in it: the identity fields blank,
/// `[[orgs]]` empty, and every other key kept, since those are the person's
/// session knobs the worker reads (P3a, P3b). The WireGuard key goes with the
/// identity: a moved enrollment's key now lives in the root's file, and a key
/// two files hold would make a later re-enrollment of this half a second node
/// with it (`wg_key_taken_by_other`).
pub fn without_enrollments(person: &AgentConfig) -> AgentConfig {
    let mut c = person.clone();
    c.server_url = String::new();
    c.ws_url = None;
    c.agent_token = String::new();
    c.agent_id = String::new();
    c.tenant_id = String::new();
    c.ephemeral = false;
    c.orgs = Vec::new();
    c.overlay_wg_secret_key = None;
    c.overlay_wg_key_epoch = 0;
    c
}

/// FR-155 P2 — one enrollment, as the splice tells it: the server's host as
/// [`host_of`] reads it, the tenant and the agent id, each equal.
pub fn same_enrollment(a: (&str, &str, &str), b: (&str, &str, &str)) -> bool {
    host_of(a.0) == host_of(b.0) && a.1 == b.1 && a.2 == b.2
}

/// FR-155 P2 — `kept` with root's current credentials. For each enrollment of
/// `kept` (its primary when it holds one, as [`plan`] moves it, and each
/// `[[orgs]]` entry) that one of `root_now`'s `[[orgs]]` holds
/// ([`same_enrollment`]; the first in root's order), the token, the WireGuard
/// key and its epoch are that entry's. Everything else is `kept`'s. Pure.
pub fn splice_current(kept: &AgentConfig, root_now: &AgentConfig) -> AgentConfig {
    splice_with(kept, |server, tenant, agent| {
        current_for(root_now, server, tenant, agent).map(|(_, now)| now)
    })
    .0
}

/// FR-155 P2 — an enrollment's credentials as the splice gives them: its
/// token, its WireGuard key and that key's epoch.
pub(crate) type Credentials = (String, Option<String>, u32);

/// FR-155 P2 — `cfg` with `current`'s credentials for each enrollment it
/// has: its primary when it holds one ([`AgentConfig::has_primary_enrollment`])
/// and each `[[orgs]]` entry. `current` answers for an enrollment's server,
/// tenant and agent id; one it gives nothing for keeps its own. The second
/// value: whether any credential changed. Root's splice ([`splice_current`])
/// and the person's own process (`refresh-legacy`) both splice through it.
pub(crate) fn splice_with(
    cfg: &AgentConfig,
    current: impl Fn(&str, &str, &str) -> Option<Credentials>,
) -> (AgentConfig, bool) {
    fn take(
        token: &mut String,
        key: &mut Option<String>,
        epoch: &mut u32,
        now: Credentials,
    ) -> bool {
        let changed = (&*token, &*key, *epoch) != (&now.0, &now.1, now.2);
        (*token, *key, *epoch) = now;
        changed
    }
    let mut out = cfg.clone();
    let mut changed = false;
    if cfg.has_primary_enrollment()
        && let Some(now) = current(&cfg.server_url, &cfg.tenant_id, &cfg.agent_id)
    {
        changed |= take(
            &mut out.agent_token,
            &mut out.overlay_wg_secret_key,
            &mut out.overlay_wg_key_epoch,
            now,
        );
    }
    for org in &mut out.orgs {
        if let Some(now) = current(&org.server_url, &org.tenant_id, &org.agent_id) {
            changed |= take(
                &mut org.agent_token,
                &mut org.overlay_wg_secret_key,
                &mut org.overlay_wg_key_epoch,
                now,
            );
        }
    }
    (out, changed)
}

/// FR-155 P2 — the first of `root_now`'s `[[orgs]]` that is the enrollment
/// `(server, tenant, agent)` ([`same_enrollment`]): its label, and its
/// credentials.
fn current_for<'a>(
    root_now: &'a AgentConfig,
    server: &str,
    tenant: &str,
    agent: &str,
) -> Option<(&'a str, Credentials)> {
    root_now
        .orgs
        .iter()
        .find(|o| {
            same_enrollment(
                (&o.server_url, &o.tenant_id, &o.agent_id),
                (server, tenant, agent),
            )
        })
        .map(|o| {
            (
                o.label.as_str(),
                (
                    o.agent_token.clone(),
                    o.overlay_wg_secret_key.clone(),
                    o.overlay_wg_key_epoch,
                ),
            )
        })
}

/// FR-155 P2 — one enrollment of a kept file whose credentials root's file
/// holds otherwise: its identity as the kept file writes it, root's label for
/// it, and root's credentials.
struct Differing {
    server_url: String,
    tenant_id: String,
    agent_id: String,
    label: String,
    now: Credentials,
}

/// FR-155 P2 — each enrollment of `kept` that [`splice_current`] gives other
/// credentials, in `kept`'s order: its primary first, then its `[[orgs]]`.
fn differing(kept: &AgentConfig, root_now: &AgentConfig) -> Vec<Differing> {
    let mut out = Vec::new();
    let mut look = |server: &str, tenant: &str, agent: &str, has: Credentials| {
        if let Some((label, now)) = current_for(root_now, server, tenant, agent)
            && now != has
        {
            out.push(Differing {
                server_url: server.to_string(),
                tenant_id: tenant.to_string(),
                agent_id: agent.to_string(),
                label: label.to_string(),
                now,
            });
        }
    };
    if kept.has_primary_enrollment() {
        look(
            &kept.server_url,
            &kept.tenant_id,
            &kept.agent_id,
            (
                kept.agent_token.clone(),
                kept.overlay_wg_secret_key.clone(),
                kept.overlay_wg_key_epoch,
            ),
        );
    }
    for o in &kept.orgs {
        look(
            &o.server_url,
            &o.tenant_id,
            &o.agent_id,
            (
                o.agent_token.clone(),
                o.overlay_wg_secret_key.clone(),
                o.overlay_wg_key_epoch,
            ),
        );
    }
    out
}

/// FR-155 P2 — root's labels of `kept`'s enrollments that [`splice_current`]
/// gives other credentials, each once.
pub fn spliced_labels(kept: &AgentConfig, root_now: &AgentConfig) -> Vec<String> {
    let mut labels: Vec<String> = Vec::new();
    for d in differing(kept, root_now) {
        if !labels.contains(&d.label) {
            labels.push(d.label);
        }
    }
    labels
}

/// FR-155 P2 — a kept config spliced: its bytes, root's labels of what
/// changed ([`spliced_labels`]), and the keys of the kept file this build
/// could not keep.
#[derive(Clone, PartialEq, Eq)]
struct Spliced {
    bytes: Vec<u8>,
    labels: Vec<String>,
    lost: Vec<String>,
}

/// FR-155 P2 — the kept config `kept` with root's current credentials.
/// `None` when its credentials stay as they are, and when it is not UTF-8 or
/// does not parse: a conversion moved nothing out of a file that did not
/// parse. A file that changes is written as a save writes it, from the bytes
/// kept (`config::serialise_over`, which keeps the keys this build does not
/// know where it can); one that does not goes back byte for byte.
fn splice_kept(kept: &[u8], root_now: &AgentConfig, origin: &Path) -> Result<Option<Spliced>> {
    let Ok(text) = std::str::from_utf8(kept) else {
        return Ok(None);
    };
    let Ok(cfg) = crate::config::parse_text(text, &origin.display().to_string()) else {
        return Ok(None);
    };
    let labels = spliced_labels(&cfg, root_now);
    if labels.is_empty() {
        return Ok(None);
    }
    let (spliced, lost) =
        crate::config::serialise_over(&splice_current(&cfg, root_now), text, origin)?;
    Ok(Some(Spliced {
        bytes: spliced.into_bytes(),
        labels,
        lost,
    }))
}

/// FR-155 P2 — labels as the lines name them: each in backticks.
fn labels_words(labels: &[String]) -> String {
    labels
        .iter()
        .map(|l| format!("`{l}`"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The Plan step. Pure: it reads the files Read parsed and writes nothing.
pub fn plan(root: &AgentConfig, people: &[Person]) -> Result<Plan> {
    use crate::one_row_home::Expect;
    if !root.has_primary_enrollment() {
        bail!(
            "the root half holds no enrollment ({ROOT_CONFIG}): enroll it first, then run this \
             again"
        );
    }
    let mut root_after = root.clone();
    root_after.macos_supervise_gui_worker = true;
    root_after.macos_one_row = true;
    let mut items = Vec::new();
    let mut notes = Vec::new();
    let mut people_after = Vec::new();
    for (index, person) in people.iter().enumerate() {
        let Some(cfg) = &person.config else {
            continue;
        };
        let mut found = 0;
        if cfg.has_primary_enrollment() {
            found += 1;
            let held = held_by(&root_after, &cfg.server_url, &cfg.tenant_id);
            // #4312 — an ephemeral row is refused, held or not: the bootout
            // stops this half, and on that stop an ephemeral row deletes
            // itself (FR-51). An `[[orgs]]` entry carries no such flag. The
            // root half's is refused in `migrate`, where a restart follows.
            if cfg.ephemeral {
                return Err(ephemeral_person(&person.account.name, cfg, held.is_some()));
            }
            let fate = match held {
                Some(held) => {
                    retirement_notes(&mut notes, &person.account.name, cfg.overlay_enabled, &held);
                    Fate::Retired
                }
                None => {
                    let label = free_label(&root_after, host_of(&cfg.server_url));
                    if cfg.overlay_enabled {
                        notes.push(format!(
                            "{}'s enrollment moves as `{label}` with its overlay off: the root's \
                             file decides an org's overlay (`roomlerd org overlay`)",
                            person.account.name
                        ));
                    }
                    root_after.orgs.push(moved_primary(cfg, &label));
                    Fate::Moved { label }
                }
            };
            items.push(Item {
                user: person.account.name.clone(),
                org: None,
                name: cfg.machine_name.clone(),
                server_url: cfg.server_url.clone(),
                tenant_id: cfg.tenant_id.clone(),
                agent_id: cfg.agent_id.clone(),
                fate,
            });
        }
        for entry in &cfg.orgs {
            found += 1;
            let overlay_on = entry.overlay_mode != OrgOverlayMode::Off;
            let fate = match held_by(&root_after, &entry.server_url, &entry.tenant_id) {
                Some(held) => {
                    retirement_notes(&mut notes, &person.account.name, overlay_on, &held);
                    Fate::Retired
                }
                None => {
                    let label = free_label(&root_after, &entry.label);
                    if overlay_on {
                        notes.push(format!(
                            "{}'s org `{}` moves as `{label}` with its overlay off: the root's \
                             file decides an org's overlay (`roomlerd org overlay`)",
                            person.account.name, entry.label
                        ));
                    }
                    root_after.orgs.push(moved_org(entry, &label));
                    Fate::Moved { label }
                }
            };
            items.push(Item {
                user: person.account.name.clone(),
                org: Some(entry.label.clone()),
                name: cfg.machine_name.clone(),
                server_url: entry.server_url.clone(),
                tenant_id: entry.tenant_id.clone(),
                agent_id: entry.agent_id.clone(),
                fate,
            });
        }
        if found == 0 {
            continue;
        }
        if !cfg.tunnel_routes.is_empty() {
            notes.push(format!(
                "{} declared tunnel route(s) in {}'s file stop running: the worker runs none, and \
                 the root's file declares this Mac's routes (`roomler route add`)",
                cfg.tunnel_routes.len(),
                person.account.name
            ));
        }
        people_after.push((index, without_enrollments(cfg)));
    }
    let converts = people
        .iter()
        .enumerate()
        .filter(|(i, p)| p.has_plist || people_after.iter().any(|(j, _)| j == i))
        .map(|(i, p)| Convert {
            person: i,
            config: Expect::of(present(&p.seen.config).map(|(b, _)| b)),
            plist: Expect::of(present(&p.seen.plist).map(|(b, _)| b)),
        })
        .collect();
    // FR-155 P3-4 — each moved enrollment, as root's file names it after the
    // move. One whose token carries no generation this release reads, which
    // no token the server mints does, gets no entry: root's daemon would
    // never ask for it.
    let rekey = items
        .iter()
        .filter_map(|i| match &i.fate {
            Fate::Moved { label } => root_after.find_org(label),
            Fate::Retired => None,
        })
        .filter_map(|o| {
            Some(PlannedRekey {
                label: o.label.clone(),
                server_url: o.server_url.clone(),
                tenant_id: o.tenant_id.clone(),
                agent_id: o.agent_id.clone(),
                from_gen: crate::jwt_introspect::generation(&o.agent_token)?,
            })
        })
        .collect();
    Ok(Plan {
        items,
        root_after,
        people_after,
        converts,
        notes,
        rekey,
    })
}

fn retirement_notes(notes: &mut Vec<String>, user: &str, overlay_on: bool, held: &Held) {
    if overlay_on && !held.runs_overlay {
        notes.push(format!(
            "{user}'s row there ran the overlay and the root's `{}` runs none, so that row may \
             hold this Mac's only overlay address in that org. A deleted row's address is never \
             issued again; turn the root's overlay on there first if the address matters",
            held.label
        ));
    }
    if !held.enabled {
        notes.push(format!(
            "the root holds {user}'s org there as `{}`, disabled: `roomlerd org enable {}` \
             serves its sessions",
            held.label, held.label
        ));
    }
}

/// #4312, #4331 — why the way on past an ephemeral row removes it first: the
/// same file takes the next enrollment's `ephemeral` from the server's answer
/// (`enrollment::preserve_operator_config`), and a live ephemeral row stays one.
const OVER_EPHEMERAL: &str = "an ephemeral row never turns permanent";

/// #4312 — the root half's enrollment is ephemeral. One-row's restart is a
/// stop, and on it the daemon deletes its own row.
fn ephemeral_root(root: &AgentConfig) -> anyhow::Error {
    anyhow::anyhow!(
        "the root half's enrollment ({}, tenant {}) is ephemeral: one-row restarts the daemon, \
         and on that stop an ephemeral row deletes itself. Remove it on the Devices page \
         ({OVER_EPHEMERAL}) and enroll the root half again with a key that is not ephemeral: \
         {ROOT_CONFIG} keeps its settings. Then run this again. Nothing has changed",
        root.server_url,
        root.tenant_id
    )
}

/// #4312 — a person's enrollment is ephemeral. `held`: the root half holds
/// its org once the plan's moves are in, so the plan would retire it; else it
/// would move it.
fn ephemeral_person(name: &str, cfg: &AgentConfig, held: bool) -> anyhow::Error {
    let why = if held {
        "and the root half holds that org: one-row would retire that row. Its half deletes it \
         when the bootout stops it, and the server's reaper, where it runs, deletes it while it \
         sits offline, so `--revert` could not bring it back"
    } else {
        "and the root half does not hold that org: an ephemeral row lives only with the half \
         that enrolled it, so it cannot move to the root half"
    };
    anyhow::anyhow!(
        "{name}'s enrollment ({}, tenant {}) is ephemeral, {why}. Remove it on the Devices page \
         ({OVER_EPHEMERAL}) and enroll {name}'s half again with a key that is not ephemeral: \
         that half's config keeps its settings. Then run this again. Nothing has changed",
        cfg.server_url,
        cfg.tenant_id
    )
}

/// The plan, in the words the command says before it asks.
pub fn describe(read: &Read, plan: &Plan) -> Vec<String> {
    let mut out = vec!["one row: the plan. Nothing has changed yet.".to_string()];
    out.push(format!(
        "the root half: \"{}\", device {}, tenant {}, {}{}",
        read.root.machine_name,
        read.root.agent_id,
        read.root.tenant_id,
        read.root.server_url,
        if read.status.connected {
            ", connected"
        } else {
            ", NOT connected"
        }
    ));
    if let Some(ip) = &read.status.overlay_ip {
        out.push(format!(
            "its overlay address: {ip}. Its enrollment is untouched, so it keeps it"
        ));
    }
    let console = read
        .people
        .iter()
        .find(|p| p.account.uid == read.console_uid)
        .map_or_else(
            || format!("uid {}", read.console_uid),
            |p| p.account.name.clone(),
        );
    out.push(format!("at the console: {console}"));
    out.extend(read.left_alone.iter().map(|(_, line)| line.clone()));
    if plan.items.is_empty() {
        out.push("no person's file on this Mac holds an enrollment".to_string());
    }
    for item in &plan.items {
        let which = item
            .org
            .as_deref()
            .map_or_else(|| "primary".to_string(), |l| format!("org `{l}`"));
        out.push(format!(
            "{}, {which}: \"{}\", device {}, tenant {}, {}",
            item.user, item.name, item.agent_id, item.tenant_id, item.server_url
        ));
        out.push(match &item.fate {
            Fate::Retired => "    retired: the root half holds this org. Its row reads offline \
                              until a person deletes it"
                .to_string(),
            Fate::Moved { label } => format!(
                "    moved: into the root's [[orgs]] as `{label}`, its token and WireGuard key \
                 unchanged. It keeps its row"
            ),
        });
        // FR-155 P3-4 — a moved enrollment `rekey.json` records.
        if let Fate::Moved { label } = &item.fate
            && plan.rekey.iter().any(|r| &r.label == label)
        {
            out.push(
                "    then new credentials: root's daemon asks its server for them once the \
                 conversion is done, and the row keeps working meanwhile"
                    .to_string(),
            );
        }
    }
    for person in read.people.iter().filter(|p| p.has_plist) {
        out.push(format!(
            "the LaunchAgent: {}'s plist is kept by root, and removed by {}'s own process; its \
             job is booted out if loaded",
            person.account.name, person.account.name
        ));
    }
    out.push(format!(
        "the root's file: macos_supervise_gui_worker = true (now {}), macos_one_row = true (now {})",
        read.root.macos_supervise_gui_worker, read.root.macos_one_row
    ));
    for (index, _) in &plan.people_after {
        out.push(format!(
            "{}'s file: no enrollment left in it, every other setting kept",
            read.people[*index].account.name
        ));
    }
    out.extend(plan.notes.iter().map(|n| format!("note: {n}")));
    out.push(format!(
        "copies first: root's file as {ROOT_CONFIG}.{KEPT_EXT}, and each person's files in \
         {RECORDS}; `--revert` puts them back. Each person's files change only by their own \
         process"
    ));
    out.push(
        "⚠️ the daemon restarts: every live remote-desktop, SSH and tunnel session on this Mac \
         ends"
            .to_string(),
    );
    out
}

/// What an earlier conversion left, which a new one would start over: root's
/// kept copy, `root.json`, every uid folder and any other entry under
/// [`RECORDS`] (a temporary file a power loss left), and every old copy a
/// person's child reports. A refusal, before anything changes: they are the
/// only way back from that conversion, and `--revert` clears each of them.
/// FR-147: root opens nothing in a home for it. FR-155 P3: `rekey.json` is
/// one of them, named after `root.json`.
pub fn leftover_copies(
    kept: bool,
    root_record: bool,
    rekey: bool,
    record_uids: &[u32],
    strays: &[String],
    people: &[Person],
) -> Vec<String> {
    use crate::one_row_home::Kind;
    let mut out = Vec::new();
    if kept {
        out.push(format!("{ROOT_CONFIG}.{KEPT_EXT}"));
    }
    if root_record {
        out.push(format!("{RECORDS}/root.json"));
    }
    if rekey {
        out.push(format!("{RECORDS}/{REKEY_NAME}"));
    }
    out.extend(record_uids.iter().map(|uid| format!("{RECORDS}/{uid}")));
    out.extend(strays.iter().map(|name| format!("{RECORDS}/{name}")));
    for p in people {
        let folder = folder_display(&p.account.home, p.seen.segment);
        if p.seen.legacy.config.kind != Kind::Absent {
            out.push(format!("{folder}/config.toml.{KEPT_EXT}"));
        }
        if p.seen.legacy.plist.kind != Kind::Absent {
            out.push(format!("{folder}/{AGENT_PLIST}.{KEPT_EXT}"));
        }
    }
    out
}

/// What the restarted daemon still lacks for one row; `None` when it has it all.
pub fn missing(status: &NodeStatus, moved: &[String]) -> Option<String> {
    if !status.connected {
        return Some("the root half is not connected to its server".to_string());
    }
    for label in moved {
        match status.orgs.iter().find(|o| &o.label == label) {
            Some(org) if org.connected => {}
            Some(org) => {
                return Some(format!(
                    "the moved org `{label}` is not connected{}",
                    org.terminal_error
                        .as_deref()
                        .map(|e| format!(": {e}"))
                        .unwrap_or_default()
                ));
            }
            None => return Some(format!("the moved org `{label}` is not running")),
        }
    }
    let Some(worker) = &status.gui_worker else {
        return Some("the daemon does not report its GUI worker".to_string());
    };
    if !worker.one_row {
        return Some("the daemon does not run one row (macos_one_row)".to_string());
    }
    if !worker.attached {
        return Some("no GUI worker is attached".to_string());
    }
    match &worker.permissions {
        None => Some("the GUI worker has not announced its permissions".to_string()),
        Some(words) if !words.iter().any(|w| w == "screen-capture") => Some(format!(
            "the GUI worker holds no Screen Recording grant (it reports: {})",
            if words.is_empty() {
                "nothing".to_string()
            } else {
                words.join(", ")
            }
        )),
        Some(_) => None,
    }
}

/// FR-147 — the roomler folder's path as the person's own agent names it:
/// from `pw_dir` and the segment the child reported, never from the disk
/// ([`crate::appdirs::macos_config_dir_in_home`] names the segment). Display
/// text for the lines root prints, joined with `/` on every platform.
pub fn folder_display(home: &str, segment: crate::one_row_home::Segment) -> String {
    let at = Path::new(home);
    let current = crate::appdirs::macos_config_dir_in_home(at, |_| false);
    let folder = crate::appdirs::macos_config_dir_in_home(at, |p| {
        segment == crate::one_row_home::Segment::Legacy && p != current
    });
    let name = folder
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    format!("{home}/Library/Application Support/{name}")
}

/// FR-147 — what root knows of a person beyond their child's report, for the
/// administrator's lines: whether they are the person at the console, and
/// whether `dseditgroup` says that account is an administrator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rights {
    pub at_console: bool,
    pub administrator: bool,
}

/// FR-147 — what R1 and R3 are about: `~/Library/LaunchAgents`, or the
/// config.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    AgentsDir,
    Config,
}

fn kind_words(kind: crate::one_row_home::Kind) -> &'static str {
    use crate::one_row_home::Kind;
    match kind {
        Kind::Dir => "a folder",
        Kind::File => "a file",
        Kind::Link => "a link",
        Kind::Other => "neither a file nor a folder",
        Kind::Absent => "not there",
    }
}

/// The path, kind, owner and mode the child reported for `target`.
fn target_of(
    account: &Account,
    seen: &crate::one_row_home::ReadAnswer,
    target: Target,
) -> (String, crate::one_row_home::Kind, Option<u32>, Option<u32>) {
    use crate::one_row_home::{Held, Kind, ReadError};
    match target {
        Target::AgentsDir => (
            format!("{}/Library/LaunchAgents", account.home),
            seen.agents_dir.kind,
            seen.agents_dir.uid,
            seen.agents_dir.mode,
        ),
        Target::Config => {
            let path = format!(
                "{}/config.toml",
                folder_display(&account.home, seen.segment)
            );
            match &seen.config {
                // `eacces` is read only of what `lstat` said is a regular file.
                Held::Unreadable {
                    error: ReadError::Eacces,
                    uid,
                    mode,
                } => (path, Kind::File, *uid, *mode),
                Held::Present { uid, mode, .. } => (path, Kind::File, Some(*uid), Some(*mode)),
                Held::Unreadable { uid, mode, .. } => (path, Kind::Other, *uid, *mode),
                Held::Absent => (path, Kind::Absent, None, None),
            }
        }
    }
}

/// FR-147 — R1 and R3 (D2): what the child reported of the folder or file in
/// the way, then `sudo chown -h '<name>' '<path>'` for an administrator where
/// all four conditions hold, else the words with no command. The conditions
/// (the package's `sudo_line_fits` and its owner test,
/// `packaging/macos/postinstall:260-266`, `:301`): the home is the console
/// person's; that person is an administrator; the child reports the home an
/// absolute path to a folder and `~/Library` a folder of the person's; the
/// target is a folder (R1) or a regular file (R3) of uid 0. And the line
/// passes #3846's printing tests: the path survives `sh -c "…"` and displays
/// as it runs, and the name is plain. `owner_name` is the owner's account
/// name, as root reads it.
pub fn chown_words(
    account: &Account,
    seen: &crate::one_row_home::ReadAnswer,
    target: Target,
    rights: Rights,
    owner_name: &str,
) -> String {
    use crate::macos_supervisor::{
        path_displays_as_it_runs, path_survives_double_quotes, plain_account_name, sh_quote,
    };
    use crate::one_row_home::Kind;
    let (path, kind, uid, mode) = target_of(account, seen, target);
    let name = &account.name;
    let first = match (uid, mode) {
        (Some(u), Some(m)) if u == account.uid => format!(
            "{path} ({}) is {name}'s own (uid {u}, mode {m:03o}), but {name}'s account cannot \
             change it.",
            kind_words(kind)
        ),
        (Some(u), Some(m)) => format!(
            "{path} ({}) belongs to {owner_name} (uid {u}, mode {m:03o}), not to {name}, so \
             {name}'s account cannot change it.",
            kind_words(kind)
        ),
        _ => format!("{path} could not be looked at by {name}'s account."),
    };
    let home_reads = seen.home.absolute
        && seen.home.kind == Kind::Dir
        && seen.library.kind == Kind::Dir
        && seen.library.uid == Some(account.uid);
    let roots = uid == Some(0)
        && kind
            == match target {
                Target::AgentsDir => Kind::Dir,
                Target::Config => Kind::File,
            };
    let printable = path_survives_double_quotes(&path)
        && path_displays_as_it_runs(&path)
        && plain_account_name(name);
    if rights.at_console && rights.administrator && home_reads && roots && printable {
        format!(
            "{first}\n  {name} is an administrator of this Mac and can run this, then run `sudo \
             roomlerd one-row` again:\n    sudo chown -h {} {}",
            sh_quote(name),
            sh_quote(&path)
        )
    } else {
        format!(
            "{first}\n  It has to be {name}'s own before `sudo roomlerd one-row` can make this \
             Mac one row;\n  see {INSTALL_DOC}."
        )
    }
}

/// `lstat`'s answer (owner and full mode) for what the child reported: a kind
/// and permission bits. Absent is "not there"; no owner or mode is a read
/// that failed.
fn reported(
    kind: crate::one_row_home::Kind,
    uid: Option<u32>,
    mode: Option<u32>,
) -> std::io::Result<(u32, u32)> {
    use crate::one_row_home::Kind;
    let ty = match kind {
        Kind::Absent => return Err(std::io::ErrorKind::NotFound.into()),
        Kind::Dir => 0o040000,
        Kind::File => 0o100000,
        Kind::Link => 0o120000,
        Kind::Other => 0o010000,
    };
    match (uid, mode) {
        (Some(uid), Some(mode)) => Ok((uid, ty | (mode & 0o7777))),
        _ => Err(std::io::Error::other("it could not be looked at")),
    }
}

/// FR-147 — `lstat` as the person's child reported it: the home, `~/Library`,
/// `~/Library/Application Support`, the roomler folder and the names in it
/// that the report covers. Any other path is an error, so the supervisor's
/// readers ([`crate::macos_supervisor::read_person_folder`],
/// [`crate::macos_supervisor::path_reads_as_the_folder`]) read nothing of a
/// home themselves.
fn reported_lstat<'a>(
    account: &Account,
    seen: &'a crate::one_row_home::ReadAnswer,
) -> impl Fn(&Path) -> std::io::Result<(u32, u32)> + 'a {
    use crate::one_row_home::{Held, Kind, ReadError};
    let home = PathBuf::from(&account.home);
    let library = PathBuf::from(format!("{}/Library", account.home));
    let support = PathBuf::from(format!("{}/Library/Application Support", account.home));
    let folder_text = folder_display(&account.home, seen.segment);
    let folder = PathBuf::from(&folder_text);
    let config = PathBuf::from(format!("{folder_text}/config.toml"));
    let legacy_config = kept_path(&config);
    let legacy_plist = PathBuf::from(format!("{folder_text}/{AGENT_PLIST}.{KEPT_EXT}"));
    move |p: &Path| {
        let entry = |e: &crate::one_row_home::Entry| reported(e.kind, e.uid, e.mode);
        if p == home {
            reported(seen.home.kind, seen.home.uid, seen.home.mode)
        } else if p == library {
            entry(&seen.library)
        } else if p == support {
            entry(&seen.support)
        } else if p == folder {
            entry(&seen.folder)
        } else if p == legacy_config {
            entry(&seen.legacy.config)
        } else if p == legacy_plist {
            entry(&seen.legacy.plist)
        } else if p == config {
            match &seen.config {
                Held::Absent => Err(std::io::ErrorKind::NotFound.into()),
                Held::Present { uid, mode, .. } => reported(Kind::File, Some(*uid), Some(*mode)),
                Held::Unreadable {
                    error: ReadError::Eacces,
                    uid,
                    mode,
                } => reported(Kind::File, *uid, *mode),
                Held::Unreadable { uid, mode, .. } => reported(Kind::Other, *uid, *mode),
            }
        } else {
            Err(std::io::Error::other("not in the child's report"))
        }
    }
}

/// FR-147 — R2 and R4: the person's roomler folder is another account's.
/// What the child reported of it, then #3846's own text
/// ([`crate::macos_supervisor::move_aside`]), built from that report alone:
/// an administrator's command where the package's rule fits (the console
/// person, an administrator, a home whose paths read as the folder), else its
/// words. A folder that holds a config never gets one, so R2 never does.
/// `stamp` names what the command would make, as the supervisor's does.
pub fn folder_words(
    account: &Account,
    seen: &crate::one_row_home::ReadAnswer,
    rights: Rights,
    owner_name: &str,
    stamp: &str,
) -> String {
    use crate::macos_supervisor::{
        NoCommand, move_aside, path_reads_as_the_folder, read_person_folder,
    };
    let folder = folder_display(&account.home, seen.segment);
    let first = match (seen.folder.uid, seen.folder.mode) {
        (Some(u), Some(m)) => format!(
            "{folder} ({}) belongs to {owner_name} (uid {u}, mode {m:03o}), not to {}.",
            kind_words(seen.folder.kind),
            account.name
        ),
        _ => format!(
            "{folder} could not be looked at by {}'s account.",
            account.name
        ),
    };
    let lstat = reported_lstat(account, seen);
    let Some(mut f) = read_person_folder(PathBuf::from(&folder), account.uid, stamp, &lstat) else {
        return format!("{first} No command fits it; see {INSTALL_DOC}.");
    };
    f.administrator = if !rights.at_console {
        Err(NoCommand::NotRead)
    } else if !path_reads_as_the_folder(
        account.uid,
        Path::new(&account.home),
        Path::new(&folder),
        &lstat,
    ) {
        Err(NoCommand::PathsDoNotRead)
    } else if !rights.administrator {
        Err(NoCommand::NotAdministrator(None))
    } else {
        Ok(account.name.clone())
    };
    format!("{first} {}", move_aside(&f))
}

/// FR-147 — R5: the console person's LaunchAgent is loaded, and this run
/// does not convert them. The restarted daemon's worker would stand down for
/// it, so the verify would fail. `why`: why they were left alone.
pub fn r5_words(console_uid: u32, why: Option<&str>) -> String {
    format!(
        "the person at the console (uid {console_uid}) has com.roomler.agent loaded, and this run \
         does not convert them{}: with that LaunchAgent loaded the restarted daemon's worker stands \
         down, and the verify would fail. No command fits this; see {INSTALL_DOC}.",
        why.map(|w| format!(" ({w})")).unwrap_or_default()
    )
}

/// FR-147 D6 — what `launchctl` is given to load a person's LaunchAgent:
/// today's root form, `bootstrap gui/<uid> <P>`, until lab cell C13 shows
/// that the person's own `launchctl` loads it. The one place `<P>` is built:
/// launchd opens it, never a process of ours running as root.
pub fn bootstrap_argv(uid: u32, home: &str) -> Vec<String> {
    vec![
        "bootstrap".to_string(),
        format!("gui/{uid}"),
        format!("{home}/Library/LaunchAgents/{AGENT_PLIST}"),
    ]
}

/// FR-147 D1 — the package's binary (`scripts/install.sh:134`): the program
/// root starts as a person, whatever path the command was typed by.
pub const PERSON_PROGRAM: &str = "/Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd";
/// FR-147 — how long a person's child may take.
pub const CHILD_DEADLINE: Duration = Duration::from_secs(30);
/// FR-147 — the most stdout root reads of a child, and the most stdin it
/// sends one.
pub const CHILD_CAP: usize = 1024 * 1024;

// FR-155 P2 — `read`'s reply carries three files in base64, each within its
// bound (the config, the plist and the config an earlier release kept), and
// the rest of the answer: it fits within what root reads.
const _: () = assert!(
    4 * (2 * crate::one_row_home::CONFIG_BOUND + crate::one_row_home::PLIST_BOUND).div_ceil(3)
        + 64 * 1024
        <= CHILD_CAP
);

/// FR-147 D1 — how root starts a person's child: the package's binary, the
/// child's arguments, no environment, `/` as its folder, and the account's
/// uid and primary group, set by root's own hook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SpawnPlan {
    pub program: &'static str,
    pub args: Vec<String>,
    /// Empty: the child reads no environment.
    pub env: Vec<(String, String)>,
    pub dir: &'static str,
    pub uid: u32,
    pub gid: u32,
}

/// FR-147 D1 — the [`SpawnPlan`] for `verb` as `account`.
pub fn spawn_plan(account: &Account, verb: crate::one_row_home::Verb) -> SpawnPlan {
    SpawnPlan {
        program: PERSON_PROGRAM,
        args: crate::one_row_home::child_args(account.uid, account.gid, verb),
        env: Vec::new(),
        dir: "/",
        uid: account.uid,
        gid: account.gid,
    }
}

/// FR-147 D1 — why root does not start [`PERSON_PROGRAM`], as `lstat` read it
/// (owner and full mode): a link, not a regular file, not uid 0's, or
/// writable by group or others. `None`: it may be started.
pub fn program_refusal(lstat: std::io::Result<(u32, u32)>) -> Option<String> {
    let (uid, mode) = match lstat {
        Ok(stat) => stat,
        Err(e) => return Some(format!("{PERSON_PROGRAM} could not be read: {e}")),
    };
    let why = match mode & 0o170000 {
        0o120000 => "is a link".to_string(),
        0o100000 if uid != 0 => format!("is uid {uid}'s, not root's"),
        0o100000 if mode & 0o022 != 0 => "is writable by group or others".to_string(),
        0o100000 => return None,
        _ => "is not a regular file".to_string(),
    };
    Some(format!(
        "{PERSON_PROGRAM} {why} (mode {:o}), so no process of a person's is started from it",
        mode & 0o7777
    ))
}

/// FR-147 D7 — an account's UUID as text, from the 16 bytes
/// `mbr_uid_to_uuid` writes: uppercase, 8-4-4-4-12, as `dsmemberutil
/// getuuid` prints it.
pub fn uuid_text(uu: &[u8; 16]) -> String {
    let hex: String = uu.iter().map(|b| format!("{b:02X}")).collect();
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// The bytes and mode of a file a person's child read, when it read one.
pub fn present(held: &crate::one_row_home::Held) -> Option<(&[u8], u32)> {
    match held {
        crate::one_row_home::Held::Present { bytes, mode, .. } => Some((bytes.as_slice(), *mode)),
        _ => None,
    }
}

/// FR-147 — how a person's child ended, as root saw it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildOutput {
    pub pid: u32,
    /// `None`: it did not end by itself (the deadline, or a signal).
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub ran: Duration,
}

/// FR-147 — why a child's answer is no answer: its exit, and the words.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildFail {
    pub exit: Option<crate::one_row_home::Exit>,
    pub why: String,
}

/// FR-147 — the child's reply, read as #3838 says root reads it: its exit
/// code first, then [`crate::one_row_home::Reply::parse`]. Never the absence
/// of an error on its stdin.
pub fn reply_of(
    account: &Account,
    verb: Verb,
    out: &ChildOutput,
) -> std::result::Result<crate::one_row_home::Reply, ChildFail> {
    use crate::one_row_home::{Exit, Reply};
    let exit = out.code.and_then(Exit::from_code);
    let why = match (out.code, exit) {
        (Some(0), _) => {
            return Reply::parse(&out.stdout, account.uid, account.gid, verb)
                .map_err(|why| ChildFail { exit, why });
        }
        (None, _) => format!(
            "it did not end within {} s, and was stopped",
            CHILD_DEADLINE.as_secs()
        ),
        (_, Some(Exit::Changed)) => "this Mac changed after the plan was said".to_string(),
        (_, Some(Exit::Refused)) => "it refused: another version of roomlerd is installed \
                                     now, or it did not run as exactly that account"
            .to_string(),
        (_, Some(Exit::NotWritable)) => "a folder it has to write is not writable".to_string(),
        (Some(code), _) => format!("it failed (exit {code})"),
    };
    Err(ChildFail { exit, why })
}

/// A child's stderr for one line: lossy, trimmed, control characters
/// escaped, in quotes. `None` when it said nothing.
pub fn quoted_stderr(stderr: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(stderr);
    let text = text.trim();
    (!text.is_empty()).then(|| {
        let escaped: String = text
            .chars()
            .map(|c| {
                if c.is_control() {
                    c.escape_default().to_string()
                } else {
                    c.to_string()
                }
            })
            .collect();
        format!("\"{escaped}\"")
    })
}

/// FR-147 — the line each child leaves in the output and the log: who, which
/// verb, its pid, exit and run time, and the identity its reply says it ran
/// as (lab cell C8 reads that under `--dry-run`).
pub fn child_line(
    account: &Account,
    verb: Verb,
    out: &ChildOutput,
    reply: Option<&crate::one_row_home::Reply>,
) -> String {
    let exit = out
        .code
        .map_or_else(|| "none (stopped)".to_string(), |c| c.to_string());
    let mut line = format!(
        "{}'s one-row-home {}: pid {}, uid {}, exit {exit}, {:.1} s",
        account.name,
        verb.word(),
        out.pid,
        account.uid,
        out.ran.as_secs_f64()
    );
    if let Some(r) = reply {
        line.push_str(&format!(
            ", it ran as uid={} gid={} groups={:?}",
            r.uid, r.gid, r.groups
        ));
    }
    if let Some(err) = quoted_stderr(&out.stderr) {
        line.push_str(&format!(", stderr {err}"));
    }
    line
}

/// One child, its line said, its reply read.
async fn ask<H: Host>(
    host: &mut H,
    account: &Account,
    verb: Verb,
    stdin: &[u8],
) -> std::result::Result<crate::one_row_home::Reply, ChildFail> {
    let out = match host.person(account, verb, stdin).await {
        Ok(out) => out,
        Err(e) => {
            let why = format!("it could not be run: {e:#}");
            host.say(&format!(
                "{}'s one-row-home {}: {why}",
                account.name,
                verb.word()
            ));
            return Err(ChildFail { exit: None, why });
        }
    };
    let reply = reply_of(account, verb, &out);
    host.say(&child_line(account, verb, &out, reply.as_ref().ok()));
    reply
}

/// #4379 — the server and tenant of each enrollment `root`'s file holds: its
/// primary when it holds one, and every `[[orgs]]` entry. What `blank-prev`
/// is handed, and all of it: a `.prev` holds a moved enrollment when it holds
/// one of these, as [`held_by`] tells a person's enrollment root holds.
pub fn held_orgs(root: &AgentConfig) -> Vec<crate::one_row_home::HeldOrg> {
    use crate::one_row_home::HeldOrg;
    let primary = root.has_primary_enrollment().then(|| HeldOrg {
        server_url: root.server_url.clone(),
        tenant_id: root.tenant_id.clone(),
    });
    primary
        .into_iter()
        .chain(root.orgs.iter().map(|o| HeldOrg {
            server_url: o.server_url.clone(),
            tenant_id: o.tenant_id.clone(),
        }))
        .collect()
}

/// #4379 — whom the sweep asks, in uid order, and what each child is fed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sweep {
    pub accounts: Vec<Account>,
    pub stdin: Vec<u8>,
}

/// #4379 — the sweep's reads, every one of them root's own: `None`, with
/// nothing read past them, unless root's tree holds a conversion's records
/// ([`RootFile::Kept`], `root.json`, a uid folder), and nothing to do when
/// root's file holds no enrollment. Root's file is read and parsed as it is,
/// never through [`Host::load_root`], whose load writes it when it does not
/// load: the sweep writes nothing of root's. Then the accounts Read would ask
/// ([`accounts_to_ask`]), in uid order, console or not. A read of root's that
/// fails is one line, and the sweep stops: the next start asks again.
pub fn sweep_plan<H: Host>(host: &mut H) -> Option<Sweep> {
    let root = match converted_root(host) {
        Ok(Some(root)) => root,
        Ok(None) => return None,
        Err(e) => {
            host.say(&format!(
                "the sweep of people's config.toml.prev did not run: {e:#}"
            ));
            return None;
        }
    };
    let orgs = held_orgs(&root);
    if orgs.is_empty() {
        return None;
    }
    let stdin = serde_json::to_vec(&crate::one_row_home::HeldOrgs {
        v: crate::one_row_home::FORMAT,
        orgs,
    })
    .ok()?;
    let entries = host.users();
    let accounts = accounts_to_ask(&entries, |uid| host.account(uid)).accounts;
    Some(Sweep { accounts, stdin })
}

/// #4379 — root's file, parsed as it is, when root's tree holds a
/// conversion's records; `None` when it holds none.
fn converted_root<H: Host>(host: &H) -> Result<Option<AgentConfig>> {
    let records = host.read_root(RootFile::Kept)?.is_some()
        || host.read_root(RootFile::RootRecord)?.is_some()
        || !host.record_uids()?.is_empty();
    if !records {
        return Ok(None);
    }
    let bytes = host
        .read_root(RootFile::Config)?
        .with_context(|| format!("{ROOT_CONFIG} is not there"))?;
    let text =
        String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{ROOT_CONFIG} is not UTF-8"))?;
    crate::config::parse_text(&text, ROOT_CONFIG).map(Some)
}

/// #4379 — one `blank-prev` child per account of `sweep`, in its order, each
/// with its one line ([`ask`]); a child that fails is that line, and the next
/// person goes on.
pub async fn sweep_run<H: Host>(host: &mut H, sweep: &Sweep) {
    for account in &sweep.accounts {
        let _ = ask(host, account, Verb::BlankPrev, &sweep.stdin).await;
    }
}

/// #4379 — the sweep: [`sweep_plan`], then [`sweep_run`].
pub async fn sweep<H: Host>(host: &mut H) {
    if let Some(planned) = sweep_plan(host) {
        sweep_run(host, &planned).await;
    }
}

/// FR-147 — who is a person ("Which homes are people"): one `read` child per
/// account [`accounts_to_ask`] names, in uid order, and a person is an
/// account with a config, a plist or an old copy. Converting, a child that
/// does not answer, or a config that does not parse, stops Read; a revert
/// counts that account as one it could not give back (D5) and goes on.
pub struct Found {
    pub people: Vec<Person>,
    pub left_alone: Vec<(u32, String)>,
    /// `(account, why)`: an account whose child gave no answer.
    pub unread: Vec<(Account, String)>,
}

pub async fn find_people<H: Host>(host: &mut H, converting: bool) -> Result<Found> {
    use crate::one_row_home::{Held, Kind};
    let entries = host.users();
    let asked = accounts_to_ask(&entries, |uid| host.account(uid));
    let mut found = Found {
        people: Vec::new(),
        left_alone: asked.left_alone,
        unread: Vec::new(),
    };
    for account in asked.accounts {
        let seen = match ask(host, &account, Verb::Read, &[]).await {
            Ok(reply) => reply.read,
            Err(fail) => {
                if converting {
                    bail!(
                        "{}'s own process could not read their home: {}. Nothing has changed",
                        account.name,
                        fail.why
                    );
                }
                found.unread.push((account, fail.why));
                continue;
            }
        };
        let Some(seen) = seen else { continue };
        let (leads, alone) = entries_of_home(&entries, &account, &seen.home);
        found.left_alone.extend(alone);
        if !leads {
            continue;
        }
        let origin = format!(
            "{}/config.toml",
            folder_display(&account.home, seen.segment)
        );
        let config = match present(&seen.config) {
            Some((bytes, _)) => match std::str::from_utf8(bytes)
                .map_err(anyhow::Error::from)
                .and_then(|text| crate::config::parse_text(text, &origin))
            {
                Ok(cfg) => Some(cfg),
                Err(e) if converting => {
                    return Err(e.context(format!("reading {origin}. Nothing has changed")));
                }
                Err(_) => None,
            },
            None => None,
        };
        let has_plist = !matches!(seen.plist, Held::Absent);
        let has_config = !matches!(seen.config, Held::Absent);
        let legacy =
            seen.legacy.config.kind != Kind::Absent || seen.legacy.plist.kind != Kind::Absent;
        if has_config || has_plist || legacy {
            found.people.push(Person {
                account,
                config,
                has_plist,
                seen,
            });
        }
    }
    Ok(found)
}

/// Read: root's file, the root daemon connected, a person at the console,
/// and every person's half, each read by that person's own child.
pub async fn read_mac<H: Host>(host: &mut H) -> Result<Read> {
    if host.read_root(RootFile::Config)?.is_none() {
        bail!("{ROOT_CONFIG} is not here: this Mac has no root half to make one row of");
    }
    let root = host
        .load_root()
        .with_context(|| format!("reading {ROOT_CONFIG}"))?;
    let status = host
        .status()
        .await
        .context("the root daemon does not answer on its LocalAPI socket")?;
    if !status.connected {
        bail!("the root half is not connected to its server: one row needs it connected");
    }
    let console_uid = host.console_uid().context(
        "nobody is logged in at the console, and the verify needs a person's session: log in \
         and run it again",
    )?;
    let found = find_people(host, true).await?;
    Ok(Read {
        root,
        people: found.people,
        left_alone: found.left_alone,
        status,
        console_uid,
    })
}

/// The name of the account that owns a path, as root reads it.
fn owner_name(host: &impl Host, uid: Option<u32>) -> String {
    match uid {
        Some(0) => "root".to_string(),
        Some(uid) => host
            .account(uid)
            .map_or_else(|| format!("uid {uid}"), |a| a.name),
        None => "nobody it could read".to_string(),
    }
}

/// FR-147 — R1 to R5: why a conversion is refused at Read, before anything
/// changes, each line from the children's reports and root's own reads. The
/// console person's rights are asked once, and only for a refusal's line.
async fn refusals<H: Host>(host: &mut H, read: &Read, plan: &Plan) -> Vec<String> {
    use crate::one_row_home::{Held, Kind, ReadError};
    let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ").to_string();
    let mut out = Vec::new();
    for (index, p) in read.people.iter().enumerate() {
        let a = &p.account;
        let seen = &p.seen;
        let blanks = plan.people_after.iter().any(|(i, _)| *i == index);
        let at_console = a.uid == read.console_uid;
        let not_theirs = seen.folder.kind != Kind::Absent
            && (seen.folder.kind != Kind::Dir || seen.folder.uid != Some(a.uid));
        let r1 = p.has_plist && !seen.agents_dir.writable;
        let r3 = matches!(
            seen.config,
            Held::Unreadable {
                error: ReadError::Eacces,
                ..
            }
        );
        let folder = not_theirs && (blanks || at_console);
        if !(r1 || r3 || folder) {
            for (what, held) in [("config", &seen.config), ("LaunchAgent plist", &seen.plist)] {
                if let Held::Unreadable { error, uid, mode } = held {
                    out.push(format!(
                        "{}'s {what} could not be read by their own process ({error:?}; owner {}, \
                         mode {}), in {}",
                        a.name,
                        owner_name(&*host, *uid),
                        mode.map_or_else(|| "unknown".to_string(), |m| format!("{m:o}")),
                        folder_display(&a.home, seen.segment)
                    ));
                }
            }
            continue;
        }
        let rights = Rights {
            at_console,
            administrator: at_console && host.is_administrator(&a.name).await,
        };
        if r1 {
            let owner = owner_name(&*host, seen.agents_dir.uid);
            out.push(chown_words(a, seen, Target::AgentsDir, rights, &owner));
        }
        if r3 {
            let uid = match seen.config {
                Held::Unreadable { uid, .. } => uid,
                _ => None,
            };
            let owner = owner_name(&*host, uid);
            out.push(chown_words(a, seen, Target::Config, rights, &owner));
        }
        if folder {
            let owner = owner_name(&*host, seen.folder.uid);
            out.push(folder_words(a, seen, rights, &owner, &stamp));
        }
    }
    let console = read.console_uid;
    if !read.people.iter().any(|p| p.account.uid == console) && host.agent_loaded(console) {
        let why = read
            .left_alone
            .iter()
            .find(|(uid, _)| *uid == console)
            .map(|(_, line)| line.as_str());
        out.push(r5_words(console, why));
    }
    out
}

/// Every effect the command has, so the sequence runs against a fake in
/// tests. FR-147: no effect takes a path in a home. Root's own files are
/// [`RootFile`]s, and a person's files change only through that person's own
/// process, [`Host::person`].
#[async_trait]
pub trait Host: Send {
    /// One line of the command's account: printed, and kept in its log.
    fn say(&mut self, line: &str);
    /// One of root's files; `None` when it is not there.
    fn read_root(&self, file: RootFile) -> Result<Option<Vec<u8>>>;
    /// One of root's files written: a temporary file, `fsync`, `rename`,
    /// then the folder's `fsync`. Root's config is written over; any other
    /// file never over a name that is there. Its folders are root:wheel 700.
    fn write_root(&mut self, file: RootFile, bytes: &[u8]) -> Result<()>;
    /// FR-155 P3-2 — one of root's records replaced in one step: a
    /// temporary file of mode 600, `fsync`, `rename` over the name, then the
    /// folder's `fsync`. At every point the name holds the record before or
    /// the record after, each complete.
    fn replace_root(&mut self, file: RootFile, bytes: &[u8]) -> Result<()>;
    /// One of root's files removed; one that is not there is no error.
    fn remove_root(&mut self, file: RootFile) -> Result<()>;
    /// The uid folders under [`RECORDS`].
    fn record_uids(&self) -> Result<Vec<u32>>;
    /// `/etc/roomler/one-row/<uid>/` removed, with all it holds.
    fn remove_records_of(&mut self, uid: u32) -> Result<()>;
    /// Every other name directly under [`RECORDS`] than `root.json` and the
    /// uid folders: a temporary file a power loss left between its write and
    /// its rename.
    fn record_strays(&self) -> Result<Vec<String>>;
    /// `/etc/roomler/one-row/<name>` removed, `name` one of
    /// [`Host::record_strays`].
    fn remove_record_stray(&mut self, name: &str) -> Result<()>;
    /// Root's file, as the daemon reads it.
    fn load_root(&self) -> Result<AgentConfig>;
    /// Root's file written over by [`crate::config::save`], which is atomic.
    fn save_root(&mut self, cfg: &AgentConfig) -> Result<()>;
    /// `/Users`' entries, as root's `stat` reads them.
    fn users(&self) -> Vec<UsersEntry>;
    /// The account of `uid`, from the account database.
    fn account(&self, uid: u32) -> Option<Account>;
    /// The console user's uid; `None` at the login window.
    fn console_uid(&self) -> Option<u32>;
    /// `dseditgroup -o checkmember -m <name> admin`, as the package asks.
    async fn is_administrator(&mut self, name: &str) -> bool;
    /// Is `gui/<uid>/com.roomler.agent` loaded?
    fn agent_loaded(&mut self, uid: u32) -> bool;
    /// Boot it out by its label, and return once launchd no longer has it.
    fn bootout_agent(&mut self, uid: u32) -> Result<()>;
    /// `launchctl` with [`bootstrap_argv`]'s arguments.
    fn bootstrap(&mut self, argv: &[String]) -> Result<()>;
    /// #4092 — does a screen worker still run as `uid`: a process running
    /// exactly `<roomlerd> run --supervised`, in either form
    /// ([`crate::macos_supervisor::worker_commands`]), read from `ps` as the
    /// supervisor reads it ([`crate::macos_supervisor::stale_workers`]).
    /// `Err`: `ps` gave no answer in time.
    async fn gui_worker_runs(&mut self, uid: u32) -> Result<bool>;
    /// `launchctl kickstart gui/<uid>/com.roomler.agent`, without `-k`: it
    /// starts the job if it is not running, and does nothing if it is.
    fn kickstart_agent(&mut self, uid: u32) -> Result<()>;
    /// `roomlerd one-row-home <verb>` as `account` ([`spawn_plan`]), fed
    /// `stdin`, within [`CHILD_DEADLINE`].
    async fn person(&mut self, account: &Account, verb: Verb, stdin: &[u8]) -> Result<ChildOutput>;
    /// The root daemon's answer to `Status`.
    async fn status(&mut self) -> Result<NodeStatus>;
    /// `launchctl kickstart -k system/com.roomler.daemon`.
    fn kickstart(&mut self) -> Result<()>;
    async fn sleep(&mut self, d: Duration);
    /// Time since an arbitrary start: the clock every wait is measured on, a
    /// status read that hangs included.
    fn now(&self) -> Duration;
    /// FR-155 P2 — the splice's kill switch, `ROOMLERD_ONE_ROW_SPLICE`: on
    /// unless it is `0`, `false`, `no` or `off` ([`tunnel_core::env::flag`]).
    fn splice_on(&self) -> bool;
    /// FR-155 P3-4 — the re-key's kill switch, `ROOMLERD_CREDENTIAL_ROTATION`,
    /// by the name and default root's daemon reads it
    /// ([`crate::credential_rotation::SWITCH`]): on unless it is `0`, `false`,
    /// `no` or `off` ([`tunnel_core::env::flag`]). At 0 the conversion writes
    /// no `rekey.json`.
    fn rekey_on(&self) -> bool;
    /// FR-155 P3 — the one-row lock ([`ONE_ROW_LOCK`]), tried once without
    /// waiting: `Ok(true)` once this run holds it, `Ok(false)` while another
    /// process does. Held until [`Host::unlock_one_row`] or this process's
    /// end. [`take_one_row_lock`] waits for it.
    fn try_lock_one_row(&mut self) -> Result<bool>;
    /// FR-155 P3 — lets go of the one-row lock, where this run holds it.
    fn unlock_one_row(&mut self);
}

/// What the apply has done so far, which is exactly what its undo puts back.
#[derive(Debug, Default)]
struct Done {
    /// Root's kept copy and `root.json`: marked before each write.
    kept_root: bool,
    /// The uids whose records were begun, each marked before its first write.
    records: Vec<u32>,
    /// Indexes into [`Read::people`] of the agents booted out.
    booted_out: Vec<usize>,
    /// #4097 — each person whose agent's save as the bootout stopped it moved
    /// only its own run state ([`since_read`]), with that second `read`: root
    /// keeps it instead of Read's, `convert` acts on it, and the undo puts it
    /// back.
    reread: Vec<(usize, crate::one_row_home::ReadAnswer)>,
    /// FR-155 P3-4 — `rekey.json` was written: marked before the write.
    wrote_rekey: bool,
    /// Root's file was written.
    wrote_root: bool,
    /// Indexes into [`Read::people`], each pushed before its `convert` is
    /// started: one the deadline stopped after its rename changed the file
    /// all the same.
    started: Vec<usize>,
    /// #4097 — each person whose `convert` their own process refused with an
    /// exit it raises only before its first change ([`before_any_change`]),
    /// and that exit. The undo writes nothing back to them.
    refused: Vec<(usize, crate::one_row_home::Exit)>,
    /// The daemon was asked to restart onto the new files.
    restarted: bool,
}

impl Done {
    /// What root kept last of person `index`: the second `read`'s, else
    /// Read's.
    fn kept<'a>(&'a self, read: &'a Read, index: usize) -> &'a crate::one_row_home::ReadAnswer {
        self.reread
            .iter()
            .find(|(i, _)| *i == index)
            .map_or(&read.people[index].seen, |(_, seen)| seen)
    }
}

/// A record's bytes.
fn json<T: serde::Serialize>(value: &T) -> Result<Vec<u8>> {
    serde_json::to_vec_pretty(value).context("writing a record")
}

/// The release and the time (UTC) a record carries. FR-155 P3-2: root's
/// daemon stamps each `rekey.json` entry it writes with them too.
pub(crate) fn written_by() -> (String, String) {
    (
        crate::one_row_home::VERSION.to_string(),
        chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
    )
}

/// `record.json` for a person whose files root keeps as `seen` reports them.
fn person_record(
    account: &Account,
    seen: &crate::one_row_home::ReadAnswer,
    release: &str,
    at: &str,
) -> PersonRecord {
    PersonRecord {
        v: RECORD_FORMAT,
        uid: account.uid,
        uuid: account.uuid.clone(),
        name: account.name.clone(),
        segment: seen.segment,
        config: FileRecord::of(present(&seen.config)),
        plist: FileRecord::of(present(&seen.plist)),
        release: release.to_string(),
        at: at.to_string(),
    }
}

/// FR-155 P3-4 — `rekey.json` as the conversion writes it: one `pending` entry
/// per [`Plan::rekey`], in its order, with no rotation key, stamped as root's
/// other records of the run are.
fn rekey_record(plan: &Plan, release: &str, at: &str) -> RekeyRecord {
    RekeyRecord {
        v: RECORD_FORMAT,
        entries: plan
            .rekey
            .iter()
            .map(|r| RekeyEntry {
                label: r.label.clone(),
                server_url: r.server_url.clone(),
                tenant_id: r.tenant_id.clone(),
                agent_id: r.agent_id.clone(),
                from_gen: r.from_gen,
                state: RekeyState::Pending,
                rotation_key: None,
                release: release.to_string(),
                at: at.to_string(),
            })
            .collect(),
    }
}

/// The conversion as the command runs it: Read ([`read_mac`]), then
/// [`migrate`]. FR-155 P3: a run that can change something holds the one-row
/// lock from before its Read ([`take_one_row_lock`]) to its report, where
/// [`apply`] lets go of it (P3-4), or to its end where it ends sooner; a
/// `--dry-run` takes none and never waits.
pub async fn convert_main<H: Host>(
    host: &mut H,
    dry_run: bool,
    confirm: impl FnOnce(&Plan) -> Result<()>,
) -> Result<()> {
    if dry_run {
        let read = read_mac(host).await?;
        return migrate(host, &read, true, confirm).await;
    }
    take_one_row_lock(host).await?;
    let ran = async {
        let read = read_mac(host).await?;
        migrate(host, &read, false, confirm).await
    }
    .await;
    host.unlock_one_row();
    ran
}

/// FR-155 P3 — the one-row lock ([`ONE_ROW_LOCK`]) for a conversion or a
/// revert that can change something: tried every [`POLL`] on the host's
/// clock, for [`LOCK_WITHIN`] at most. Past it the run is refused before it
/// reads anything, so nothing has changed.
async fn take_one_row_lock<H: Host>(host: &mut H) -> Result<()> {
    let start = host.now();
    loop {
        let taken = host.try_lock_one_row().with_context(|| {
            format!("taking the one-row lock {ONE_ROW_LOCK}: nothing has changed")
        })?;
        if taken {
            return Ok(());
        }
        if host.now().saturating_sub(start) >= LOCK_WITHIN {
            bail!(
                "{ONE_ROW_LOCK} is held by another `roomlerd one-row` run or its `--revert`, by a \
                 root `roomlerd` verb, or by a write of root's daemon: waited {} s for it. Nothing \
                 has changed: run this again once it is free",
                LOCK_WITHIN.as_secs()
            );
        }
        host.sleep(POLL).await;
    }
}

/// Everything after Read: the plan, said, and its refusals; then, unless only
/// the plan was asked for (`--dry-run`), `confirm` and the apply. `confirm`
/// sees the plan it confirms ([`plan_digest`]).
pub async fn migrate<H: Host>(
    host: &mut H,
    read: &Read,
    dry_run: bool,
    confirm: impl FnOnce(&Plan) -> Result<()>,
) -> Result<()> {
    let mut plan = plan(&read.root, &read.people)?;
    // FR-155 P3-4 — with the re-key's switch at 0 the conversion records no
    // new credentials, and converts as before P3. Read once, here: what is
    // said, confirmed and applied all follow it.
    if !host.rekey_on() {
        plan.rekey.clear();
    }
    for line in describe(read, &plan) {
        host.say(&line);
    }
    let leftovers = leftover_copies(
        host.read_root(RootFile::Kept)?.is_some(),
        host.read_root(RootFile::RootRecord)?.is_some(),
        host.read_root(RootFile::Rekey)?.is_some(),
        &host.record_uids()?,
        &host.record_strays()?,
        &read.people,
    );
    if !leftovers.is_empty() {
        bail!(
            "copies from an earlier migration are still here: {}. `sudo roomlerd one-row \
             --revert` puts them back; remove them to migrate again. Nothing has changed",
            leftovers.join(", ")
        );
    }
    let mut agents_loaded = false;
    for p in &read.people {
        agents_loaded |= host.agent_loaded(p.account.uid);
    }
    if plan.items.is_empty()
        && !agents_loaded
        && !read.people.iter().any(|p| p.has_plist)
        && read.root.macos_supervise_gui_worker
        && read.root.macos_one_row
    {
        host.say("this Mac is one row already: nothing to do");
        return Ok(());
    }
    // #4312 — a Mac with something to do is restarted, by the apply and by
    // its undo, and on that stop an ephemeral row deletes itself (FR-51). A
    // Mac with nothing to do is stopped by nothing: it is left alone above.
    if read.root.ephemeral {
        return Err(ephemeral_root(&read.root));
    }
    let refused = refusals(host, read, &plan).await;
    if !refused.is_empty() {
        for line in &refused {
            host.say(line);
        }
        bail!(
            "one row is refused for the {} reason(s) above: nothing has changed",
            refused.len()
        );
    }
    if dry_run {
        host.say("--dry-run: nothing has changed");
        return Ok(());
    }
    confirm(&plan)?;
    apply(host, read, &plan).await
}

/// What a person said yes to, as one number. On a Mac the command applies a
/// plan in a detached copy of itself, which goes ahead only if its own plan
/// has the digest of the one that was said. It hashes what the plan does, and
/// FR-147: the sha256 of each file a `convert` acts on, so the copy applies
/// only the bytes it showed. Not what Read saw beside it, so a status that
/// moved in between is not another plan. `DefaultHasher::new` has fixed keys,
/// so one binary agrees with itself.
pub fn plan_digest(plan: &Plan) -> u64 {
    use crate::one_row_home::Expect;
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    plan.items.hash(&mut h);
    for org in &plan.root_after.orgs {
        (&org.label, &org.server_url, &org.tenant_id, &org.agent_id).hash(&mut h);
    }
    (
        plan.root_after.macos_supervise_gui_worker,
        plan.root_after.macos_one_row,
    )
        .hash(&mut h);
    for (index, _) in &plan.people_after {
        index.hash(&mut h);
    }
    for c in &plan.converts {
        c.person.hash(&mut h);
        for expect in [c.config, c.plist] {
            match expect {
                Expect::Absent => 0u8.hash(&mut h),
                Expect::Sha256(sum) => (1u8, sum).hash(&mut h),
            }
        }
    }
    // FR-155 P3-4 — the new credentials `rekey.json` records: the copy
    // records only those that were said.
    plan.rekey.hash(&mut h);
    h.finish()
}

/// [`plan_digest`]'s twin for `--revert`: each step the revert takes.
pub fn revert_digest(r: &Revert) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::hash::DefaultHasher::new();
    r.root_kept.as_deref().map(sha256_hex).hash(&mut h);
    (r.supervised, &r.unfinished, &r.strays).hash(&mut h);
    // #4122 — whose LaunchAgent it bootstraps for a keep that never finished.
    r.unfinished_agent.as_ref().map(|a| a.uid).hash(&mut h);
    // #4227 — whether the job of the person given back is loaded: the plan's
    // words for them turn on it.
    r.agent_loaded.hash(&mut h);
    for p in &r.people {
        p.uid.hash(&mut h);
        match &p.back {
            Back::Record { record, .. } => {
                (&record.uuid, &record.config.sha256, &record.plist.sha256).hash(&mut h)
            }
            Back::Legacy => "legacy".hash(&mut h),
        }
    }
    // FR-155 P2b — each `next.json` that goes in place first.
    for n in &r.next {
        (n.uid, sha256_hex(&n.bytes)).hash(&mut h);
    }
    // FR-155 P2 — what each half takes of root's file as the plan read it:
    // root's file changed after the plan was said is another plan.
    for s in &r.splices {
        (s.uid, &s.labels).hash(&mut h);
        match &s.how {
            SpliceHow::Record { config, .. } => ("record", sha256_hex(config)).hash(&mut h),
            SpliceHow::Legacy { stdin, .. } => ("legacy", sha256_hex(stdin)).hash(&mut h),
        }
    }
    r.splice_stop.is_some().hash(&mut h);
    // FR-155 P3 — whether `rekey.json` goes with root's records. Its entries'
    // states decide only the refusal, which the applying run reads again.
    r.rekey.is_some().hash(&mut h);
    h.finish()
}

/// From Keep to Report. Any step that fails puts back everything done before
/// it, so the Mac is as it was. FR-155 P3-4: once the report is said, the
/// one-row lock is let go, so root's daemon's looks can take it, and
/// [`settle`] says where each moved enrollment's new credentials stand. The
/// conversion has taken by then: whatever it reads, the apply succeeds.
pub async fn apply<H: Host>(host: &mut H, read: &Read, plan: &Plan) -> Result<()> {
    let mut done = Done::default();
    match steps(host, read, plan, &mut done).await {
        Ok(after) => {
            report(host, read, plan, &after);
            host.unlock_one_row();
            settle(host, plan, &after).await;
            Ok(())
        }
        Err(e) => {
            host.say(&format!("stopped: {e:#}"));
            host.say("putting back everything this run changed");
            let problems = undo(host, read, &done).await;
            if problems.is_empty() {
                host.say("the Mac is as it was");
                Err(e.context("one row did not take, and the Mac is as it was"))
            } else {
                for p in &problems {
                    host.say(&format!("could not put back: {p}"));
                }
                Err(e.context(format!(
                    "one row did not take, and {} thing(s) could not be put back (above)",
                    problems.len()
                )))
            }
        }
    }
}

async fn steps<H: Host>(
    host: &mut H,
    read: &Read,
    plan: &Plan,
    done: &mut Done,
) -> Result<NodeStatus> {
    let (release, at) = written_by();
    // K1: root's kept copy, then `root.json`.
    let root_bytes = host
        .read_root(RootFile::Config)?
        .with_context(|| format!("{ROOT_CONFIG} is gone"))?;
    done.kept_root = true;
    host.write_root(RootFile::Kept, &root_bytes)
        .context("keeping a copy of root's file")?;
    let record = RootRecord {
        v: RECORD_FORMAT,
        kept_sha256: sha256_hex(&root_bytes),
        kept_len: root_bytes.len() as u64,
        macos_supervise_gui_worker: read.root.macos_supervise_gui_worker,
        release: release.clone(),
        at: at.clone(),
    };
    host.write_root(RootFile::RootRecord, &json(&record)?)
        .context("writing root.json")?;
    host.say(&format!(
        "kept: {ROOT_CONFIG}.{KEPT_EXT}, and {RECORDS}/root.json"
    ));
    // K2: each person's files, in root's tree, `record.json` last.
    for c in &plan.converts {
        let p = &read.people[c.person];
        let uid = p.account.uid;
        done.records.push(uid);
        let config = present(&p.seen.config);
        let plist = present(&p.seen.plist);
        for (part, file) in [(Part::Config, config), (Part::Plist, plist)] {
            if let Some((bytes, _)) = file {
                host.write_root(RootFile::Person { uid, part }, bytes)
                    .with_context(|| format!("keeping {}'s files", p.account.name))?;
            }
        }
        let record = person_record(&p.account, &p.seen, &release, &at);
        host.write_root(
            RootFile::Person {
                uid,
                part: Part::Record,
            },
            &json(&record)?,
        )
        .with_context(|| format!("keeping {}'s files", p.account.name))?;
        host.say(&format!(
            "kept: {}'s files, in {RECORDS}/{uid}",
            p.account.name
        ));
    }
    // LaunchAgent, by its label: a loaded LaunchAgent makes the supervisor
    // stand down (`macos_supervisor::decide`). The plist goes in `convert`.
    for (index, person) in read.people.iter().enumerate() {
        let uid = person.account.uid;
        if host.agent_loaded(uid) {
            host.bootout_agent(uid)
                .with_context(|| format!("booting out {}'s LaunchAgent", person.account.name))?;
            host.say(&format!("booted out: gui/{uid}/com.roomler.agent"));
            done.booted_out.push(index);
        }
    }
    // #4097 — read again. A booted-out agent's graceful stop saves its config
    // (`mark_clean_shutdown`), and in its first five minutes that save moves
    // `last_run_unhealthy`. A save that moved only the agent's own run state
    // is kept again and converted from; anything else that moved stops the
    // conversion here, before root's file.
    for c in &plan.converts {
        if !done.booted_out.contains(&c.person) {
            continue;
        }
        let p = &read.people[c.person];
        let changed = |what: &str| {
            anyhow::anyhow!(
                "{}'s files: this Mac changed after the plan was said: {what}",
                p.account.name
            )
        };
        let now = match ask(host, &p.account, Verb::Read, &[]).await {
            Ok(reply) => reply
                .read
                .ok_or_else(|| changed("their own process read nothing"))?,
            Err(f) => {
                return Err(changed(&format!(
                    "their own process could not read them again ({})",
                    f.why
                )));
            }
        };
        match since_read(&p.seen, &now) {
            Since::Same => {}
            Since::RunState(moved) => {
                rekeep(host, &p.account, &now, &release, &at)
                    .with_context(|| format!("keeping {}'s files again", p.account.name))?;
                host.say(&rekept_line(&p.account.name, &moved));
                done.reread.push((c.person, now));
            }
            Since::Changed(what) => return Err(changed(what)),
        }
    }
    // FR-155 P3-4 — `rekey.json`, before root's file, in one replace through
    // P3-2's writer, under the one-row lock this run holds. A stop from here
    // on leaves it with each entry `pending`, from which root's daemon gives
    // the new credentials once root's file holds the moved enrollments.
    if !plan.rekey.is_empty() {
        done.wrote_rekey = true;
        host.replace_root(RootFile::Rekey, &json(&rekey_record(plan, &release, &at))?)
            .with_context(|| format!("writing {RECORDS}/{REKEY_NAME}"))?;
        host.say(&format!(
            "written: {RECORDS}/{REKEY_NAME}: new credentials pending for {}",
            labels_words(&plan.rekey_labels())
        ));
    }
    // Root's file.
    done.wrote_root = true;
    host.save_root(&plan.root_after)
        .with_context(|| format!("writing {ROOT_CONFIG}"))?;
    host.say(&format!("written: {ROOT_CONFIG}"));
    // Each person's files, by their own process, on the bytes root kept last.
    for c in &plan.converts {
        let p = &read.people[c.person];
        done.started.push(c.person);
        // #4097 — the second `read`'s config, where root keeps that instead.
        let config = match done.reread.iter().find(|(i, _)| *i == c.person) {
            Some((_, now)) => crate::one_row_home::Expect::of(present(&now.config).map(|(b, _)| b)),
            None => c.config,
        };
        let verb = Verb::Convert {
            config,
            plist: c.plist,
        };
        let reply = match ask(host, &p.account, verb, &[]).await {
            Ok(reply) => reply,
            Err(f) => {
                if let Some(exit) = f.exit.filter(|e| before_any_change(*e)) {
                    done.refused.push((c.person, exit));
                }
                bail!("{}'s files: {}", p.account.name, f.why);
            }
        };
        let config_sha256 = reply.convert.and_then(|a| a.config_sha256);
        let after = AfterRecord {
            v: RECORD_FORMAT,
            config_sha256,
        };
        host.write_root(
            RootFile::Person {
                uid: p.account.uid,
                part: Part::After,
            },
            &json(&after)?,
        )
        .with_context(|| format!("writing {}'s after.json", p.account.name))?;
        host.say(&format!(
            "written by {}'s own process: no enrollment left in their file{}",
            p.account.name,
            if p.has_plist {
                ", and their LaunchAgent plist removed"
            } else {
                ""
            }
        ));
    }
    // Restart. Marked before the ask: whatever `kickstart` answers, the undo
    // restarts the daemon onto the files it puts back.
    host.say("restarting the daemon: live sessions end now");
    done.restarted = true;
    let leaving = host.status().await.ok().map(|s| DaemonInstance::of(&s));
    host.kickstart().context("restarting the daemon")?;
    wait_for_new_daemon(host, leaving, RESTART_WITHIN).await?;
    // Verify.
    verify(host, &plan.moved_labels(), VERIFY_WITHIN).await
}

/// `put-back`'s stdin from the bytes Read kept of a person's files.
fn kept_of(seen: &crate::one_row_home::ReadAnswer) -> crate::one_row_home::Kept {
    let config = present(&seen.config);
    let plist = present(&seen.plist);
    crate::one_row_home::Kept {
        v: crate::one_row_home::FORMAT,
        config: config.map(|(b, _)| b.to_vec()),
        config_mode: config.map(|(_, m)| m),
        plist: plist.map(|(b, _)| b.to_vec()),
        plist_mode: plist.map(|(_, m)| m),
    }
}

/// The mode [`crate::config::save`] gives every config it writes: a
/// temporary file made 0600, then renamed over the config. So a config the
/// agent saves is 0600, whatever wrote it before.
pub const SAVED_CONFIG_MODE: u32 = 0o600;

/// #4097 — what a person's second `read`, once their agent was booted out,
/// found moved since Read's.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Since {
    /// Nothing: every entry and both files as Read found them.
    Same,
    /// Only the config, and only as the agent's own save leaves it: the same
    /// owner, Read's mode or [`SAVED_CONFIG_MODE`], and a text whose other keys
    /// are Read's ([`crate::config::run_state_moved`]). The run-state keys
    /// that moved.
    RunState(Vec<&'static str>),
    /// Anything else: what moved, for the line that stops the conversion.
    Changed(&'static str),
}

/// #4097 — Read's answer for a person against the one their own process gave
/// again after the bootout. Every entry but the config must be as it was, and
/// the config may be a save of the agent's own run state alone.
pub fn since_read(
    then: &crate::one_row_home::ReadAnswer,
    now: &crate::one_row_home::ReadAnswer,
) -> Since {
    use crate::one_row_home::Held;
    let rest = [
        (then.home == now.home, "their home changed"),
        (then.library == now.library, "their Library folder changed"),
        (
            then.support == now.support,
            "their Application Support folder changed",
        ),
        (
            then.agents_dir == now.agents_dir,
            "their LaunchAgents folder changed",
        ),
        (
            then.folder == now.folder && then.segment == now.segment,
            "their roomler folder changed",
        ),
        (then.plist == now.plist, "their LaunchAgent plist changed"),
        (
            then.legacy == now.legacy,
            "an old copy's name in their roomler folder changed",
        ),
        (
            then.legacy_config == now.legacy_config,
            "the config an earlier release kept in their roomler folder changed",
        ),
    ];
    if let Some((_, what)) = rest.into_iter().find(|(same, _)| !same) {
        return Since::Changed(what);
    }
    if then.config == now.config {
        return Since::Same;
    }
    let (
        Held::Present {
            bytes: was,
            uid: was_uid,
            mode: was_mode,
        },
        Held::Present {
            bytes: is,
            uid: is_uid,
            mode: is_mode,
        },
    ) = (&then.config, &now.config)
    else {
        return Since::Changed("their config changed");
    };
    if was_uid != is_uid {
        return Since::Changed("their config's owner changed");
    }
    if is_mode != was_mode && *is_mode != SAVED_CONFIG_MODE {
        return Since::Changed("their config's mode changed");
    }
    match (std::str::from_utf8(was), std::str::from_utf8(is)) {
        (Ok(was), Ok(is)) => match crate::config::run_state_moved(was, is) {
            Some(moved) => Since::RunState(moved),
            None => Since::Changed("their config changed beyond its daemon's own run state"),
        },
        _ => Since::Changed("their config changed"),
    }
}

/// #4097 — a person's config kept again, from their second `read`, in K2's
/// order, so that `--revert` reads a stop at any point right: `record.json`
/// goes first, which leaves an unfinished Keep (no live file of theirs has
/// been changed by this run yet), then the config's copy is replaced, and
/// `record.json` is written again, last. The plist's copy stays: the second
/// `read` found the plist as Read did.
fn rekeep<H: Host>(
    host: &mut H,
    account: &Account,
    now: &crate::one_row_home::ReadAnswer,
    release: &str,
    at: &str,
) -> Result<()> {
    keep_again(
        host,
        account.uid,
        present(&now.config).map(|(bytes, _)| bytes),
        &person_record(account, now, release, at),
    )
}

/// #4097, FR-155 P2 — the config root keeps of `uid` replaced by `config`, in
/// [`rekeep`]'s order: `record.json` removed, then the config, the new config
/// written, and `record` written last. `--revert`'s step 2 keeps a spliced
/// config this way, so the check in [`give_back`] holds for its bytes, and
/// since P2b only between `next.json` written and removed ([`keep_spliced`]).
fn keep_again<H: Host>(
    host: &mut H,
    uid: u32,
    config: Option<&[u8]>,
    record: &PersonRecord,
) -> Result<()> {
    let file = |part| RootFile::Person { uid, part };
    host.remove_root(file(Part::Record))?;
    host.remove_root(file(Part::Config))?;
    if let Some(bytes) = config {
        host.write_root(file(Part::Config), bytes)?;
    }
    host.write_root(file(Part::Record), &json(record)?)
}

/// FR-155 P2b — a spliced config kept by `--revert`'s step 2 so that a stop
/// at any point leaves `uid`'s folder with a `record.json` that parses or a
/// complete `next.json`: `next.json` first, create-only, holding `config`
/// and `record` in full; then [`keep_again`]; then `next.json` removed
/// ([`put_next`]).
fn keep_spliced<H: Host>(
    host: &mut H,
    uid: u32,
    config: &[u8],
    record: &PersonRecord,
) -> Result<()> {
    let next = NextRecord {
        v: RECORD_FORMAT,
        config: std::str::from_utf8(config)
            .context("a spliced config is text")?
            .to_string(),
        record: record.clone(),
    };
    host.write_root(RootFile::Next { uid }, &json(&next)?)?;
    put_next(host, uid, &next)
}

/// FR-155 P2b — what `next.json` holds, put in place in [`rekeep`]'s order
/// ([`keep_again`]), and `next.json` removed only after `record.json` names
/// its config.
fn put_next<H: Host>(host: &mut H, uid: u32, next: &NextRecord) -> Result<()> {
    keep_again(host, uid, Some(next.config.as_bytes()), &next.record)?;
    host.remove_root(RootFile::Next { uid })
}

/// #4097 — the line a person kept again is said with.
fn rekept_line(name: &str, moved: &[&str]) -> String {
    let moved = if moved.is_empty() {
        "none of its values, only how the file is written".to_string()
    } else {
        moved.join(", ")
    };
    format!(
        "{name}'s daemon saved their config as it stopped, moving only its own run state \
         ({moved}): root keeps that save instead, and their files are converted from it"
    )
}

/// #4097 — the exits a person's `convert` raises only before its first
/// change: 2, its checks of itself (`one_row_home::run`); 3, both live files
/// checked against the bytes root kept before either changes; 4, both
/// folders checked writable, the same. Exit 1 can follow the plist's removal,
/// and a deadline or a signal can follow anything.
pub fn before_any_change(exit: crate::one_row_home::Exit) -> bool {
    use crate::one_row_home::Exit;
    matches!(exit, Exit::Refused | Exit::Changed | Exit::NotWritable)
}

/// Puts back what [`steps`] did: root's file first, then every person whose
/// `convert` was started, answered or not, but one whose process refused
/// before any change ([`before_any_change`]), each from the bytes root kept
/// last of them; then a restart onto them where the conversion had restarted,
/// then the LaunchAgents (#4092: only once that restart answered, through
/// [`start_agent`]; at once where none was needed). Each failure is said and
/// the rest still run. Root's records go only once that restart answered (or
/// none was needed): until then they are how `--revert` finishes the job.
///
/// #4097 — when root's file did not go back, no LaunchAgent starts and every
/// record stays. Where the conversion had restarted, which it does only once
/// every `convert` answered, nothing else is undone either: nobody's files go
/// back and nothing restarts again, so the Mac stays converted, one row,
/// rather than holding each moved enrollment twice, in root's file and in a
/// person's put back. Where it had not, a person may be half converted: their
/// files still go back, and nothing restarts.
///
/// FR-155 P2 — each person's config goes back with the splice of root's file
/// as the undo reads it, before root's file goes back ([`splice_kept`]). A
/// conversion gives no enrollment other credentials before it commits, so
/// that splice is the kept bytes, and the undo's result does not rest on the
/// order of its steps.
///
/// FR-155 P3-4 — `rekey.json`, where the run wrote it, is removed before all
/// of that, so every road out of the undo leaves none. Where the Mac then
/// stays converted, root's daemon records its moved enrollments again
/// `CLEAN_RUN_THRESHOLD_SECS` after it starts on the one-row file (P4,
/// [`existing`]), and `--revert` splices root's current credentials into each
/// person's half (P2).
async fn undo<H: Host>(host: &mut H, read: &Read, done: &Done) -> Vec<String> {
    let mut problems = Vec::new();
    // FR-155 P3-4 — `rekey.json` goes first, so no road out of the undo leaves
    // it. The run holds the one-row lock through its undo, so root's daemon
    // has written nothing to it: each entry is `pending`, as written.
    if done.wrote_rekey {
        match host.remove_root(RootFile::Rekey) {
            Ok(()) => host.say(&format!(
                "{RECORDS}/{REKEY_NAME} is gone: where {ROOT_CONFIG} goes back, root's daemon \
                 asks no new credentials for what this run moved; where the Mac stays one row, it \
                 records them again {} s after it starts on the one-row file",
                crate::config::CLEAN_RUN_THRESHOLD_SECS
            )),
            Err(e) => problems.push(format!("{RECORDS}/{REKEY_NAME}: {e:#}")),
        }
    }
    let mut root_back = true;
    // FR-155 P2 — root's file as the undo reads it, before it goes back: each
    // person put back gets the splice of it, as `--revert` gives. One that is
    // not there or does not parse gives nothing.
    let root_now = match done.wrote_root {
        true => host
            .read_root(RootFile::Config)
            .ok()
            .flatten()
            .and_then(|bytes| String::from_utf8(bytes).ok())
            .and_then(|text| crate::config::parse_text(&text, ROOT_CONFIG).ok()),
        false => None,
    };
    if done.wrote_root {
        let back = match host.read_root(RootFile::Kept) {
            Ok(Some(kept)) => host.write_root(RootFile::Config, &kept),
            Ok(None) => Err(anyhow::anyhow!("its kept copy is not there")),
            Err(e) => Err(e),
        };
        match back {
            Ok(()) => host.say(&format!("put back: {ROOT_CONFIG}")),
            Err(e) => {
                root_back = false;
                problems.push(format!(
                    "{ROOT_CONFIG} (its copy is {ROOT_CONFIG}.{KEPT_EXT}): {e:#}"
                ));
            }
        }
    }
    // #4097 — root's file is still the converted one, and the conversion had
    // restarted, which it does only once every `convert` answered: every
    // person is converted, and root's `[[orgs]]` hold their enrollments, one
    // row. A person's files put back would hold those enrollments as well, and
    // their next login would load the plist put back beside root's daemon. So
    // nothing more is undone, and every record stays for `--revert`.
    if !root_back && done.restarted {
        host.say(&format!(
            "{ROOT_CONFIG} did not go back after the restart, so the Mac stays converted (one \
             row): nobody's files are put back, no LaunchAgent starts, and every record stays in \
             {RECORDS}; `sudo roomlerd one-row --revert` finishes the job"
        ));
        return problems;
    }
    let mut not_back = Vec::new();
    for &index in &done.started {
        let p = &read.people[index];
        // #4097 — their process changed nothing: what is there is theirs, their
        // agent's own save included.
        if let Some((_, exit)) = done.refused.iter().find(|(i, _)| *i == index) {
            host.say(&format!(
                "not put back: {}'s files, which their own process left as they were (exit {})",
                p.account.name,
                exit.code()
            ));
            continue;
        }
        let mut kept = kept_of(done.kept(read, index));
        if let (Some(root_now), Some(config)) = (&root_now, &kept.config) {
            let origin = root_path(RootFile::Person {
                uid: p.account.uid,
                part: Part::Config,
            });
            match splice_kept(config, root_now, &origin) {
                Ok(Some(s)) => {
                    host.say(&format!(
                        "{}'s config goes back with root's current credentials for {}",
                        p.account.name,
                        labels_words(&s.labels)
                    ));
                    kept.config = Some(s.bytes);
                }
                Ok(None) => {}
                Err(e) => problems.push(format!(
                    "{}'s config with root's current credentials: {e:#}",
                    p.account.name
                )),
            }
        }
        let stdin = match serde_json::to_vec(&kept) {
            Ok(stdin) => stdin,
            Err(e) => {
                problems.push(format!("{}'s files: {e}", p.account.name));
                not_back.push(p.account.uid);
                continue;
            }
        };
        match ask(host, &p.account, Verb::PutBack, &stdin).await {
            Ok(_) => host.say(&format!(
                "put back by {}'s own process: their files",
                p.account.name
            )),
            Err(f) => {
                problems.push(format!(
                    "{}'s files (root keeps them in {RECORDS}/{}): {}",
                    p.account.name, p.account.uid, f.why
                ));
                not_back.push(p.account.uid);
            }
        }
    }
    // #4097 — root's file may still be the converted one, and the conversion
    // stopped before its restart: at root's file, at a person's `convert` or
    // at their `after.json`, so a person may be half converted, and their files
    // went back above. Root's `[[orgs]]` would hold the enrollments moved out
    // of them: an agent started on one of those would run it beside root's
    // daemon once that daemon starts on root's file. So none starts, nothing
    // restarts, and every record stays for `--revert`, the console person's
    // bootstrap included.
    if !root_back {
        for &index in &done.booted_out {
            problems.push(format!(
                "gui/{}/com.roomler.agent: not bootstrapped, as {ROOT_CONFIG} did not go back",
                read.people[index].account.uid
            ));
        }
        host.say(&format!(
            "{ROOT_CONFIG} did not go back, so no LaunchAgent starts and every record stays in \
             {RECORDS}. At the daemon's next start (a reboot or an update) it reads {ROOT_CONFIG} \
             as it is now, which may still be the converted one, so run `--revert` before then: \
             `sudo roomlerd one-row --revert` finishes the job"
        ));
        return problems;
    }
    let mut answered = true;
    // #4092 — the LaunchAgents go last. After the conversion's restart the
    // one-row daemon's screen worker held the person's lock until that daemon
    // left, so they wait for this restart's answer and for that worker. With
    // supervision on in root's file put back, the restarted daemon's own
    // supervisor hands each agent back, so they do not wait. `None`: none load.
    let start = if done.restarted {
        host.say("restarting the daemon onto the files put back");
        let leaving = host.status().await.ok().map(|s| DaemonInstance::of(&s));
        let back = match host.kickstart() {
            Ok(()) => wait_for_new_daemon(host, leaving, RESTART_WITHIN).await,
            Err(e) => Err(e),
        };
        match back {
            Ok(status) => {
                host.say(&format!(
                    "the daemon is back{}",
                    if status.connected {
                        ", connected"
                    } else {
                        ", not connected yet"
                    }
                ));
                Some(!read.root.macos_supervise_gui_worker)
            }
            Err(e) => {
                answered = false;
                problems.push(format!(
                    "the restart onto the files put back: {e:#}. `sudo launchctl kickstart -k \
                     system/com.roomler.daemon` retries it"
                ));
                for &index in &done.booted_out {
                    problems.push(not_bootstrapped(host, read.people[index].account.uid));
                }
                None
            }
        }
    } else {
        // No restart, so no one-row worker ran: they load at once.
        Some(false)
    };
    if let Some(wait) = start {
        for &index in &done.booted_out {
            let a = &read.people[index].account;
            if let Err(e) = start_agent(host, a.uid, &a.home, wait).await {
                problems.push(format!("gui/{}/com.roomler.agent: {e:#}", a.uid));
            }
        }
    }
    if !answered {
        host.say(&format!(
            "root's records stay in {RECORDS}: `sudo roomlerd one-row --revert` finishes the job"
        ));
        return problems;
    }
    for &uid in done.records.iter().filter(|uid| !not_back.contains(uid)) {
        if let Err(e) = host.remove_records_of(uid) {
            problems.push(format!("{RECORDS}/{uid}: {e:#}"));
        }
    }
    if done.kept_root && root_back && not_back.is_empty() {
        for file in [RootFile::RootRecord, RootFile::Kept] {
            if let Err(e) = host.remove_root(file) {
                problems.push(format!("{}: {e:#}", root_path(file).display()));
            }
        }
    }
    problems
}

/// Waits for a daemon other than `leaving` to answer. One that never said who
/// it was counts as gone once it stops answering.
async fn wait_for_new_daemon<H: Host>(
    host: &mut H,
    leaving: Option<DaemonInstance>,
    within: Duration,
) -> Result<NodeStatus> {
    let known = leaving.filter(|l| l.pid.is_some() || l.started_at_ms.is_some());
    let mut gone = false;
    let start = host.now();
    loop {
        match host.status().await {
            Ok(status) => {
                let new = match known {
                    Some(old) => DaemonInstance::of(&status) != old,
                    None => gone,
                };
                if new {
                    return Ok(status);
                }
            }
            Err(_) => gone = true,
        }
        if host.now().saturating_sub(start) >= within {
            bail!("no restarted daemon answered within {} s", within.as_secs());
        }
        host.sleep(POLL).await;
    }
}

/// #4092 — how long `--revert` and the undo wait, once the restart has
/// answered, for the screen worker of the daemon that left to stop, before
/// they load the person's LaunchAgent. That worker runs as the person and
/// holds their single-instance lock. A worker of this release stops by itself
/// once its daemon is gone, at the latest
/// [`LIFELINE_BACKSTOP`](crate::macos_supervisor::LIFELINE_BACKSTOP) later (its
/// forced exit), and the new daemon answers only after the old one has gone.
/// The 5 s past that are the margin the reap gives the same stop
/// ([`REAP_GRACE`](crate::macos_supervisor::REAP_GRACE)). A worker still there
/// by then does not hear its lifeline, and a longer wait would not change that.
pub const WORKER_GONE_WITHIN: Duration =
    Duration::from_secs(crate::macos_supervisor::LIFELINE_BACKSTOP.as_secs() + 5);

/// #4092 — waits within [`WORKER_GONE_WITHIN`], reading every [`POLL`], until no
/// screen worker runs as `uid`. `None` once none does, else what the last read
/// said. A `ps` that gives no answer is waited out like a worker that still
/// runs: by the bound, a worker that hears its lifeline has stopped. Nothing
/// here stops a process.
async fn worker_gone<H: Host>(host: &mut H, uid: u32) -> Option<String> {
    let start = host.now();
    loop {
        let no_answer = match host.gui_worker_runs(uid).await {
            Ok(false) => return None,
            Ok(true) => None,
            Err(e) => Some(e),
        };
        if host.now().saturating_sub(start) >= WORKER_GONE_WITHIN {
            let secs = WORKER_GONE_WITHIN.as_secs();
            return Some(match no_answer {
                None => format!(
                    "the one-row daemon's screen worker still runs as uid {uid} after {secs} s, \
                     holding the lock this daemon takes"
                ),
                Some(e) => format!(
                    "`ps` gave no answer for {secs} s ({e:#}), so whether the one-row daemon's \
                     screen worker, which holds the lock this daemon takes, has stopped is not known"
                ),
            });
        }
        host.sleep(POLL).await;
    }
}

/// #4092 — a person's LaunchAgent loaded again once the daemon has restarted
/// onto the files put back. Until the daemon that left is gone, its screen
/// worker runs as the person and holds their single-instance lock, and an agent
/// that finds the lock held exits 0, which `KeepAlive{SuccessfulExit=false}`
/// never starts again. With `wait` (the restarted daemon supervises nobody, so
/// nobody else hands the agent back) that worker is waited for first
/// ([`worker_gone`]). Then the bootstrap, then `kickstart` without `-k`, which
/// starts a job that lost the race anyway and does nothing to one that runs:
/// the supervisor's own hand-back (`kickstart_launch_agent` in
/// `macos_supervisor.rs`). `Err`: the bootstrap's, which the caller says.
///
/// #4227 — the job is read right before the bootstrap, here, for every
/// caller: one still loaded (a run that stopped after the person's Keep and
/// before its bootout) or loaded again (a login since) is never bootstrapped a
/// second time, which launchd refuses, and one line says so. The kickstart
/// still follows: an agent that started while the one-row daemon's screen
/// worker held its lock exited 0, so its job is loaded and nothing runs.
async fn start_agent<H: Host>(host: &mut H, uid: u32, home: &str, wait: bool) -> Result<()> {
    let job = format!("gui/{uid}/com.roomler.agent");
    if wait && let Some(why) = worker_gone(host, uid).await {
        host.say(&format!(
            "{job}: {why}. Nothing here stops a process: if roomlerd is not running once that \
             worker has stopped, `sudo launchctl kickstart {job}` starts it"
        ));
    }
    if host.agent_loaded(uid) {
        host.say(&format!(
            "{job}: already loaded, so it is not bootstrapped again"
        ));
    } else {
        host.bootstrap(&bootstrap_argv(uid, home))?;
        host.say(&format!("bootstrapped: {job}"));
    }
    match host.kickstart_agent(uid) {
        Ok(()) => host.say(&format!("kickstarted: {job}")),
        Err(e) => host.say(&format!(
            "{job}: `launchctl kickstart` failed ({e:#}); launchd starts it at the next login"
        )),
    }
    Ok(())
}

/// #4092 — what `--revert` and the undo say of an agent they load only once
/// the restart has answered, when it did not.
///
/// #4287 — the job is read as the line is made. One still loaded (a run that
/// stopped after the person's Keep and before its bootout) or loaded again (a
/// login since) does not load at the next login: its agent may run, or may
/// have exited 0 while the one-row daemon's screen worker held its lock, and
/// then only `kickstart` starts it.
fn not_bootstrapped<H: Host>(host: &mut H, uid: u32) -> String {
    let job = format!("gui/{uid}/com.roomler.agent");
    if host.agent_loaded(uid) {
        format!(
            "{job}: already loaded, and not started here, as the daemon did not restart onto \
             the files put back; if roomlerd is not running, `sudo launchctl kickstart {job}` \
             starts it"
        )
    } else {
        format!(
            "{job}: not bootstrapped, as the daemon did not restart onto the files put back; \
             launchd loads it at the next login"
        )
    }
}

/// The Verify step: the restarted daemon has every part of one row within
/// `within`, or the error says the part it lacked last.
async fn verify<H: Host>(host: &mut H, moved: &[String], within: Duration) -> Result<NodeStatus> {
    let start = host.now();
    loop {
        let last = match host.status().await {
            Ok(status) => match missing(&status, moved) {
                None => return Ok(status),
                Some(what) => what,
            },
            Err(e) => format!("the daemon did not answer: {e:#}"),
        };
        if host.now().saturating_sub(start) >= within {
            bail!("the verify failed: after {} s, {last}", within.as_secs());
        }
        host.sleep(POLL).await;
    }
}

/// The Report step.
fn report<H: Host>(host: &mut H, read: &Read, plan: &Plan, after: &NodeStatus) {
    let words = after
        .gui_worker
        .as_ref()
        .and_then(|w| w.permissions.clone())
        .unwrap_or_default();
    host.say(&format!(
        "one row: the root half is connected, and its GUI worker attached ({})",
        words.join(", ")
    ));
    match (&read.status.overlay_ip, &after.overlay_ip) {
        (Some(was), Some(now)) if was == now => {
            host.say(&format!("overlay address: {now}, as before"))
        }
        (Some(was), Some(now)) => host.say(&format!("overlay address: {now} (it was {was})")),
        (Some(was), None) => host.say(&format!(
            "overlay address: not up yet (it was {was}); `roomler status` shows it"
        )),
        (None, _) => {}
    }
    let moved = plan.moved_labels();
    if !moved.is_empty() {
        host.say(&format!(
            "moved into the root's [[orgs]]: {}. The same rows, served by the root half",
            moved.join(", ")
        ));
    }
    // FR-155 P3-4 — what `rekey.json` records, and the wait that follows.
    if !plan.rekey.is_empty() {
        host.say(&format!(
            "new credentials pending for {}: root's daemon asks for them from here on, and this \
             run waits {} s at most to say where they stand",
            labels_words(&plan.rekey_labels()),
            REKEY_WITHIN.as_secs()
        ));
    }
    let retired: Vec<&Item> = plan.retired().collect();
    if !retired.is_empty() {
        host.say("the rows this Mac no longer uses read offline until a person deletes them:");
        for item in &retired {
            host.say(&format!(
                "  \"{}\", device {}, tenant {}, {}: DELETE {}/api/tenant/{}/agent/{}",
                item.name,
                item.agent_id,
                item.tenant_id,
                item.server_url,
                item.server_url.trim_end_matches('/'),
                item.tenant_id,
                item.agent_id
            ));
        }
        host.say(
            "delete each from the dashboard's device list, or with that request. Until then, \
             `sudo roomlerd one-row --revert` puts the two rows back",
        );
    }
}

/// FR-155 P3-4 (D6) — after the report, with the one-row lock let go: where
/// each re-key `rekey.json` records stands. `Status` every [`POLL`] on the
/// host's clock, for [`REKEY_WITHIN`] at most, from the verify's own reading
/// (`after`): no read starts with less of the wait left than its own bound
/// ([`STATUS_WITHIN`]), so none carries the wait past [`REKEY_WITHIN`]. Each
/// answer gives each label its last word, its `credentials`
/// (none where the label or the field is missing, or the word is one this
/// release does not know); an answer that does not come leaves them as they
/// were. The wait ends once each label reads `current` or `rekey_refused`.
/// Then `rekey.json` is read once, and one line per label says where it
/// stands ([`standing`]). It changes nothing and fails nothing.
async fn settle<H: Host>(host: &mut H, plan: &Plan, after: &NodeStatus) {
    if plan.rekey.is_empty() {
        return;
    }
    fn word_of(status: &NodeStatus, label: &str) -> Option<StatusCredentials> {
        status
            .orgs
            .iter()
            .find(|o| o.label == label)
            .and_then(|o| o.credentials)
            .filter(|c| *c != StatusCredentials::Unknown)
    }
    let mut words: Vec<Option<StatusCredentials>> = plan
        .rekey
        .iter()
        .map(|r| word_of(after, &r.label))
        .collect();
    let start = host.now();
    // What is left of the wait at `at`, on the host's clock.
    let left = |at: Duration| REKEY_WITHIN.saturating_sub(at.saturating_sub(start));
    loop {
        if let Ok(status) = host.status().await {
            for (word, r) in words.iter_mut().zip(&plan.rekey) {
                *word = word_of(&status, &r.label);
            }
        }
        let settled = words.iter().all(|w| {
            matches!(
                w,
                Some(StatusCredentials::Current | StatusCredentials::RekeyRefused)
            )
        });
        // The next read comes after a poll; and a sleep can take longer than
        // it was asked to, so what is left is checked again after it.
        if settled || left(host.now() + POLL) < STATUS_WITHIN {
            break;
        }
        host.sleep(POLL).await;
        if left(host.now()) < STATUS_WITHIN {
            break;
        }
    }
    // One complete record: root's daemon replaces it whole.
    let record = host
        .read_root(RootFile::Rekey)
        .ok()
        .flatten()
        .and_then(|bytes| rekey_of(&bytes).ok());
    for (r, word) in plan.rekey.iter().zip(&words) {
        let state = record
            .as_ref()
            .and_then(|rec| rec.entries.iter().find(|e| e.label == r.label))
            .map(|e| e.state);
        host.say(&standing(&r.label, state, *word));
    }
}

/// FR-155 P3-4 — the line that says where one recorded label's new
/// credentials stand: `state` is its entry in `rekey.json` (`None`: no entry,
/// or the record is gone or does not read), `word` the last `credentials`
/// `Status` gave for it (`None`: not reported). In place only for `done`:
/// `Status` reads `current` for `moot` too.
fn standing(label: &str, state: Option<RekeyState>, word: Option<StatusCredentials>) -> String {
    let what = match state {
        Some(RekeyState::Done) => "new credentials, in place".to_string(),
        Some(RekeyState::Refused) => "the server refused new credentials (`roomler status` \
             reads `rekey_refused`); the remedy is an administrator's: remove the row and \
             enroll root's half again"
            .to_string(),
        Some(RekeyState::Pending | RekeyState::Requested) => match word {
            Some(StatusCredentials::RekeyPending) => {
                "new credentials pending: root's daemon finishes them once the server gives \
                 them, and where live work on this Mac holds them, once that work ends; the row \
                 keeps working meanwhile"
            }
            _ => {
                "new credentials pending: root's daemon has not reported on them, so `roomler \
                 status` shows where they stand; the row keeps working meanwhile"
            }
        }
        .to_string(),
        Some(RekeyState::Moot) | None => format!(
            "{RECORDS}/{REKEY_NAME} does not show new credentials for it; `roomler status` \
             shows where they stand"
        ),
    };
    format!("`{label}`: {what}")
}

/// FR-147 — how one person's files come back.
#[derive(Debug, Clone)]
pub enum Back {
    /// From root's records of a conversion by this release or a later one.
    Record {
        record: Box<PersonRecord>,
        after: Option<AfterRecord>,
    },
    /// The copies an older release kept in the person's roomler folder,
    /// renamed back by `put-back-legacy`.
    Legacy,
}

/// FR-147 — one person `--revert` gives files back to.
#[derive(Debug, Clone)]
pub struct RevertPerson {
    pub uid: u32,
    /// The account's name now, else the record's.
    pub name: String,
    /// The account that has the uid now.
    pub account: Option<Account>,
    /// What that account's child reported, when it answered.
    pub seen: Option<crate::one_row_home::ReadAnswer>,
    pub back: Back,
}

/// What `--revert` puts back (the spec's six steps).
#[derive(Debug, Clone)]
pub struct Revert {
    /// Root's kept copy, when it is there.
    pub root_kept: Option<Vec<u8>>,
    pub root_record: Option<RootRecord>,
    /// Root's `macos_supervise_gui_worker` before the conversion, and where
    /// it was read: `root.json`, else the kept copy, else root's live file.
    pub supervised: bool,
    pub supervised_from: &'static str,
    /// In uid order, a record before old copies.
    pub people: Vec<RevertPerson>,
    /// Uid folders with no `record.json` that parses: a Keep that never
    /// finished, removed first.
    pub unfinished: Vec<u32>,
    /// #4122 — the person of one of those folders whose LaunchAgent the
    /// revert bootstraps after the restart, as it does a person given back
    /// with their plist: the console user, where root's file put back leaves
    /// that half to its LaunchAgent ([`bootstrap_after_revert`]), their plist
    /// in their home as their own process read it, and their job not loaded.
    /// A keep again that stopped after the bootout (#4097) leaves just that.
    pub unfinished_agent: Option<Account>,
    /// #4227 — the LaunchAgent of the person given back whom
    /// [`bootstrap_after_revert`] names was loaded as the plan read it, as a
    /// run that stopped after their Keep and before its bootout leaves it.
    /// The plan then says it is started, not bootstrapped; [`start_agent`]
    /// reads it again right before either.
    pub agent_loaded: bool,
    /// [`Host::record_strays`]: temporary files a power loss left, removed
    /// first.
    pub strays: Vec<String>,
    /// `(uid, name, why)`: an account whose own process gave no answer. Each
    /// fails (D5): named, any record of theirs kept for the next run, the
    /// command ending in exit 1. Only that process sees the copies an older
    /// release kept in their folder, so a revert without it is not complete.
    pub unread: Vec<(u32, String, String)>,
    pub console_uid: Option<u32>,
    /// FR-155 P2b — each `next.json` an earlier revert's step 2 wrote and did
    /// not remove, in uid order: put in place first, before any splice.
    pub next: Vec<NextKeep>,
    /// FR-155 P2 — step 2: each half whose kept files take root's current
    /// credentials, in uid order, made durable before anything else changes.
    pub splices: Vec<Splice>,
    /// FR-155 P2 — the line that stops the revert before anything changes:
    /// root's current credentials could not be read, or a file a half takes
    /// them into cannot be.
    pub splice_stop: Option<String>,
    /// FR-155 P3 — `rekey.json` as the plan read it: removed last, after
    /// root's other records and only when they go. An entry `requested`
    /// refuses the revert before anything changes ([`rekey_in_flight`]).
    pub rekey: Option<RekeyRecord>,
}

/// FR-155 P2 — one person's kept files with root's current credentials.
#[derive(Clone)]
pub struct Splice {
    pub uid: u32,
    /// The account's name now, else the record's.
    pub name: String,
    /// Root's labels of the enrollments whose credentials change.
    pub labels: Vec<String>,
    /// The keys of the kept config this build could not keep.
    pub lost: Vec<String>,
    pub how: SpliceHow,
}

/// FR-155 P2 — where a half's kept files take root's current credentials.
#[derive(Clone)]
pub enum SpliceHow {
    /// Root's records: the spliced config, which root keeps again with
    /// `record.json` last ([`keep_again`]), and the record it replaces.
    Record {
        config: Vec<u8>,
        record: Box<PersonRecord>,
    },
    /// A conversion by an earlier release: `refresh-legacy`'s stdin, for the
    /// person's own process.
    Legacy { account: Account, stdin: Vec<u8> },
}

/// Never the bytes: a config and `refresh-legacy`'s stdin hold tokens and
/// keys.
impl std::fmt::Debug for Splice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let how = match &self.how {
            SpliceHow::Record { config, .. } => format!("record ({} bytes)", config.len()),
            SpliceHow::Legacy { stdin, .. } => format!("refresh-legacy ({} bytes)", stdin.len()),
        };
        write!(
            f,
            "Splice {{ uid: {}, name: {:?}, labels: {:?}, lost: {:?}, how: {how} }}",
            self.uid, self.name, self.labels, self.lost
        )
    }
}

/// FR-155 P2b — one person's `next.json`, as the plan read it.
#[derive(Clone)]
pub struct NextKeep {
    pub uid: u32,
    /// The account's name now, else the record's.
    pub name: String,
    /// The file's bytes, which the plan's digest covers.
    pub bytes: Vec<u8>,
    pub next: NextRecord,
}

/// Never the bytes: `next.json` holds tokens and keys.
impl std::fmt::Debug for NextKeep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "NextKeep {{ uid: {}, name: {:?}, {} bytes }}",
            self.uid,
            self.name,
            self.bytes.len()
        )
    }
}

/// FR-155 P2b — `uid`'s `next.json` as read: a keep an earlier revert's step
/// 2 began, whose record names `uid` and whose config is the one that record
/// names. Anything else refuses the revert before anything changes: the file
/// may hold that person's config in full, so root keeps it. The line asks
/// whether a later release wrote it only where this release cannot read it.
fn next_of(uid: u32, bytes: &[u8]) -> Result<NextRecord> {
    let refused = |why: &str, unreadable: bool| {
        let then = if unreadable {
            ": a later release wrote it?"
        } else {
            "."
        };
        anyhow::anyhow!(
            "{RECORDS}/{uid}/{NEXT_NAME} {why}{then} It may hold uid {uid}'s config in full, so it \
             stays. Nothing has changed"
        )
    };
    let next =
        serde_json::from_slice::<NextRecord>(bytes).map_err(|_| refused("does not parse", true))?;
    if next.v != RECORD_FORMAT || next.record.v != RECORD_FORMAT {
        return Err(refused("is of another format", true));
    }
    if next.record.uid != uid {
        return Err(refused("names another uid", false));
    }
    if !next.record.config.matches(Some(next.config.as_bytes())) {
        return Err(refused("does not hold the config its record names", false));
    }
    Ok(next)
}

/// FR-155 P3 — `rekey.json` as read. One this release cannot read refuses the
/// revert before anything changes, and stays with root's other records.
fn rekey_of(bytes: &[u8]) -> Result<RekeyRecord> {
    let refused = |why: &str| {
        anyhow::anyhow!(
            "{RECORDS}/{REKEY_NAME} {why}: a later release wrote it? It stays with root's other \
             records. Nothing has changed"
        )
    };
    let record =
        serde_json::from_slice::<RekeyRecord>(bytes).map_err(|_| refused("does not parse"))?;
    if record.v != RECORD_FORMAT {
        return Err(refused("is of another format"));
    }
    Ok(record)
}

impl Revert {
    /// Nothing to put back or clear: only people whose process gave no answer.
    fn only_unread(&self) -> bool {
        self.root_kept.is_none()
            && self.root_record.is_none()
            && self.rekey.is_none()
            && self.people.is_empty()
            && self.unfinished.is_empty()
            && self.strays.is_empty()
    }
}

/// `None` when nothing is left to revert: no kept copy, no `root.json`, no
/// uid folder or other entry under [`RECORDS`], no old copy any person's
/// child reports, and nobody whose child gave no answer. FR-155 P2: the plan
/// holds the splice of each half too ([`splice_plan`]), so `--dry-run` says
/// it and the plan's digest covers it. FR-155 P3: `rekey.json` alone is
/// something to revert too, and one this release cannot read refuses it.
pub async fn revert_plan<H: Host>(host: &mut H) -> Result<Option<Revert>> {
    let root_kept = host.read_root(RootFile::Kept)?;
    let root_record = match host.read_root(RootFile::RootRecord)? {
        Some(bytes) => Some(serde_json::from_slice::<RootRecord>(&bytes).with_context(|| {
            format!("{RECORDS}/root.json does not parse: a later release wrote it? Nothing has changed")
        })?),
        None => None,
    };
    // FR-155 P3 — read before anyone's process is asked anything.
    let rekey = match host.read_root(RootFile::Rekey)? {
        Some(bytes) => Some(rekey_of(&bytes)?),
        None => None,
    };
    let mut records = Vec::new();
    let mut unfinished = Vec::new();
    // FR-155 P2b — `(uid, bytes, next)`: a keep an earlier revert's step 2
    // began. Its record is that person's, whatever `record.json` says, so
    // their folder is never taken for a Keep that never finished.
    let mut nexts = Vec::new();
    let mut uids = host.record_uids()?;
    uids.sort_unstable();
    for uid in uids {
        let part = Part::Record;
        let next_record = match host.read_root(RootFile::Next { uid })? {
            Some(bytes) => {
                let next = next_of(uid, &bytes)?;
                let record = next.record.clone();
                nexts.push((uid, bytes, next));
                Some(record)
            }
            None => None,
        };
        let record = match next_record {
            Some(record) => Some(record),
            None => host
                .read_root(RootFile::Person { uid, part })?
                .and_then(|b| serde_json::from_slice::<PersonRecord>(&b).ok()),
        };
        match record {
            Some(record) if record.uid == uid => {
                let after = host
                    .read_root(RootFile::Person {
                        uid,
                        part: Part::After,
                    })?
                    .and_then(|b| serde_json::from_slice::<AfterRecord>(&b).ok());
                records.push((record, after));
            }
            _ => unfinished.push(uid),
        }
    }
    let mut strays = host.record_strays()?;
    strays.sort();
    let found = find_people(host, false).await?;
    let unread: Vec<(u32, String, String)> = found
        .unread
        .into_iter()
        .map(|(a, why)| (a.uid, a.name, why))
        .collect();
    let mut people = Vec::new();
    // FR-155 P2 — the records of people whose own process gave no answer:
    // root's own, so root's step 2 splices them all the same.
    let mut unread_records = Vec::new();
    for (record, after) in records {
        let uid = record.uid;
        if let Some((_, name, _)) = unread.iter().find(|(u, ..)| *u == uid) {
            // Their record stays: they fail, and the next run tries again.
            unread_records.push((name.clone(), record));
            continue;
        }
        let seen = found
            .people
            .iter()
            .find(|p| p.account.uid == uid)
            .map(|p| p.seen.clone());
        let account = host.account(uid);
        people.push(RevertPerson {
            uid,
            name: account
                .as_ref()
                .map_or_else(|| record.name.clone(), |a| a.name.clone()),
            account,
            seen,
            back: Back::Record {
                record: Box::new(record),
                after,
            },
        });
    }
    for p in &found.people {
        use crate::one_row_home::Kind;
        let legacy = &p.seen.legacy;
        if legacy.config.kind != Kind::Absent || legacy.plist.kind != Kind::Absent {
            people.push(RevertPerson {
                uid: p.account.uid,
                name: p.account.name.clone(),
                account: Some(p.account.clone()),
                seen: Some(p.seen.clone()),
                back: Back::Legacy,
            });
        }
    }
    // Uid order; a uid's record before its old copies (`sort_by_key` is stable).
    people.sort_by_key(|p| p.uid);
    if root_kept.is_none()
        && root_record.is_none()
        && rekey.is_none()
        && people.is_empty()
        && unfinished.is_empty()
        && strays.is_empty()
        && unread.is_empty()
    {
        return Ok(None);
    }
    let (supervised, supervised_from) = match (&root_record, &root_kept) {
        (Some(r), _) => (r.macos_supervise_gui_worker, "root.json"),
        (None, Some(kept)) => {
            let text = String::from_utf8_lossy(kept);
            let origin = format!("{ROOT_CONFIG}.{KEPT_EXT}");
            let cfg = crate::config::parse_text(&text, &origin)
                .with_context(|| format!("reading {origin}"))?;
            (cfg.macos_supervise_gui_worker, "root's kept copy")
        }
        (None, None) => (
            host.load_root()
                .with_context(|| format!("reading {ROOT_CONFIG}"))?
                .macos_supervise_gui_worker,
            "root's file, which an earlier revert already put back",
        ),
    };
    // #4122 — a keep again that stopped after the bootout leaves its person's
    // folder unfinished and their agent booted out, with no record of them.
    // Decided here, so that the plan says it and its digest holds it.
    let console_uid = host.console_uid();
    let mut unfinished_agent = None;
    if let Some(uid) = bootstrap_after_revert(supervised, console_uid)
        && unfinished.contains(&uid)
        && let Some(p) = found.people.iter().find(|p| p.account.uid == uid)
        && p.has_plist
        && !host.agent_loaded(uid)
    {
        unfinished_agent = Some(p.account.clone());
    }
    // #4227 — the job of the person given back whom the bootstrap names, read
    // so that the plan says what the revert does with it.
    let agent_loaded = bootstrap_after_revert(supervised, console_uid)
        .filter(|uid| people.iter().any(|p| p.uid == *uid))
        .is_some_and(|uid| host.agent_loaded(uid));
    let next: Vec<NextKeep> = nexts
        .into_iter()
        .map(|(uid, bytes, next)| NextKeep {
            uid,
            name: host
                .account(uid)
                .map_or_else(|| next.record.name.clone(), |a| a.name),
            bytes,
            next,
        })
        .collect();
    let (splices, splice_stop) = splice_plan(host, &people, &unread_records, &next)?;
    Ok(Some(Revert {
        root_kept,
        root_record,
        supervised,
        supervised_from,
        people,
        unfinished,
        unfinished_agent,
        agent_loaded,
        strays,
        unread,
        console_uid,
        next,
        splices,
        splice_stop,
        rekey,
    }))
}

/// FR-155 P2 — a kept config one of the revert's halves gives back, before
/// its splice: root's record of it, or the `config.toml.pre-one-row` an
/// earlier release kept, as the person's own `read` read it.
enum Candidate<'a> {
    Record {
        uid: u32,
        name: &'a str,
        record: &'a PersonRecord,
        stored: Vec<u8>,
    },
    Legacy {
        account: &'a Account,
        bytes: &'a [u8],
    },
}

/// FR-155 P2 — the revert's step 1 and the plan of its step 2. Root's file as
/// it is now, read as bytes before anything changes and parsed by load's
/// rules ([`Host::load_root`] may repair a file), and each kept config whose
/// enrollments it holds with other credentials, spliced ([`splice_kept`]).
/// Root's records are spliced whether or not their person's own process
/// answered: they are root's. A record whose stored config is not the one
/// `record.json` names is left to [`give_back`], which refuses it. The second
/// value: the line that stops the revert before anything changes. Root's file
/// is read only when there is a kept config to splice. P2b: where `next` holds
/// a person's `next.json`, their stored config is the one it holds, which
/// step 2 puts in place first.
fn splice_plan<H: Host>(
    host: &H,
    people: &[RevertPerson],
    unread_records: &[(String, PersonRecord)],
    next: &[NextKeep],
) -> Result<(Vec<Splice>, Option<String>)> {
    use crate::one_row_home::{Held, ReadError};
    let mut candidates = Vec::new();
    let mut unreadable = Vec::new();
    let records = people
        .iter()
        .filter_map(|p| match &p.back {
            Back::Record { record, .. } => Some((p.name.as_str(), &**record)),
            Back::Legacy => None,
        })
        .chain(unread_records.iter().map(|(name, r)| (name.as_str(), r)));
    for (name, record) in records {
        let uid = record.uid;
        let stored = match next.iter().find(|n| n.uid == uid) {
            Some(n) => Some(n.next.config.as_bytes().to_vec()),
            None => host.read_root(RootFile::Person {
                uid,
                part: Part::Config,
            })?,
        };
        if let Some(stored) = stored
            && record.config.matches(Some(&stored))
        {
            candidates.push(Candidate::Record {
                uid,
                name,
                record,
                stored,
            });
        }
    }
    for p in people {
        let (Back::Legacy, Some(account), Some(seen)) = (&p.back, &p.account, &p.seen) else {
            continue;
        };
        match &seen.legacy_config {
            Held::Present { bytes, .. } => candidates.push(Candidate::Legacy { account, bytes }),
            // `put-back-legacy` refuses what is not a file, before anything.
            Held::Absent
            | Held::Unreadable {
                error: ReadError::NotRegular,
                ..
            } => {}
            Held::Unreadable { error, uid, mode } => {
                unreadable.push((p, account, seen, *error, *uid, *mode));
            }
        }
    }
    if let Some((p, account, seen, error, uid, mode)) = unreadable.first() {
        let path = format!(
            "{}/config.toml.{KEPT_EXT}",
            folder_display(&account.home, seen.segment)
        );
        let owner = match (uid, mode) {
            (Some(u), Some(m)) => format!(", owner uid {u}, mode {m:03o}"),
            _ => String::new(),
        };
        let why = match error {
            ReadError::Eacces => "it may not read it",
            ReadError::TooLarge => "it is over the size a config may have",
            ReadError::NotRegular => "it is not a file",
            ReadError::Other => "the read failed",
        };
        return Ok((
            Vec::new(),
            Some(format!(
                "--revert is refused: {} (uid {})'s own process cannot read {path} ({why}{owner}), \
                 and --revert gives that file root's current credentials before it goes back. \
                 Make it a file of {}'s that they can read, then run this again. Nothing has \
                 changed",
                p.name, p.uid, p.name
            )),
        ));
    }
    if candidates.is_empty() {
        return Ok((Vec::new(), None));
    }
    // Step 1: root's current credentials, before anything changes.
    let root_now = match host.read_root(RootFile::Config)? {
        None => Err("is not there".to_string()),
        Some(bytes) => match std::str::from_utf8(&bytes) {
            Err(_) => Err("is not UTF-8".to_string()),
            Ok(text) => crate::config::parse_text(text, ROOT_CONFIG)
                .map_err(|e| format!("does not parse ({e:#})")),
        },
    };
    let root_now = match root_now {
        Ok(cfg) => cfg,
        Err(why) => {
            return Ok((
                Vec::new(),
                Some(format!(
                    "--revert is refused: {ROOT_CONFIG} {why}, and --revert gives each half it \
                     puts back root's current credentials from it. Put {ROOT_CONFIG} right, then \
                     run this again. Nothing has changed"
                )),
            ));
        }
    };
    let mut splices = Vec::new();
    for c in candidates {
        match c {
            Candidate::Record {
                uid,
                name,
                record,
                stored,
            } => {
                let origin = root_path(RootFile::Person {
                    uid,
                    part: Part::Config,
                });
                let Some(s) = splice_kept(&stored, &root_now, &origin)? else {
                    continue;
                };
                if s.bytes.len() > crate::one_row_home::CONFIG_BOUND {
                    return Ok((
                        Vec::new(),
                        Some(format!(
                            "--revert is refused: {name} (uid {uid})'s config with root's current \
                             credentials would be over {} bytes, which their own process does not \
                             write. Nothing has changed",
                            crate::one_row_home::CONFIG_BOUND
                        )),
                    ));
                }
                splices.push(Splice {
                    uid,
                    name: name.to_string(),
                    labels: s.labels,
                    lost: s.lost,
                    how: SpliceHow::Record {
                        config: s.bytes,
                        record: Box::new(record.clone()),
                    },
                });
            }
            Candidate::Legacy { account, bytes } => {
                let Ok(text) = std::str::from_utf8(bytes) else {
                    continue;
                };
                let origin = format!("{}'s config.toml.{KEPT_EXT}", account.name);
                let Ok(cfg) = crate::config::parse_text(text, &origin) else {
                    continue;
                };
                let found = differing(&cfg, &root_now);
                if found.is_empty() {
                    continue;
                }
                let mut labels: Vec<String> = Vec::new();
                for d in &found {
                    if !labels.contains(&d.label) {
                        labels.push(d.label.clone());
                    }
                }
                let refresh = crate::one_row_home::Refresh {
                    v: crate::one_row_home::FORMAT,
                    enrollments: found
                        .into_iter()
                        .map(|d| crate::one_row_home::Current {
                            server_url: d.server_url,
                            tenant_id: d.tenant_id,
                            agent_id: d.agent_id,
                            agent_token: d.now.0,
                            overlay_wg_secret_key: d.now.1,
                            overlay_wg_key_epoch: d.now.2,
                        })
                        .collect(),
                };
                splices.push(Splice {
                    uid: account.uid,
                    name: account.name.clone(),
                    labels,
                    lost: Vec::new(),
                    how: SpliceHow::Legacy {
                        account: account.clone(),
                        stdin: serde_json::to_vec(&refresh)
                            .context("writing refresh-legacy's input")?,
                    },
                });
            }
        }
    }
    splices.sort_by_key(|s| s.uid);
    Ok((splices, None))
}

/// Whose LaunchAgent `--revert` bootstraps again: the console user's, when the
/// root file it puts back left that person's half to its LaunchAgent
/// (`supervised` false). With supervision on, the installer had removed the
/// plist, and a loaded one would make the supervisor stand down.
pub fn bootstrap_after_revert(supervised: bool, console_uid: Option<u32>) -> Option<u32> {
    console_uid.filter(|_| !supervised)
}

/// What the plan adds to the line of the person whose LaunchAgent `--revert`
/// bootstraps: one given back (#4092), or one whose keep never finished
/// ([`Revert::unfinished_agent`], #4122).
const AGENT_AFTER_RESTART: &str = ", and their LaunchAgent is bootstrapped after the restart, \
                                   once the one-row screen worker that runs as them has stopped";

/// #4227 — what the plan adds instead for a person given back whose job is
/// loaded as it reads it ([`Revert::agent_loaded`]): never bootstrapped
/// again, only kickstarted without `-k`, which starts it if it is not running
/// ([`start_agent`]).
const LOADED_AGENT_AFTER_RESTART: &str = ", and their LaunchAgent, already loaded, is started \
                                          after the restart if it is not running, once the \
                                          one-row screen worker that runs as them has stopped";

/// The revert's plan, in the words it says before it asks.
pub fn describe_revert(r: &Revert) -> Vec<String> {
    let mut out = vec!["one row --revert: the plan. Nothing has changed yet.".to_string()];
    for uid in &r.unfinished {
        let line = match r.unfinished_agent.as_ref().filter(|a| a.uid == *uid) {
            Some(a) => format!(
                "{RECORDS}/{uid} is removed: a keep of {}'s files that never finished\
                 {AGENT_AFTER_RESTART}",
                a.name
            ),
            None => format!("{RECORDS}/{uid} is removed: a keep that never finished"),
        };
        out.push(line);
    }
    for name in &r.strays {
        out.push(format!(
            "{RECORDS}/{name} is removed: a temporary file an interrupted write left"
        ));
    }
    // FR-155 P2b — step 2 begins with each keep an earlier revert began.
    for n in &r.next {
        out.push(format!(
            "{} (uid {}): {RECORDS}/{}/{NEXT_NAME} goes in place first, by root: the config and \
             record.json an earlier --revert wrote there in full before it stopped",
            n.name, n.uid, n.uid
        ));
    }
    // FR-155 P2 — step 2, before root's kept file.
    for s in &r.splices {
        let into = match &s.how {
            SpliceHow::Record { .. } => {
                format!("in what root keeps in {RECORDS}/{}, by root", s.uid)
            }
            SpliceHow::Legacy { .. } => format!(
                "in the config.toml.{KEPT_EXT} an earlier release kept in their folder, by their \
                 own process"
            ),
        };
        out.push(format!(
            "{} (uid {}): root's current credentials for {} go into their kept config first, \
             {into}",
            s.name,
            s.uid,
            labels_words(&s.labels)
        ));
    }
    if r.root_kept.is_some() {
        out.push(format!(
            "{ROOT_CONFIG}.{KEPT_EXT} goes back over {ROOT_CONFIG}"
        ));
    }
    out.push(format!(
        "macos_supervise_gui_worker was {} before the conversion (from {})",
        r.supervised, r.supervised_from
    ));
    let bootstrap_for = bootstrap_after_revert(r.supervised, r.console_uid);
    for p in &r.people {
        let how = match p.back {
            Back::Record { .. } => format!("from what root keeps in {RECORDS}/{}", p.uid),
            Back::Legacy => "from the copies an earlier release kept in their folder".to_string(),
        };
        let agent = if bootstrap_for != Some(p.uid) {
            ""
        } else if r.agent_loaded {
            LOADED_AGENT_AFTER_RESTART
        } else {
            AGENT_AFTER_RESTART
        };
        out.push(format!(
            "{} (uid {}): their files go back {how}, by their own process{agent}",
            p.name, p.uid
        ));
    }
    for (uid, name, why) in &r.unread {
        out.push(format!(
            "not given back: {name} (uid {uid}): their own process gave no answer ({why}), and \
             only it sees what an earlier conversion left in their folder. Root keeps any record \
             of theirs, and the command ends in exit 1"
        ));
    }
    // FR-155 P3 — after root's other records.
    if let Some(rekey) = &r.rekey {
        let labels: Vec<String> = rekey.entries.iter().map(|e| e.label.clone()).collect();
        let of = if labels.is_empty() {
            String::new()
        } else {
            format!(
                ": where the new credentials of {} stand",
                labels_words(&labels)
            )
        };
        out.push(format!(
            "{RECORDS}/{REKEY_NAME} is removed last, after root's other records{of}"
        ));
    }
    out.push(
        "⚠️ the daemon restarts: every live remote-desktop, SSH and tunnel session ends"
            .to_string(),
    );
    out
}

/// One person's files back, by their own process. `Ok`: whether their plist
/// went back, which [`revert`] loads only after the restart (#4092). `Err`:
/// why not, said with that person's name; the record stays. `refreshed`:
/// their own process wrote their `config.toml.pre-one-row` in step 2
/// (FR-155 P2), so it is theirs now, whoever owned it before.
async fn give_back<H: Host>(
    host: &mut H,
    p: &RevertPerson,
    refreshed: bool,
) -> std::result::Result<bool, String> {
    let Some(account) = &p.account else {
        return Err(format!(
            "no account has uid {} now; root keeps their files in {RECORDS}/{}",
            p.uid, p.uid
        ));
    };
    let words_for_exit_4 = |host: &H, why: String| -> String {
        match &p.seen {
            Some(seen) => {
                let rights = Rights {
                    at_console: Some(p.uid) == host.console_uid(),
                    administrator: false,
                };
                let owner = owner_name(host, seen.agents_dir.uid);
                format!(
                    "{why}. {}",
                    chown_words(account, seen, Target::AgentsDir, rights, &owner)
                )
            }
            None => why,
        }
    };
    let plist_back = match &p.back {
        Back::Record { record, after } => {
            if account.uuid != record.uuid {
                return Err(format!(
                    "uid {} is the account {} now, not the one its files were taken from ({}): \
                     root keeps them in {RECORDS}/{}",
                    p.uid, account.name, record.name, p.uid
                ));
            }
            let mut stored = Vec::new();
            for part in [Part::Config, Part::Plist] {
                let bytes = host
                    .read_root(RootFile::Person { uid: p.uid, part })
                    .map_err(|e| format!("{e:#}"))?;
                stored.push(bytes);
            }
            let (config, plist) = (stored[0].take(), stored[1].take());
            if !record.config.matches(config.as_deref()) || !record.plist.matches(plist.as_deref())
            {
                return Err(format!(
                    "the files root keeps in {RECORDS}/{} are not the ones its record.json names: \
                     nothing of them is handed on",
                    p.uid
                ));
            }
            let live = p
                .seen
                .as_ref()
                .and_then(|s| present(&s.config))
                .map(|(b, _)| sha256_hex(b));
            if let Some(after) = after
                && live.is_some()
                && live != after.config_sha256
            {
                host.say(&format!(
                    "{}'s config changed since the conversion; the kept copy replaces it",
                    p.name
                ));
            }
            let kept = crate::one_row_home::Kept {
                v: crate::one_row_home::FORMAT,
                config,
                config_mode: record.config.mode,
                plist,
                plist_mode: record.plist.mode,
            };
            let stdin = serde_json::to_vec(&kept).map_err(|e| e.to_string())?;
            match ask(host, account, Verb::PutBack, &stdin).await {
                Ok(_) => record.plist.existed,
                Err(f) if f.exit == Some(crate::one_row_home::Exit::NotWritable) => {
                    return Err(words_for_exit_4(&*host, f.why));
                }
                Err(f) => return Err(f.why),
            }
        }
        Back::Legacy => match ask(host, account, Verb::PutBackLegacy, &[]).await {
            Ok(reply) => {
                let back = reply.put_back_legacy;
                if let Some(seen) = &p.seen
                    && back.is_some_and(|b| b.config)
                    && seen.legacy.config.uid == Some(0)
                    && !refreshed
                {
                    // Renamed back, still root's: the person's agent cannot read it.
                    let mut now = seen.clone();
                    now.config = crate::one_row_home::Held::Unreadable {
                        error: crate::one_row_home::ReadError::Eacces,
                        uid: seen.legacy.config.uid,
                        mode: seen.legacy.config.mode,
                    };
                    let rights = Rights {
                        at_console: Some(p.uid) == host.console_uid(),
                        administrator: false,
                    };
                    host.say(&chown_words(account, &now, Target::Config, rights, "root"));
                }
                back.is_some_and(|b| b.plist)
            }
            Err(f) if f.exit == Some(crate::one_row_home::Exit::NotWritable) => {
                return Err(words_for_exit_4(&*host, f.why));
            }
            Err(f) => return Err(f.why),
        },
    };
    host.say(&format!(
        "put back by {}'s own process: their files",
        p.name
    ));
    Ok(plist_back)
}

/// FR-155 P2b — the line of a keep in `--revert`'s step 2 that did not
/// finish, `what` naming whose config: what it leaves, and what a run again
/// does with it.
fn step_2_unfinished(what: &str, uid: u32, e: &anyhow::Error) -> anyhow::Error {
    anyhow::anyhow!(
        "{what} did not finish ({e:#}): root holds it complete in {RECORDS}/{uid}, in config.toml \
         with its record.json or in {NEXT_NAME}, and {ROOT_CONFIG} and the config.toml in each \
         person's home are as they were. `sudo roomlerd one-row --revert` again puts {NEXT_NAME} \
         in place where it is there, gives each half root's credentials as {ROOT_CONFIG} holds \
         them then, and goes on"
    )
}

/// `--revert` (the spec's six steps), after FR-155 P2's splice made durable
/// ([`Revert::splices`], each `next.json` an earlier run left put in place
/// before it, P2b's [`Revert::next`]): unfinished uid folders removed; root's
/// file back first, as a copy of its kept bytes checked against `root.json`;
/// each person in uid order, one who fails named and the others going on;
/// the restart; then, only once it answered, the console person's LaunchAgent
/// where root's file leaves it to launchd (#4092, [`start_agent`]), given back
/// with their plist or their keep unfinished (#4122), the records of those
/// given back, and `root.json` and the kept copy if nobody failed.
pub async fn revert<H: Host>(host: &mut H, r: &Revert) -> Result<()> {
    // FR-155 P3-2 (R1) — the revert's first effect: each `pending` entry of
    // `rekey.json` becomes `moot`, in one write made durable, so root's daemon
    // makes no request for a conversion this revert begins to undo. The run
    // holds the one-row lock, so the daemon's look waits for its end. A revert
    // that cannot write it changes nothing. It reads no switch.
    rekey_moot(host, r)?;
    // FR-155 P2 — step 2, before anything else changes: each half's kept
    // config with root's current credentials, made durable. P2b: first each
    // `next.json` an earlier run's step 2 left goes in place ([`put_next`]);
    // then root keeps each spliced config with `next.json` written first and
    // removed last ([`keep_spliced`]), so at every point the person's folder
    // holds a `record.json` that parses or a complete `next.json`. An earlier
    // release's conversion is spliced by the person's own process
    // (`refresh-legacy`), which writes that file in full or not at all. One
    // that fails stops the revert here, before root's kept file goes back,
    // and a run again goes on from what is kept.
    for n in &r.next {
        put_next(host, n.uid, &n.next).map_err(|e| {
            step_2_unfinished(
                &format!(
                    "putting {}'s config in place from {RECORDS}/{}/{NEXT_NAME}",
                    n.name, n.uid
                ),
                n.uid,
                &e,
            )
        })?;
        host.say(&format!(
            "put in place: {}'s config and record.json from {RECORDS}/{}/{NEXT_NAME}",
            n.name, n.uid
        ));
    }
    let (release, at) = written_by();
    let mut people = r.people.clone();
    let mut refreshed = Vec::new();
    for s in &r.splices {
        match &s.how {
            SpliceHow::Record { config, record } => {
                let kept = PersonRecord {
                    config: FileRecord {
                        existed: true,
                        sha256: Some(sha256_hex(config)),
                        len: Some(config.len() as u64),
                        mode: record.config.mode,
                    },
                    release: release.clone(),
                    at: at.clone(),
                    ..(**record).clone()
                };
                keep_spliced(host, s.uid, config, &kept).map_err(|e| {
                    step_2_unfinished(
                        &format!(
                            "keeping {}'s config with root's current credentials",
                            s.name
                        ),
                        s.uid,
                        &e,
                    )
                })?;
                // What `give_back` checks root's stored files against.
                if let Some(Back::Record { record, .. }) = people
                    .iter_mut()
                    .find(|p| p.uid == s.uid && matches!(p.back, Back::Record { .. }))
                    .map(|p| &mut p.back)
                {
                    **record = kept;
                }
            }
            SpliceHow::Legacy { account, stdin } => {
                if let Err(f) = ask(host, account, Verb::RefreshLegacy, stdin).await {
                    bail!(
                        "{}'s config.toml.{KEPT_EXT} did not take root's current credentials \
                         ({}): their own process writes that file in full or not at all, so it \
                         holds the credentials it held or root's current ones, and \
                         {ROOT_CONFIG} and the config.toml in each person's home are as they \
                         were. `sudo roomlerd one-row --revert` again gives each half root's \
                         credentials as {ROOT_CONFIG} holds them then, and goes on",
                        s.name,
                        f.why
                    );
                }
                refreshed.push(s.uid);
            }
        }
        if !s.lost.is_empty() {
            let lost: Vec<String> = s
                .lost
                .iter()
                .map(|k| k.escape_debug().to_string())
                .collect();
            host.say(&format!(
                "keys of {}'s kept config this build does not know were not kept: {}",
                s.name,
                lost.join(", ")
            ));
        }
        host.say(&format!(
            "kept: {}'s config with root's current credentials for {}",
            s.name,
            labels_words(&s.labels)
        ));
    }
    for &uid in &r.unfinished {
        host.remove_records_of(uid)
            .with_context(|| format!("removing {RECORDS}/{uid}"))?;
        host.say(&format!(
            "removed: {RECORDS}/{uid}, a keep that never finished"
        ));
    }
    for name in &r.strays {
        host.remove_record_stray(name)
            .with_context(|| format!("removing {RECORDS}/{name}"))?;
        host.say(&format!(
            "removed: {RECORDS}/{name}, a temporary file an interrupted write left"
        ));
    }
    if let Some(kept) = &r.root_kept {
        if let Some(record) = &r.root_record
            && (record.kept_len != kept.len() as u64 || record.kept_sha256 != sha256_hex(kept))
        {
            bail!(
                "{ROOT_CONFIG}.{KEPT_EXT} is not the copy {RECORDS}/root.json records: nothing \
                 more has changed"
            );
        }
        host.write_root(RootFile::Config, kept)
            .with_context(|| format!("putting {ROOT_CONFIG}.{KEPT_EXT} back"))?;
        host.say(&format!("put back: {ROOT_CONFIG}"));
    }
    let bootstrap_for = bootstrap_after_revert(r.supervised, r.console_uid);
    // (uid, name): one who fails is named and the others go on (D5).
    let mut failed = Vec::new();
    for (uid, name, why) in &r.unread {
        host.say(&format!(
            "not given back: {name} (uid {uid}): their own process gave no answer: {why}"
        ));
        failed.push((*uid, name.clone()));
    }
    let mut given_back = Vec::new();
    // #4092 — `(uid, home)` of the person whose LaunchAgent loads after the
    // restart: given back, their plist back, and `bootstrap_for`.
    let mut agent = None;
    for p in &people {
        match give_back(host, p, refreshed.contains(&p.uid)).await {
            Ok(plist_back) => {
                if matches!(p.back, Back::Record { .. }) {
                    given_back.push(p.uid);
                }
                if plist_back
                    && bootstrap_for == Some(p.uid)
                    && let Some(account) = &p.account
                {
                    agent = Some((p.uid, account.home.clone()));
                }
            }
            Err(why) => {
                host.say(&format!(
                    "not given back: {} (uid {}): {why}",
                    p.name, p.uid
                ));
                failed.push((p.uid, p.name.clone()));
            }
        }
    }
    failed.sort_unstable();
    failed.dedup();
    let failed: Vec<String> = failed.into_iter().map(|(_, name)| name).collect();
    // #4122 — the person of an unfinished folder the plan named, at the same
    // point and in the same way as one given back, and once, whichever path
    // names them. `start_agent` reads their job again first, as it does
    // anyone's (#4227): a login since loads it.
    let agent = agent.or_else(|| r.unfinished_agent.as_ref().map(|a| (a.uid, a.home.clone())));
    host.say("restarting the daemon onto the files put back: live sessions end now");
    let leaving = host.status().await.ok().map(|s| DaemonInstance::of(&s));
    let back = match host.kickstart() {
        Ok(()) => wait_for_new_daemon(host, leaving, RESTART_WITHIN).await,
        Err(e) => Err(e),
    };
    let status = match back {
        Ok(status) => status,
        Err(e) => {
            if let Some((uid, _)) = &agent {
                let line = not_bootstrapped(host, *uid);
                host.say(&line);
            }
            host.say(&format!(
                "root's records stay in {RECORDS}: `sudo roomlerd one-row --revert` finishes the \
                 job"
            ));
            return Err(e.context("the restart onto the files put back"));
        }
    };
    // #4092 — only now. Until the restart answered, the daemon might still run
    // the one-row file, whose moved enrollments the person's file holds again:
    // two processes on one enrollment, which root's file going first prevents.
    // Now it runs root's file put back, which leaves this person to launchd.
    if let Some((uid, home)) = &agent
        && let Err(e) = start_agent(host, *uid, home, true).await
    {
        host.say(&format!(
            "gui/{uid}/com.roomler.agent did not start ({e:#}); launchd loads it at the next \
             login"
        ));
    }
    for uid in given_back {
        host.remove_records_of(uid)
            .with_context(|| format!("removing {RECORDS}/{uid}"))?;
    }
    if failed.is_empty() {
        // FR-155 P3 — `rekey.json`, where the plan read it, last: at a stop
        // anywhere here, while any of root's other records is there,
        // `rekey.json` is there too.
        let mut files = vec![RootFile::RootRecord, RootFile::Kept];
        if r.rekey.is_some() {
            files.push(RootFile::Rekey);
        }
        for file in files {
            host.remove_root(file)
                .with_context(|| format!("removing {}", root_path(file).display()))?;
        }
    }
    host.say(&format!(
        "two rows again: the root half is back{}",
        if status.connected {
            ", connected"
        } else {
            ", not connected yet"
        }
    ));
    host.say(
        "a retired row a person already deleted cannot come back: its token is dead, and that \
         half needs `roomlerd enroll` again",
    );
    if !failed.is_empty() {
        bail!(
            "not given back: {} (above). Root keeps their files; `sudo roomlerd one-row --revert` \
             tries again",
            failed.join(", ")
        );
    }
    Ok(())
}

/// #4312 — `--revert` restarts the daemon onto root's file put back, and on
/// that stop an ephemeral row deletes itself, so the root half would come
/// back on a dead token. The file read is the one that restart stops on:
/// root's kept copy where there is one, since it goes back first, else root's
/// own file, read as bytes ([`Host::load_root`] may repair a file). One that
/// is not there or does not parse holds no ephemeral row. `Some`: the line
/// that refuses.
fn ephemeral_revert<H: Host>(host: &H, r: &Revert) -> Result<Option<String>> {
    let (bytes, kept) = match &r.root_kept {
        Some(kept) => (kept.clone(), true),
        None => match host.read_root(RootFile::Config)? {
            Some(bytes) => (bytes, false),
            None => return Ok(None),
        },
    };
    let Ok(cfg) = crate::config::parse_text(&String::from_utf8_lossy(&bytes), ROOT_CONFIG) else {
        return Ok(None);
    };
    if !cfg.ephemeral {
        return Ok(None);
    }
    let (file, remove) = if kept {
        (
            format!("{ROOT_CONFIG}.{KEPT_EXT}, which --revert puts back first,"),
            format!(", remove {ROOT_CONFIG}.{KEPT_EXT}, whose enrollment cannot come back,"),
        )
    } else {
        (ROOT_CONFIG.to_string(), String::new())
    };
    Ok(Some(format!(
        "--revert is refused: the root half's enrollment ({}, tenant {}) in {file} is \
         ephemeral: --revert restarts the daemon onto that file, and on that stop an ephemeral \
         row deletes itself, so the root half would come back on a dead token. Remove it on the \
         Devices page ({OVER_EPHEMERAL}){remove} and enroll the root half again with a key that is \
         not ephemeral: {ROOT_CONFIG} keeps its settings. Then run this again. Nothing has changed",
        cfg.server_url, cfg.tenant_id
    )))
}

/// `--revert` as the command runs it: the plan, said, then `confirm` and the
/// revert, unless only the plan was asked for. FR-155 P3: a run that can
/// change something holds the one-row lock from before its plan's read to its
/// end ([`take_one_row_lock`]); a `--dry-run` takes none and never waits.
pub async fn revert_main<H: Host>(
    host: &mut H,
    dry_run: bool,
    confirm: impl FnOnce(&Revert) -> Result<()>,
) -> Result<()> {
    if dry_run {
        return revert_said(host, true, confirm).await;
    }
    take_one_row_lock(host).await?;
    let ran = revert_said(host, false, confirm).await;
    host.unlock_one_row();
    ran
}

/// [`revert_main`] once it may read: the plan, said, and its refusals, each
/// before anything changes; then `confirm` and the revert, unless only the
/// plan was asked for.
async fn revert_said<H: Host>(
    host: &mut H,
    dry_run: bool,
    confirm: impl FnOnce(&Revert) -> Result<()>,
) -> Result<()> {
    let Some(r) = revert_plan(host).await? else {
        bail!(
            "nothing to revert: no {ROOT_CONFIG}.{KEPT_EXT}, no record in {RECORDS}, and no copy \
             of an earlier conversion in any home"
        );
    };
    for line in describe_revert(&r) {
        host.say(&line);
    }
    // FR-155 P3 — the first refusal: a re-key in flight. P3b: one whose
    // enrollment root's file, as it is now, still holds.
    let root_now = host
        .read_root(RootFile::Config)
        .ok()
        .flatten()
        .and_then(|bytes| String::from_utf8(bytes).ok())
        .and_then(|text| crate::config::parse_text(&text, ROOT_CONFIG).ok());
    if let Some(line) = rekey_in_flight(&r, root_now.as_ref()) {
        bail!("{line}");
    }
    if r.only_unread() {
        // Nothing to put back, so nothing to restart onto; and no claim that
        // nothing is left, which only their own process could make.
        let names: Vec<&str> = r.unread.iter().map(|(_, name, _)| name.as_str()).collect();
        bail!(
            "not given back: {} (above). Nothing has changed; `sudo roomlerd one-row --revert` \
             tries again",
            names.join(", ")
        );
    }
    if let Some(line) = ephemeral_revert(host, &r)? {
        bail!("{line}");
    }
    // FR-155 P2 — each refusal of the splice's, before anything changes.
    if let Some(line) = &r.splice_stop {
        bail!("{line}");
    }
    if !r.splices.is_empty() && !host.splice_on() {
        bail!("{}", splice_off_refusal(&r.splices));
    }
    if dry_run {
        host.say("--dry-run: nothing has changed");
        return Ok(());
    }
    confirm(&r)?;
    revert(host, &r).await
}

/// FR-155 P3-2 (R1) — `rekey.json` as the plan read it, with each `pending`
/// entry `moot`, written over the record ([`Host::replace_root`]); nothing
/// where no entry is `pending`. `Err`: nothing has changed.
fn rekey_moot<H: Host>(host: &mut H, r: &Revert) -> Result<()> {
    let Some(record) = &r.rekey else {
        return Ok(());
    };
    if !record
        .entries
        .iter()
        .any(|e| e.state == RekeyState::Pending)
    {
        return Ok(());
    }
    let (release, at) = written_by();
    let mut moot = record.clone();
    let mut labels = Vec::new();
    for e in moot
        .entries
        .iter_mut()
        .filter(|e| e.state == RekeyState::Pending)
    {
        e.state = RekeyState::Moot;
        e.rotation_key = None;
        e.release = release.clone();
        e.at = at.clone();
        labels.push(e.label.clone());
    }
    host.replace_root(RootFile::Rekey, &json(&moot)?)
        .with_context(|| {
            format!(
                "writing {RECORDS}/{REKEY_NAME} with {} moot. Nothing has changed; \
                 `sudo roomlerd one-row --revert` tries again",
                labels_words(&labels)
            )
        })?;
    host.say(&format!(
        "{RECORDS}/{REKEY_NAME}: {} moot, so root's daemon asks no new credentials for {}",
        labels_words(&labels),
        if labels.len() == 1 { "it" } else { "them" }
    ));
    Ok(())
}

/// FR-155 P3 — the line that refuses `--revert` before anything changes
/// while a re-key is in flight: an entry of `rekey.json` is `requested`, and
/// root's file does not hold its new credentials yet. The revert gives each
/// half root's credentials as root's file holds them, so it runs once that
/// file holds the new ones, which `roomler status` reads as `current`. A
/// release whose daemon does not finish the request reads no such state, so
/// the line names roomlerd's latest release too, which finishes it. `None`
/// for every other state.
fn rekey_in_flight(r: &Revert, root_now: Option<&crate::config::AgentConfig>) -> Option<String> {
    let labels: Vec<String> = r
        .rekey
        .as_ref()?
        .entries
        .iter()
        .filter(|e| e.state == RekeyState::Requested)
        // FR-155 P3b — one whose enrollment root's file holds nowhere (a root
        // verb took it and stopped before its `rekey.json` write) can never
        // finish, so it holds nothing back. A file that cannot be read now
        // counts every one, as before.
        .filter(|e| root_now.is_none_or(|cfg| root_verb::holds_enrollment(cfg, e).is_some()))
        .map(|e| e.label.clone())
        .collect();
    if labels.is_empty() {
        return None;
    }
    Some(format!(
        "--revert is refused for now: the re-key of {} is in flight, and {ROOT_CONFIG} does not \
         hold its new credentials yet. Run `sudo roomlerd one-row --revert` again once \
         `roomler status` reads `current` for {}, or update roomlerd to its latest release, \
         which finishes the re-key. Nothing has changed",
        labels_words(&labels),
        if labels.len() == 1 { "it" } else { "each" }
    ))
}

/// FR-155 P2 — with `ROOMLERD_ONE_ROW_SPLICE=0`, a revert that would give a
/// half root's current credentials is refused as a whole, before anything
/// changes, so root's file still holds them for the run without the switch.
/// The line names each person and label, and the remedy.
fn splice_off_refusal(splices: &[Splice]) -> String {
    let who: Vec<String> = splices
        .iter()
        .map(|s| format!("{} (uid {}): {}", s.name, s.uid, labels_words(&s.labels)))
        .collect();
    format!(
        "--revert is refused: ROOMLERD_ONE_ROW_SPLICE=0 turns off the splice of root's current \
         credentials, and root's file holds other credentials than the ones kept for {}. Run \
         `sudo roomlerd one-row --revert` again without ROOMLERD_ONE_ROW_SPLICE=0: it gives each \
         half root's current credentials. Nothing has changed",
        who.join("; ")
    )
}

/// `roomlerd one-row`. Refused off macOS, and without root.
pub async fn run(dry_run: bool, revert: bool, yes: bool) -> Result<()> {
    #[cfg(target_os = "macos")]
    {
        mac::run(dry_run, revert, yes).await
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (dry_run, revert, yes);
        bail!("`roomlerd one-row` makes a two-row Mac one row, and this is not a Mac")
    }
}

/// FR-147 — every entry under `root` (`/Users` on a Mac) that leads to a
/// folder, as root's `stat` reads it: links followed, nothing resolved (no
/// `canonicalize`), hidden names and `Shared` skipped. Root opens nothing
/// inside: whose home an entry is, the account's own child says
/// ([`entries_of_home`]). Outside `mod mac`, so the Linux lane runs its test.
#[cfg(unix)]
pub fn scan_users(root: &Path) -> Vec<UsersEntry> {
    use std::os::unix::fs::MetadataExt as _;
    let Ok(entries) = std::fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with('.') || name == "Shared" {
            continue;
        }
        let Ok(meta) = std::fs::metadata(entry.path()) else {
            continue;
        };
        if meta.is_dir() {
            out.push(UsersEntry {
                name,
                uid: meta.uid(),
                dev: meta.dev(),
                ino: meta.ino(),
            });
        }
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    out
}

#[cfg(target_os = "macos")]
mod mac {
    use super::*;
    use std::io::Write as _;
    use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
    use tunnel_core::localapi::{Request, Response};

    const DAEMON: &str = "system/com.roomler.daemon";
    const AGENT_LABEL: &str = "com.roomler.agent";
    /// #4092 — how long one `ps` may take. It answers in well under a second;
    /// past this the read counts as no answer, which the wait waits out.
    const PS_DEADLINE: Duration = Duration::from_secs(5);

    pub(super) async fn run(dry_run: bool, revert_asked: bool, yes: bool) -> Result<()> {
        // SAFETY: geteuid has no preconditions and cannot fail.
        if unsafe { libc::geteuid() } != 0 {
            bail!("one row changes the root half: run it as `sudo roomlerd one-row`");
        }
        let mut host = MacHost::new();
        if revert_asked {
            return revert_main(&mut host, dry_run, |r| {
                go_ahead(yes, revert_digest(r), &["one-row", "--revert", "--yes"])
            })
            .await;
        }
        convert_main(&mut host, dry_run, |plan| {
            go_ahead(yes, plan_digest(plan), &["one-row", "--yes"])
        })
        .await
    }

    /// Set in the detached copy that applies what a person said yes to: the
    /// digest of that plan.
    const DETACHED: &str = "ROOMLERD_ONE_ROW_DETACHED";

    /// The plan has been said. Go ahead on a person's yes, and never in this
    /// process: under `roomler exec` it is the daemon's own child (`sh -c`
    /// hands a lone command its pid), which the daemon kills by pid when the
    /// restart stops it, before the verify and the undo. So a copy in a
    /// session of its own applies the plan, and this one waits for it and
    /// leaves with its code. The copy goes ahead only on the same plan.
    fn go_ahead(yes: bool, digest: u64, args: &[&str]) -> Result<()> {
        if let Ok(want) = std::env::var(DETACHED) {
            if want != digest.to_string() {
                bail!(
                    "this Mac changed after the plan was said, so nothing has changed: run it \
                     again"
                );
            }
            // SAFETY: signal has no memory-safety preconditions.
            unsafe {
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
            }
            return Ok(());
        }
        ask(yes)?;
        hand_over(digest, args)
    }

    /// A person's yes: `--yes`, or typed at a terminal. With no terminal
    /// (`roomler exec`) only `--yes` is one.
    fn ask(yes: bool) -> Result<()> {
        use std::io::IsTerminal;
        if yes {
            return Ok(());
        }
        if !std::io::stdin().is_terminal() {
            bail!("nothing has changed: run it again with --yes to go ahead");
        }
        print!("type yes to go ahead: ");
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        std::io::stdin().read_line(&mut line)?;
        if line.trim() != "yes" {
            bail!("nothing has changed");
        }
        Ok(())
    }

    /// Runs the detached copy to its end and leaves with its exit code. Once
    /// it has started, nothing here stops it: a Ctrl-C or a killed session
    /// ends this process, never a migration halfway.
    fn hand_over(digest: u64, args: &[&str]) -> ! {
        use std::os::unix::process::CommandExt;
        let run = || -> Result<i32> {
            let exe = std::env::current_exe().context("finding this command's own binary")?;
            let mut cmd = std::process::Command::new(exe);
            cmd.args(args)
                .env(DETACHED, digest.to_string())
                .stdin(std::process::Stdio::null());
            // SAFETY: setsid is async-signal-safe, which is all a pre_exec
            // hook may call.
            unsafe {
                cmd.pre_exec(|| {
                    libc::setsid();
                    Ok(())
                });
            }
            let mut child = cmd.spawn().context("starting the detached copy")?;
            let _ = writeln!(
                std::io::stdout(),
                "going ahead in a detached copy (pid {}): it outlives this session, and its \
                 account is also in {LOG}",
                child.id()
            );
            Ok(child.wait()?.code().unwrap_or(1))
        };
        match run() {
            Ok(code) => std::process::exit(code),
            Err(e) => {
                let _ = writeln!(std::io::stderr(), "{e:#}");
                std::process::exit(1)
            }
        }
    }

    fn launchctl(args: &[&str]) -> std::result::Result<(), String> {
        let out = std::process::Command::new("/bin/launchctl")
            .args(args)
            .stdin(std::process::Stdio::null())
            .output()
            .map_err(|e| e.to_string())?;
        if out.status.success() {
            Ok(())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }

    unsafe extern "C" {
        /// `<membership.h>`: the UUID of the account `uid`; 0 on success.
        fn mbr_uid_to_uuid(uid: libc::uid_t, uu: *mut u8) -> libc::c_int;
    }

    /// The account's UUID ([`uuid_text`]); `None` when the system has none.
    fn account_uuid(uid: u32) -> Option<String> {
        let mut uu = [0u8; 16];
        // SAFETY: `uu` holds the 16 bytes of a `uuid_t`, all the call writes.
        if unsafe { mbr_uid_to_uuid(uid, uu.as_mut_ptr()) } != 0 {
            return None;
        }
        Some(uuid_text(&uu))
    }

    /// `dir`, one of root's records' folders, as a folder of root's, mode
    /// 700: made so, or found so and set so. Never a link.
    fn private_dir(dir: &Path) -> Result<()> {
        match std::fs::DirBuilder::new().mode(0o700).create(dir) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(anyhow::Error::from(e).context(format!("creating {}", dir.display())));
            }
        }
        let meta =
            std::fs::symlink_metadata(dir).with_context(|| format!("reading {}", dir.display()))?;
        if !meta.is_dir() || meta.uid() != 0 {
            bail!("{} is not a folder of root's", dir.display());
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .with_context(|| format!("setting {} to 700", dir.display()))
    }

    fn sync_dir(dir: &Path) -> Result<()> {
        std::fs::File::open(dir)
            .and_then(|d| d.sync_all())
            .with_context(|| format!("syncing {}", dir.display()))
    }

    /// What [`RECORDS`] holds: its uid folders, and every other name but
    /// root's own records ([`record_name`]). A folder that is not there holds
    /// nothing.
    fn records_listing() -> Result<(Vec<u32>, Vec<String>)> {
        let entries = match std::fs::read_dir(RECORDS) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Ok((Vec::new(), Vec::new()));
            }
            Err(e) => return Err(anyhow::Error::from(e).context(format!("reading {RECORDS}"))),
        };
        let (mut uids, mut strays) = (Vec::new(), Vec::new());
        for entry in entries {
            let entry = entry.with_context(|| format!("reading {RECORDS}"))?;
            let name = entry.file_name().to_string_lossy().into_owned();
            // Not followed: a link named like a uid is a stray.
            let folder = entry.file_type().is_ok_and(|t| t.is_dir());
            match record_name(&name, folder) {
                RecordName::Uid(uid) => uids.push(uid),
                RecordName::Record => {}
                RecordName::Stray => strays.push(name),
            }
        }
        uids.sort_unstable();
        strays.sort();
        Ok((uids, strays))
    }

    /// FR-147 D1 — `roomlerd one-row-home <verb>` as `account`, by
    /// [`spawn_plan`]: the package's binary, started only when
    /// [`program_refusal`] finds nothing; the child's arguments, no
    /// environment, `/` as its folder, its stdio and nothing else of root's.
    /// Root's own hook, between the fork and the exec, makes it that account:
    /// a session of its own, the primary group alone, the uid, umask 077,
    /// each call checked. Never `Command::uid` or `gid`, whose group handling
    /// is not this hook's. Fed and read within [`CHILD_DEADLINE`] and
    /// [`CHILD_CAP`] on a blocking thread, never on a runtime worker.
    pub(crate) async fn spawn_person(
        account: &Account,
        verb: Verb,
        stdin: &[u8],
    ) -> Result<ChildOutput> {
        use std::os::unix::process::CommandExt as _;
        let plan = spawn_plan(account, verb);
        let lstat = std::fs::symlink_metadata(plan.program).map(|m| (m.uid(), m.mode()));
        if let Some(why) = program_refusal(lstat) {
            bail!("{why}");
        }
        if stdin.len() > crate::one_row_home::STDIN_BOUND {
            bail!(
                "its input is {} bytes, over the {} it takes",
                stdin.len(),
                crate::one_row_home::STDIN_BOUND
            );
        }
        let mut cmd = std::process::Command::new(plan.program);
        cmd.args(&plan.args).env_clear().current_dir(plan.dir);
        tunnel_core::child::inherit_only_stdio(&mut cmd);
        let (uid, gid): (libc::uid_t, libc::gid_t) = (plan.uid, plan.gid);
        // SAFETY: the hook runs in the child between the fork and the exec.
        // It allocates nothing (its values are copied integers and a stack
        // array) and calls only async-signal-safe functions, each checked.
        unsafe {
            cmd.pre_exec(move || {
                let fail = || Err(std::io::Error::last_os_error());
                if libc::setsid() == -1 {
                    return fail();
                }
                let groups = [gid];
                if libc::setgroups(1, groups.as_ptr()) != 0 {
                    return fail();
                }
                if libc::setgid(gid) != 0 {
                    return fail();
                }
                if libc::setuid(uid) != 0 {
                    return fail();
                }
                libc::umask(0o077);
                Ok(())
            });
        }
        let input = stdin.to_vec();
        let started = std::time::Instant::now();
        let (pid, result) = tokio::task::spawn_blocking(move || {
            tunnel_core::child::output_bounded_fed_pid(&mut cmd, &input, CHILD_DEADLINE, CHILD_CAP)
        })
        .await
        .context("the thread that ran it")?;
        let ran = started.elapsed();
        let Some(pid) = pid else {
            let e = result.err().map_or_else(
                || anyhow::anyhow!("no process was started"),
                anyhow::Error::from,
            );
            return Err(e.context(format!("starting {PERSON_PROGRAM}")));
        };
        let output = |code: Option<i32>, stdout: Vec<u8>, stderr: Vec<u8>| ChildOutput {
            pid,
            code,
            stdout,
            stderr,
            ran,
        };
        match result {
            Ok(out) => Ok(output(out.status.code(), out.stdout, out.stderr)),
            // Stopped at the deadline: no exit of its own.
            Err(e) if e.kind() == std::io::ErrorKind::TimedOut => {
                Ok(output(None, Vec::new(), Vec::new()))
            }
            Err(e) => {
                // It ended before it took its input: its exit and stderr say
                // how, and no reply is read from it.
                let not_taken = e
                    .get_ref()
                    .and_then(|r| r.downcast_ref::<tunnel_core::child::InputNotTaken>())
                    .map(|n| (n.status.code(), n.stderr.clone()));
                match not_taken {
                    Some((code, stderr)) => Ok(output(code, Vec::new(), stderr)),
                    None => Err(anyhow::Error::from(e).context(format!("pid {pid}"))),
                }
            }
        }
    }

    /// The account `uid` as root starts a child for it: the one-row host's
    /// lookup, and FR-151's update helper's for the console person.
    pub(crate) fn person_account(uid: u32) -> Option<Account> {
        let entry = crate::appdirs::account_entry(uid)?;
        Some(Account {
            uid: entry.uid,
            gid: entry.gid,
            name: entry.name.into_string().ok()?,
            home: entry.home.into_os_string().into_string().ok()?,
            uuid: account_uuid(entry.uid)?,
        })
    }

    struct MacHost {
        /// The log, once opened: at the start of the command, at the first
        /// line of the daemon's sweep. `Some(None)`: it could not be opened.
        log: Option<Option<std::fs::File>>,
        /// #4379 — each line is printed too: the command's are; the daemon's
        /// sweep's go to the log alone.
        print: bool,
        started: std::time::Instant,
        /// FR-155 P3 — this process applies a plan ([`DETACHED`] is set),
        /// so it takes the one-row lock. The process that says the plan and
        /// hands it over waits for the detached run and takes none, so the
        /// lock is free for that run to take.
        applies: bool,
        /// FR-155 P3 — the one-row lock, while this process holds it.
        lock: Option<crate::instance_lock::InstanceLock>,
    }

    /// [`LOG`], opened to append, made 600 where it is missing.
    fn open_log() -> Option<std::fs::File> {
        let log_path = root_path(RootFile::Log);
        if let Some(dir) = log_path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&log_path)
            .ok()
    }

    impl MacHost {
        fn new() -> Self {
            Self {
                log: Some(open_log()),
                print: true,
                started: std::time::Instant::now(),
                applies: std::env::var_os(DETACHED).is_some(),
                lock: None,
            }
        }

        /// #4379 — the daemon's sweep: a Mac with nothing to say gets no log.
        fn for_daemon() -> Self {
            Self {
                log: None,
                print: false,
                started: std::time::Instant::now(),
                applies: false,
                lock: None,
            }
        }
    }

    /// #4379 — the root daemon's sweep ([`sweep`]), started beside FR-43's
    /// supervisor by a root daemon that is not a worker: once it has run
    /// [`crate::config::CLEAN_RUN_THRESHOLD_SECS`], its reads on the blocking
    /// pool (an account lookup can be held up, #3853), then one child per
    /// person. FR-155 P4 — past the same gate and before the sweep, one after
    /// the other so their lines do not mix, the start's look for a Mac
    /// converted by an earlier release ([`existing::at_start`]). It reads only
    /// root's own tree and asks the account database nothing, so a sweep that
    /// waits for that database never holds it up. `rotation` is
    /// `ROOMLERD_CREDENTIAL_ROTATION` as root's daemon's loops read it, and
    /// `ROOMLERD_ONE_ROW_REKEY_EXISTING` is read once, here. A stop of the
    /// daemon ends both at once, at any point; a child it was waiting for ends
    /// by its own deadline ([`CHILD_DEADLINE`]).
    pub(crate) async fn sweep_at_start(
        mut shutdown: tokio::sync::watch::Receiver<bool>,
        rotation: bool,
    ) {
        let gate = existing::gate();
        let on = existing::Switches {
            existing: tunnel_core::env::flag(existing::SWITCH, true),
            rotation,
        };
        if !on.existing {
            tracing::info!(
                "ROOMLERD_ONE_ROW_REKEY_EXISTING is 0: root's daemon's start records no new \
                 credentials for a Mac converted by an earlier release"
            );
        }
        let work = async {
            tokio::time::sleep_until(gate).await;
            existing::at_start(&mut MacHost::for_daemon(), &OneRowFlock, on, gate).await;
            let read = tokio::task::spawn_blocking(|| {
                let mut host = MacHost::for_daemon();
                let planned = sweep_plan(&mut host);
                (host, planned)
            })
            .await;
            match read {
                Ok((mut host, Some(planned))) => sweep_run(&mut host, &planned).await,
                Ok((_, None)) => {}
                Err(e) => tracing::warn!(error = %e, "the sweep of people's config.toml.prev"),
            }
        };
        tokio::select! {
            () = work => {}
            _ = shutdown.wait_for(|stop| *stop) => {}
        }
    }

    #[async_trait]
    impl Host for MacHost {
        fn say(&mut self, line: &str) {
            // Never `println!`: under `roomler exec` the pipe behind stdout
            // belongs to the daemon being restarted, and `println!` panics on a
            // closed pipe, which would stop the verify and its undo midway.
            if self.print {
                let _ = writeln!(std::io::stdout(), "{line}");
            }
            if let Some(log) = self.log.get_or_insert_with(open_log).as_mut() {
                let _ = writeln!(log, "{} {line}", chrono::Utc::now().to_rfc3339());
            }
        }

        fn read_root(&self, file: RootFile) -> Result<Option<Vec<u8>>> {
            read_root_file(file)
        }

        fn write_root(&mut self, file: RootFile, bytes: &[u8]) -> Result<()> {
            put_root(file, bytes, file == RootFile::Config)
        }

        fn replace_root(&mut self, file: RootFile, bytes: &[u8]) -> Result<()> {
            put_root(file, bytes, true)
        }

        fn remove_root(&mut self, file: RootFile) -> Result<()> {
            let path = root_path(file);
            match std::fs::remove_file(&path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(
                        anyhow::Error::from(e).context(format!("removing {}", path.display()))
                    );
                }
            }
            if matches!(file, RootFile::RootRecord | RootFile::Rekey) {
                // The records' folder goes with its last record: `root.json`,
                // or `rekey.json` after it (FR-155 P3).
                let _ = std::fs::remove_dir(RECORDS);
            }
            Ok(())
        }

        fn record_uids(&self) -> Result<Vec<u32>> {
            Ok(records_listing()?.0)
        }

        fn remove_records_of(&mut self, uid: u32) -> Result<()> {
            let dir = person_records(uid);
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => {
                    Err(anyhow::Error::from(e).context(format!("removing {}", dir.display())))
                }
            }
        }

        fn record_strays(&self) -> Result<Vec<String>> {
            Ok(records_listing()?.1)
        }

        fn remove_record_stray(&mut self, name: &str) -> Result<()> {
            if name.is_empty() || name.contains('/') || name == "." || name == ".." {
                bail!("{name:?} is not a name in {RECORDS}");
            }
            let path = Path::new(RECORDS).join(name);
            let removed = match std::fs::symlink_metadata(&path) {
                Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(&path),
                Ok(_) => std::fs::remove_file(&path),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(e) => Err(e),
            };
            removed.with_context(|| format!("removing {}", path.display()))
        }

        fn load_root(&self) -> Result<AgentConfig> {
            crate::config::load(&root_path(RootFile::Config))
        }

        fn save_root(&mut self, cfg: &AgentConfig) -> Result<()> {
            crate::config::save(&root_path(RootFile::Config), cfg)
        }

        fn users(&self) -> Vec<UsersEntry> {
            scan_users(Path::new("/Users"))
        }

        fn account(&self, uid: u32) -> Option<Account> {
            person_account(uid)
        }

        fn console_uid(&self) -> Option<u32> {
            let uid = std::fs::metadata("/dev/console").ok()?.uid();
            (uid != 0).then_some(uid)
        }

        async fn is_administrator(&mut self, name: &str) -> bool {
            let name = name.to_string();
            tokio::task::spawn_blocking(move || {
                let mut cmd = std::process::Command::new("/usr/sbin/dseditgroup");
                cmd.args(["-o", "checkmember", "-m", name.as_str(), "admin"]);
                tunnel_core::child::output_bounded(&mut cmd, Duration::from_secs(10))
                    .is_ok_and(|out| out.status.success())
            })
            .await
            .unwrap_or(false)
        }

        fn agent_loaded(&mut self, uid: u32) -> bool {
            launchctl(&["print", &format!("gui/{uid}/{AGENT_LABEL}")]).is_ok()
        }

        fn bootout_agent(&mut self, uid: u32) -> Result<()> {
            let target = format!("gui/{uid}/{AGENT_LABEL}");
            let _ = launchctl(&["bootout", &target]);
            // `bootout` can return while the job still drains; `postinstall`
            // waits for it the same way, bounded.
            for _ in 0..15 {
                if !self.agent_loaded(uid) {
                    return Ok(());
                }
                std::thread::sleep(Duration::from_secs(1));
            }
            bail!("{target} is still loaded 15 s after `launchctl bootout`")
        }

        fn bootstrap(&mut self, argv: &[String]) -> Result<()> {
            let args: Vec<&str> = argv.iter().map(String::as_str).collect();
            let mut last = String::new();
            for _ in 0..5 {
                match launchctl(&args) {
                    Ok(()) => return Ok(()),
                    Err(e) => last = e,
                }
                std::thread::sleep(Duration::from_secs(2));
            }
            bail!("launchctl {}: {last}", argv.join(" "))
        }

        async fn gui_worker_runs(&mut self, uid: u32) -> Result<bool> {
            // A worker's command line carries its daemon's own path, which the
            // daemon's plist gives as the package's binary. This command may
            // have been typed through `/usr/local/bin/roomlerd`, a link into
            // it that `current_exe` does not resolve: so both.
            let mut commands = crate::macos_supervisor::worker_commands(PERSON_PROGRAM).to_vec();
            if let Some(own) = std::env::current_exe()
                .ok()
                .and_then(|p| p.into_os_string().into_string().ok())
                .filter(|own| own != PERSON_PROGRAM)
            {
                commands.extend(crate::macos_supervisor::worker_commands(&own));
            }
            // #3080 — read until `ps` exits, within its deadline, on the
            // blocking pool; one `-o` per column, as the supervisor reads it.
            let out = tokio::task::spawn_blocking(|| {
                let mut ps = std::process::Command::new("/bin/ps");
                ps.args(["-axww", "-o", "pid=", "-o", "uid=", "-o", "command="]);
                tunnel_core::child::output_bounded(&mut ps, PS_DEADLINE)
            })
            .await
            .context("the thread that ran `ps`")?
            .context("`ps`")?;
            if !out.status.success() {
                bail!("`ps` exited with {:?}", out.status.code());
            }
            let ps = String::from_utf8_lossy(&out.stdout);
            let workers =
                crate::macos_supervisor::stale_workers(&ps, &commands, std::process::id());
            Ok(workers.iter().any(|&(_, worker_uid)| worker_uid == uid))
        }

        fn kickstart_agent(&mut self, uid: u32) -> Result<()> {
            // Without `-k` (`macos_supervisor::kickstart_launch_agent`).
            launchctl(&["kickstart", &format!("gui/{uid}/{AGENT_LABEL}")])
                .map_err(anyhow::Error::msg)
        }

        async fn person(
            &mut self,
            account: &Account,
            verb: Verb,
            stdin: &[u8],
        ) -> Result<ChildOutput> {
            spawn_person(account, verb, stdin).await
        }

        async fn status(&mut self) -> Result<NodeStatus> {
            // The system socket, by name: a client's default order asks a
            // per-user daemon first, and on a two-row Mac that is the half
            // this command is retiring.
            let ask = async {
                let mut client = tunnel_core::localapi::connect_unix_served_by_root(
                    tunnel_core::localapi::system_socket_path(),
                )
                .await?;
                client.request(&Request::Status).await
            };
            match tokio::time::timeout(STATUS_WITHIN, ask).await {
                Ok(Ok(Response::Status(status))) => Ok(*status),
                Ok(Ok(other)) => bail!("the daemon answered Status with {other:?}"),
                Ok(Err(e)) => Err(e.into()),
                Err(_) => bail!("the daemon did not answer within 5 s"),
            }
        }

        fn kickstart(&mut self) -> Result<()> {
            launchctl(&["kickstart", "-k", DAEMON]).map_err(anyhow::Error::msg)
        }

        async fn sleep(&mut self, d: Duration) {
            tokio::time::sleep(d).await;
        }

        fn now(&self) -> Duration {
            self.started.elapsed()
        }

        fn splice_on(&self) -> bool {
            tunnel_core::env::flag("ONE_ROW_SPLICE", true)
        }

        fn rekey_on(&self) -> bool {
            tunnel_core::env::flag(crate::credential_rotation::SWITCH, true)
        }

        /// `flock(LOCK_EX | LOCK_NB)` on [`ONE_ROW_LOCK`], made mode 600
        /// where nothing is there, so only root opens it, then taken through
        /// `instance_lock`'s hardened open: a regular file of root's with one
        /// name; anything else is refused and left as it is. A file found
        /// there with another mode is made 600 once it is taken. The kernel
        /// lets go of it when this process ends.
        fn try_lock_one_row(&mut self) -> Result<bool> {
            if !self.applies || self.lock.is_some() {
                return Ok(true);
            }
            self.lock = flock_one_row()?;
            Ok(self.lock.is_some())
        }

        fn unlock_one_row(&mut self) {
            self.lock = None;
        }
    }

    /// One of root's files; `None` when it is not there.
    fn read_root_file(file: RootFile) -> Result<Option<Vec<u8>>> {
        let path = root_path(file);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(anyhow::Error::from(e).context(format!("reading {}", path.display()))),
        }
    }

    /// One of root's files written: a temporary file of mode 600, `fsync`,
    /// then with `over` a `rename` over the name, else a link that fails
    /// where the name is there; then the folder's `fsync`. Its folders are
    /// root:wheel 700. [`Host::write_root`] passes `over` for root's config
    /// alone, [`Host::replace_root`] always.
    fn put_root(file: RootFile, bytes: &[u8], over: bool) -> Result<()> {
        let path = root_path(file);
        match file {
            RootFile::RootRecord | RootFile::Rekey => private_dir(Path::new(RECORDS))?,
            RootFile::Person { uid, .. } | RootFile::Next { uid } => {
                private_dir(Path::new(RECORDS))?;
                private_dir(&person_records(uid))?;
            }
            _ => {}
        }
        let dir = path.parent().context("a root file has a folder")?;
        let name = path.file_name().context("a root file has a name")?;
        let temp = dir.join(format!(".{}.tmp", name.to_string_lossy()));
        let write = || -> std::io::Result<()> {
            // One a power loss left before: root's own, never a record.
            match std::fs::remove_file(&temp) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
            let mut f = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&temp)?;
            f.write_all(bytes)?;
            f.sync_all()?;
            if over {
                return std::fs::rename(&temp, &path);
            }
            // Never over a name that is there: a link to it fails.
            let linked = std::fs::hard_link(&temp, &path);
            std::fs::remove_file(&temp)?;
            linked
        };
        write().with_context(|| format!("writing {}", path.display()))?;
        sync_dir(dir)
    }

    /// `flock(LOCK_EX | LOCK_NB)` on [`ONE_ROW_LOCK`], made mode 600 where
    /// nothing is there, then taken through `instance_lock`'s hardened open:
    /// a regular file of root's with one name; anything else is refused and
    /// left as it is. A file found there with another mode is made 600 once
    /// it is taken. `None` while another open of it holds it, in this
    /// process or another.
    fn flock_one_row() -> Result<Option<crate::instance_lock::InstanceLock>> {
        flock_at(Path::new(ONE_ROW_LOCK), 0)
    }

    /// [`flock_one_row`] on the file at `path`, which must be `euid`'s:
    /// root's (0) for the one-row lock, a test's own for the cells that take
    /// the real lock.
    fn flock_at(path: &Path, euid: u32) -> Result<Option<crate::instance_lock::InstanceLock>> {
        // `create_new` follows no link at the name: one that is there, of
        // whatever kind, is left to `lock_at`'s checks.
        match std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
        {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(e) => {
                return Err(anyhow::Error::from(e).context(format!("making {}", path.display())));
            }
        }
        match crate::instance_lock::lock_at(path, euid)? {
            crate::instance_lock::AcquireOutcome::Acquired(lock) => {
                // Through the descriptor `lock_at` checked.
                lock.keep_mode(0o600)
                    .with_context(|| format!("making {} mode 600", path.display()))?;
                Ok(Some(lock))
            }
            crate::instance_lock::AcquireOutcome::AlreadyRunning => Ok(None),
        }
    }

    /// FR-155 P3-2 — root's records as root's daemon's re-key reads and
    /// writes them ([`crate::credential_rotation::Records`]): `rekey.json`,
    /// read as `--revert` reads it and replaced in one step
    /// ([`put_root`]), and the one-row lock, taken without waiting through
    /// an open of its own at each take, so two loops of the daemon exclude
    /// each other as they exclude a conversion or a revert. The lock is held
    /// while the [`WritePermit`] the take gave is alive.
    pub(crate) struct DaemonRecords;

    impl crate::credential_rotation::Records for DaemonRecords {
        fn read(&self) -> Result<Option<Vec<u8>>> {
            read_root_file(RootFile::Rekey)
        }

        fn try_lock(&mut self) -> Result<Option<WritePermit>> {
            Ok(flock_one_row()?.map(|lock| WritePermit {
                _held: Box::new(lock),
            }))
        }

        fn replace(&mut self, _permit: &WritePermit, bytes: &[u8]) -> Result<()> {
            put_root(RootFile::Rekey, bytes, true)
        }
    }

    /// FR-155 P3b — the one-row lock as root's daemon's config writes take
    /// it ([`super::write::Gate`]): one `flock` try through an open of its
    /// own, as each look's take is.
    pub(crate) struct OneRowFlock;

    impl super::write::Lock for OneRowFlock {
        fn try_once(&self) -> super::write::Tried {
            tried(flock_one_row())
        }
    }

    /// FR-155 P3b — `rekey.json` as a root verb reads it and replaces it, in
    /// one durable step, under the verb's hold of the one-row lock.
    pub(crate) struct RootRekey;

    impl super::root_verb::RekeyFile for RootRekey {
        fn read(&mut self) -> Result<Option<Vec<u8>>> {
            read_root_file(RootFile::Rekey)
        }

        fn replace(&mut self, _permit: &WritePermit, bytes: &[u8]) -> Result<()> {
            put_root(RootFile::Rekey, bytes, true)
        }
    }

    fn tried(taken: Result<Option<crate::instance_lock::InstanceLock>>) -> super::write::Tried {
        match taken {
            Ok(Some(lock)) => super::write::Tried::Taken(Box::new(lock)),
            Ok(None) => super::write::Tried::Held,
            Err(e) => super::write::Tried::Unusable(format!("{e:#}")),
        }
    }

    /// The one-row lock's `flock` on a file of a test's own: the cells
    /// that take the real lock on a Mac.
    #[cfg(test)]
    pub(crate) struct FlockAt {
        path: PathBuf,
        euid: u32,
    }

    #[cfg(test)]
    impl FlockAt {
        pub(crate) fn new(path: PathBuf, euid: u32) -> Self {
            Self { path, euid }
        }
    }

    #[cfg(test)]
    impl super::write::Lock for FlockAt {
        fn try_once(&self) -> super::write::Tried {
            tried(flock_at(&self.path, self.euid))
        }
    }
}

#[cfg(all(target_os = "macos", test))]
pub(crate) use mac::FlockAt;
/// FR-151 — the update helper starts the console person's `live-work` child
/// with FR-147's own spawn and account lookup. #4379 — the root daemon starts
/// its sweep. FR-155 P3-2 — and its loops carry the re-key on root's records.
/// FR-155 P3b — and its config writes take the one-row lock, as the root
/// verbs do, which mark `rekey.json` too.
#[cfg(target_os = "macos")]
pub(crate) use mac::{
    DaemonRecords, OneRowFlock, RootRekey, person_account, spawn_person, sweep_at_start,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::one_row_home::Reply;
    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use tunnel_core::localapi::{Credentials, GuiWorkerStatus, OrgStatus};

    const SERVER: &str = "https://roomler.example";

    fn cfg(tenant: &str, agent: &str, token: &str) -> AgentConfig {
        toml::from_str(&format!(
            "server_url = \"{SERVER}\"\nagent_token = \"{token}\"\nagent_id = \"{agent}\"\n\
             tenant_id = \"{tenant}\"\nmachine_id = \"m-1\"\nmachine_name = \"Mac\"\n"
        ))
        .unwrap()
    }

    fn org(label: &str, tenant: &str, agent: &str, token: &str) -> OrgEntry {
        OrgEntry {
            label: label.to_string(),
            server_url: SERVER.to_string(),
            ws_url: None,
            agent_token: token.to_string(),
            agent_id: agent.to_string(),
            tenant_id: tenant.to_string(),
            enabled: true,
            overlay_mode: OrgOverlayMode::Off,
            overlay_wg_secret_key: Some(format!("wg-{label}")),
            overlay_wg_key_epoch: 3,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: vec!["192.168.7.0/24".to_string()],
            netstack_socks_port: None,
        }
    }

    /// A person as Read finds them: `config`'s bytes reported by their child,
    /// no plist.
    fn person(user: &str, uid: u32, home: &Path, config: Option<AgentConfig>) -> Person {
        let mut seen = seen(uid);
        seen.config = match &config {
            Some(c) => Held::Present {
                bytes: toml::to_string(c).unwrap().into_bytes(),
                uid,
                mode: 0o600,
            },
            None => Held::Absent,
        };
        seen.plist = Held::Absent;
        Person {
            account: Account {
                home: home.to_string_lossy().replace('\\', "/"),
                ..account(uid, user)
            },
            config,
            has_plist: false,
            seen,
        }
    }

    /// The root half: tenant T1 primary, and T3 as a secondary.
    fn root() -> AgentConfig {
        let mut r = cfg("t1", "root-1", "root-token");
        r.orgs.push(org("third", "t3", "root-3", "root-token-3"));
        r
    }

    /// A person's half: T1 primary (the root holds it), T2 (it does not), T3
    /// (it does).
    fn casey() -> AgentConfig {
        let mut p = cfg("t1", "user-1", "user-token");
        p.overlay_wg_secret_key = Some("wg-user".to_string());
        p.overlay_wg_key_epoch = 2;
        p.auto_grant_session = false;
        p.orgs.push(org("contoso", "t2", "user-2", "user-token-2"));
        p.orgs.push(org("third", "t3", "user-3", "user-token-3"));
        p
    }

    /// FR-155 P2b — a second person's half: T1 primary (the root holds it),
    /// and `fabrikam`, T5 (it does not).
    fn dana() -> AgentConfig {
        let mut p = cfg("t1", "user-31", "dana-token");
        p.orgs.push(org("fabrikam", "t5", "user-5", "dana-token-5"));
        p
    }

    #[test]
    fn retired_where_the_root_holds_the_org_and_moved_where_it_does_not() {
        let home = Path::new("/Users/casey");
        let people = vec![person("casey", 501, home, Some(casey()))];
        let plan = plan(&root(), &people).unwrap();
        let fates: Vec<(Option<&str>, &Fate)> = plan
            .items
            .iter()
            .map(|i| (i.org.as_deref(), &i.fate))
            .collect();
        assert_eq!(
            fates,
            vec![
                (None, &Fate::Retired),
                (
                    Some("contoso"),
                    &Fate::Moved {
                        label: "contoso".to_string()
                    }
                ),
                (Some("third"), &Fate::Retired),
            ]
        );
        let after = &plan.root_after;
        assert!(after.macos_supervise_gui_worker && after.macos_one_row);
        // The root's own enrollments are untouched, so its row keeps its node.
        assert_eq!(after.agent_id, "root-1");
        assert_eq!(after.agent_token, "root-token");
        let moved = after.find_org("contoso").unwrap();
        // Token, agent id and WireGuard key unchanged: the same row.
        assert_eq!(moved.agent_token, "user-token-2");
        assert_eq!(moved.agent_id, "user-2");
        assert_eq!(moved.tenant_id, "t2");
        assert_eq!(moved.overlay_wg_secret_key.as_deref(), Some("wg-contoso"));
        assert_eq!(moved.overlay_wg_key_epoch, 3);
        assert_eq!(moved.advertise_routes, vec!["192.168.7.0/24".to_string()]);
        assert_eq!(moved.overlay_mode, OrgOverlayMode::Off);
        assert_eq!(after.orgs.len(), 2, "only the moved org is appended");
        assert!(
            after
                .partition_runnable_orgs()
                .iter()
                .all(|(_, problem)| problem.is_none()),
            "the root's file runs every org it holds"
        );
        // The person's file: no enrollment, the person's knobs kept.
        assert_eq!(plan.people_after.len(), 1);
        let (index, stripped) = &plan.people_after[0];
        assert_eq!(*index, 0);
        assert!(!stripped.has_primary_enrollment());
        assert!(stripped.orgs.is_empty());
        assert!(stripped.overlay_wg_secret_key.is_none());
        assert!(!stripped.auto_grant_session, "a person's floor is kept");
        assert_eq!(stripped.machine_name, "Mac");
    }

    #[test]
    fn a_moved_primary_is_named_after_its_server_and_never_takes_a_label() {
        let mut root = root();
        root.orgs.push(org("roomler-example", "t9", "root-9", "x"));
        let mut theirs = cfg("t2", "user-2", "user-token-2");
        theirs.overlay_wg_secret_key = Some("wg-user".to_string());
        theirs.overlay_wg_key_epoch = 4;
        theirs.ws_url = Some("wss://roomler.example/ws".to_string());
        let people = vec![person(
            "casey",
            501,
            Path::new("/Users/casey"),
            Some(theirs),
        )];
        let plan = plan(&root, &people).unwrap();
        assert_eq!(
            plan.items[0].fate,
            Fate::Moved {
                label: "roomler-example-2".to_string()
            }
        );
        let moved = plan.root_after.find_org("roomler-example-2").unwrap();
        assert_eq!(moved.agent_token, "user-token-2");
        assert_eq!(moved.overlay_wg_secret_key.as_deref(), Some("wg-user"));
        assert_eq!(moved.overlay_wg_key_epoch, 4);
        assert_eq!(moved.ws_url.as_deref(), Some("wss://roomler.example/ws"));
        assert!(
            plan.root_after
                .partition_runnable_orgs()
                .iter()
                .all(|(_, problem)| problem.is_none())
        );
    }

    #[test]
    fn a_long_label_still_fits_with_its_suffix() {
        let mut root = root();
        let long = "a".repeat(32);
        root.orgs.push(org(&long, "t9", "root-9", "x"));
        let label = free_label(&root, &long);
        assert_ne!(label, long);
        assert_eq!(sanitize_org_label(&label).as_deref(), Some(label.as_str()));
    }

    #[test]
    fn a_second_person_in_an_org_the_first_one_moved_is_retired() {
        let mut a = cfg("t2", "user-a", "token-a");
        a.machine_name = "Mac (a)".to_string();
        let mut b = cfg("t2", "user-b", "token-b");
        b.machine_name = "Mac (b)".to_string();
        let people = vec![
            person("a", 501, Path::new("/Users/a"), Some(a)),
            person("b", 502, Path::new("/Users/b"), Some(b)),
        ];
        let plan = plan(&root(), &people).unwrap();
        assert!(matches!(plan.items[0].fate, Fate::Moved { .. }));
        assert_eq!(plan.items[1].fate, Fate::Retired);
        assert_eq!(plan.root_after.orgs.len(), 2);
        assert_eq!(plan.people_after.len(), 2);
    }

    #[test]
    fn an_ephemeral_half_the_root_does_not_hold_stops_the_plan() {
        let mut theirs = cfg("t2", "user-2", "token");
        theirs.ephemeral = true;
        let people = vec![person(
            "casey",
            501,
            Path::new("/Users/casey"),
            Some(theirs),
        )];
        let e = plan(&root(), &people).unwrap_err().to_string();
        assert!(e.contains("ephemeral"), "{e}");
        // #4312 — one the root holds stops it too: retired, its row would go
        // at the bootout or to the reaper, and `--revert` could not bring it
        // back.
        let mut held = cfg("t1", "user-1", "token");
        held.ephemeral = true;
        let people = vec![person("casey", 501, Path::new("/Users/casey"), Some(held))];
        assert!(plan(&root(), &people).is_err());
    }

    /// #4312 — a person's ephemeral enrollment in an org the root holds would
    /// be retired, and its row would go at the bootout, or to the reaper while
    /// it stays retired, so `--revert` could not bring it back. The line names
    /// the person and the org, says why, and how to go on.
    #[test]
    fn a_held_ephemeral_person_stops_the_plan_for_the_row_it_would_lose() {
        let mut held = casey();
        held.ephemeral = true;
        let people = vec![person("casey", 501, Path::new("/Users/casey"), Some(held))];
        let e = plan(&root(), &people).unwrap_err().to_string();
        for want in [
            "casey's enrollment",
            SERVER,
            "tenant t1",
            "is ephemeral, and the root half holds that org",
            "`--revert` could not bring it back",
            "Remove it on the Devices page (an ephemeral row never turns permanent)",
            "enroll casey's half again with a key that is not ephemeral: that half's config",
            "Nothing has changed",
        ] {
            assert!(e.contains(want), "{want:?} in {e}");
        }
        assert!(
            !e.contains("into a new"),
            "#4331: the same file works now: {e}"
        );
    }

    /// #4312 — the unheld refusal keeps its meaning, and its way on no longer
    /// sends a person to enroll the root half there, where the held refusal
    /// would stop them next.
    #[test]
    fn an_unheld_ephemeral_person_is_refused_in_words_true_for_it() {
        let mut theirs = cfg("t2", "user-2", "token");
        theirs.ephemeral = true;
        let people = vec![person(
            "casey",
            501,
            Path::new("/Users/casey"),
            Some(theirs),
        )];
        let e = plan(&root(), &people).unwrap_err().to_string();
        for want in [
            "casey's enrollment",
            "tenant t2",
            "the root half does not hold that org",
            "lives only with the half that enrolled it",
            "Remove it on the Devices page (an ephemeral row never turns permanent)",
            "enroll casey's half again with a key that is not ephemeral: that half's config",
            "Nothing has changed",
        ] {
            assert!(e.contains(want), "{want:?} in {e}");
        }
        assert!(!e.contains("enroll the root half there"), "{e}");
        assert!(
            !e.contains("into a new"),
            "#4331: the same file works now: {e}"
        );
    }

    #[test]
    fn a_root_half_with_no_enrollment_stops_the_plan() {
        let empty = AgentConfig::for_person_with_no_enrollment("Mac").unwrap();
        assert!(plan(&empty, &[]).is_err());
    }

    #[test]
    fn a_person_with_nothing_enrolled_is_left_alone() {
        let blank = AgentConfig::for_person_with_no_enrollment("Mac").unwrap();
        let people = vec![person("casey", 501, Path::new("/Users/casey"), Some(blank))];
        let plan = plan(&root(), &people).unwrap();
        assert!(plan.items.is_empty());
        assert!(plan.people_after.is_empty());
    }

    #[test]
    fn the_notes_name_what_a_person_should_know_first() {
        let mut root = root();
        root.orgs[0].enabled = false;
        let mut theirs = cfg("t2", "user-2", "token");
        theirs.overlay_enabled = true;
        let mut third = org("third", "t3", "user-3", "token-3");
        third.overlay_mode = OrgOverlayMode::Netstack;
        theirs.orgs.push(third);
        theirs.tunnel_routes = vec![tunnel_core::localapi::RouteDescriptor {
            id: String::new(),
            kind: tunnel_core::localapi::FlowKind::Forward,
            node: "n".to_string(),
            local: 8080,
            remote: Some("127.0.0.1:80".to_string()),
            transport: String::new(),
            enabled: true,
            org: None,
        }];
        let people = vec![person(
            "casey",
            501,
            Path::new("/Users/casey"),
            Some(theirs),
        )];
        let notes = plan(&root, &people).unwrap().notes.join("\n");
        assert!(notes.contains("with its overlay off"), "{notes}");
        assert!(notes.contains("only overlay address"), "{notes}");
        assert!(notes.contains("roomlerd org enable third"), "{notes}");
        assert!(notes.contains("tunnel route"), "{notes}");
    }

    #[test]
    fn without_enrollments_keeps_every_other_key() {
        let mut theirs = casey();
        theirs.rc_max_sessions = Some(2);
        theirs.privacy_mode_allowed = true;
        let stripped = without_enrollments(&theirs);
        assert!(!stripped.has_primary_enrollment());
        let identity_blank = toml::to_string(&without_enrollments(&stripped)).unwrap();
        assert_eq!(
            identity_blank,
            toml::to_string(&stripped).unwrap(),
            "idempotent"
        );
        let mut put_back = stripped.clone();
        put_back.server_url = theirs.server_url.clone();
        put_back.ws_url = theirs.ws_url.clone();
        put_back.agent_token = theirs.agent_token.clone();
        put_back.agent_id = theirs.agent_id.clone();
        put_back.tenant_id = theirs.tenant_id.clone();
        put_back.ephemeral = theirs.ephemeral;
        put_back.orgs = theirs.orgs.clone();
        put_back.overlay_wg_secret_key = theirs.overlay_wg_secret_key.clone();
        put_back.overlay_wg_key_epoch = theirs.overlay_wg_key_epoch;
        assert_eq!(
            toml::to_string(&put_back).unwrap(),
            toml::to_string(&theirs).unwrap(),
            "nothing but the identity changed"
        );
    }

    fn worker(one_row: bool, attached: bool, words: Option<&[&str]>) -> GuiWorkerStatus {
        GuiWorkerStatus {
            attached,
            permissions: words.map(|w| w.iter().map(|s| s.to_string()).collect()),
            one_row,
            // FR-157 P1 — the verify reads the three above and never these.
            state: None,
            reason: None,
        }
    }

    fn status(connected: bool, gui: Option<GuiWorkerStatus>, orgs: &[(&str, bool)]) -> NodeStatus {
        let mut s: NodeStatus = serde_json::from_str(&format!(
            r#"{{"node_id":"n","name":"Mac","version":"v","mode":"service","connected":{connected}}}"#
        ))
        .unwrap();
        s.gui_worker = gui;
        s.orgs = orgs
            .iter()
            .map(|(label, connected)| OrgStatus {
                label: label.to_string(),
                server_url: SERVER.to_string(),
                tenant_id: None,
                agent_id: None,
                primary: false,
                enabled: true,
                connected: *connected,
                terminal_error: None,
                updates_ignored: 0,
                overlay_mode: "off".to_string(),
                token_expires_at: None,
                credentials: None,
            })
            .collect();
        s
    }

    #[test]
    fn one_row_is_connected_every_moved_org_and_a_worker_that_can_see_the_screen() {
        let full = worker(true, true, Some(&["screen-capture", "input"]));
        let moved = vec!["contoso".to_string()];
        let ok = status(true, Some(full.clone()), &[("contoso", true)]);
        assert_eq!(missing(&ok, &moved), None);
        let cases = [
            (
                status(false, Some(full.clone()), &[("contoso", true)]),
                "not connected",
            ),
            (
                status(true, Some(full.clone()), &[("contoso", false)]),
                "`contoso` is not connected",
            ),
            (
                status(true, Some(full.clone()), &[]),
                "`contoso` is not running",
            ),
            (status(true, None, &[("contoso", true)]), "does not report"),
            (
                status(
                    true,
                    Some(worker(false, true, Some(&["screen-capture"]))),
                    &[("contoso", true)],
                ),
                "does not run one row",
            ),
            (
                status(true, Some(worker(true, false, None)), &[("contoso", true)]),
                "no GUI worker",
            ),
            (
                status(true, Some(worker(true, true, None)), &[("contoso", true)]),
                "not announced",
            ),
            (
                status(
                    true,
                    Some(worker(true, true, Some(&["input"]))),
                    &[("contoso", true)],
                ),
                "no Screen Recording grant (it reports: input)",
            ),
        ];
        for (s, want) in cases {
            let got = missing(&s, &moved).unwrap_or_default();
            assert!(got.contains(want), "{got:?} should say {want:?}");
        }
    }

    /// One person's files on the fake Mac: `(bytes, mode)` each.
    #[derive(Debug, Clone, Default, PartialEq, Eq)]
    struct FakeHome {
        config: Option<(Vec<u8>, u32)>,
        plist: Option<(Vec<u8>, u32)>,
        legacy_config: Option<(Vec<u8>, u32)>,
        legacy_plist: Option<(Vec<u8>, u32)>,
        /// `~/Library/LaunchAgents` is root's (#3763).
        agents_locked: bool,
        /// FR-155 P2 — the config an older release kept is root's, 0600:
        /// the person's process reads it as `eacces`.
        legacy_roots: bool,
    }

    /// How a scripted child ends instead of doing its verb.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Script {
        Exit(i32),
        /// It acts, then the deadline stops it before it answers.
        StoppedAfterActing,
        /// #4097 — it acts, then exits 1, as a `convert` whose config write
        /// failed after the plist went.
        FailedAfterActing,
        /// #4097 — it cannot be started.
        NotRun,
        Garbage,
        OtherUid,
    }

    /// A Mac: root's own files, and each person's files, which only that
    /// person's child (the four verbs, as `one_row_home` does them) changes.
    /// The daemon answers depend on how often it was restarted.
    struct Fake {
        root: BTreeMap<RootFile, Vec<u8>>,
        /// Other names directly under `/etc/roomler/one-row`.
        strays: BTreeSet<String>,
        homes: BTreeMap<u32, FakeHome>,
        accounts: BTreeMap<u32, Account>,
        said: Vec<String>,
        calls: Vec<String>,
        counts: HashMap<&'static str, usize>,
        /// Fail the n-th call of this effect.
        fail: Option<(&'static str, usize)>,
        scripts: HashMap<(u32, &'static str), Script>,
        loaded: HashSet<u32>,
        console: Option<u32>,
        kicks: u32,
        /// After how many polls a restarted daemon answers as the new one.
        lag: u32,
        polls_since_kick: u32,
        /// The first daemon never leaves: no restart ever answers.
        stuck: bool,
        /// What the daemon reports once restarted `n` times.
        daemon: fn(u32) -> NodeStatus,
        /// The virtual clock: only a sleep moves it.
        clock: Duration,
        /// #4092 — the screen worker the leaving daemon ran as each uid:
        /// `Some(n)` still runs for the next `n` reads, `None` never stops.
        /// No call of the `Host` stops one.
        workers: HashMap<u32, Option<u32>>,
        /// `ps` gives no answer.
        ps_fails: bool,
        /// #4097 — what each person's agent saves as a bootout stops it: the
        /// config's bytes and mode, written over their config then.
        stop_saves: HashMap<u32, (Vec<u8>, u32)>,
        /// #4227 — `(effect, n, uid)`: `uid` logs in just before the n-th
        /// call of that effect, and launchd loads their LaunchAgent from the
        /// plist in their home, where one is there.
        login_at: Option<(&'static str, usize, u32)>,
        /// #4184 — the people whose `convert` and `put-back` are done as
        /// `one_row_home` does them, on a home that also holds what this fake
        /// does not: the config's `.prev`. #4379: and `blank-prev`.
        real: BTreeMap<u32, crate::one_row_home::ChildHome>,
        /// #4379 — how often `/Users` was read.
        users_read: std::cell::Cell<usize>,
        /// #4379 — what each child was fed: its uid, its verb's word, its
        /// stdin.
        fed: Vec<(u32, &'static str, Vec<u8>)>,
        /// FR-155 P2 — `ROOMLERD_ONE_ROW_SPLICE` as [`Host::splice_on`] reads
        /// it: on unless a test turns it off.
        splice: bool,
        /// FR-155 P2 — every write of this file of root's fails until the
        /// test clears it.
        fail_writes_of: Option<RootFile>,
        /// FR-155 P2 — at the first restart, root's daemon gives this moved
        /// org new credentials ([`renew`]); `renewed` holds them then.
        renews_at_kick: Option<&'static str>,
        renewed: Option<Creds>,
        /// FR-155 P2b — the effects that may change something, counted from
        /// the last [`Fake::fault_at`]: root's writes and removes,
        /// `save_root`, each child whose verb may change a home, the restarts
        /// and launchd's.
        effects: usize,
        /// FR-155 P2b — the n-th of those effects fails, or the run stops
        /// there ([`Fault`]).
        fault: Option<(usize, Fault)>,
        /// FR-155 P2b — the run has stopped: no effect changes anything.
        stopped: bool,
        /// FR-155 P2b — the effect the fault fell on, as `calls` names it.
        faulted: Option<String>,
        /// FR-155 P3 — another process holds the one-row lock until the
        /// clock reads this; `Duration::MAX`: it never lets go.
        lock_elsewhere_until: Option<Duration>,
        /// FR-155 P3 — this run holds the one-row lock.
        locked: bool,
        /// FR-155 P3 — each take and let-go of the one-row lock, with how
        /// many `calls` were made by then and the clock.
        lock_log: Vec<(&'static str, usize, Duration)>,
        /// FR-155 P3-2 — root's daemon's own open of the one-row lock: held
        /// while a permit its look took is alive.
        daemon_lock: crate::credential_rotation::testing::LockFlag,
        /// FR-155 P3-4 — `ROOMLERD_CREDENTIAL_ROTATION` as [`Host::rekey_on`]
        /// reads it: on unless a test turns it off.
        rekey: bool,
        /// FR-155 P3-4 — root's daemon reports each org's `credentials` in
        /// `Status` from `rekey.json`, as P3-2's does; off, it reports none, as
        /// a daemon before P3-2.
        reports_credentials: bool,
        /// FR-155 P3-4 — the orgs whose `credentials` it does not report: a
        /// record their loop cannot read.
        silent: Vec<&'static str>,
        /// FR-155 P3-4 — root's daemon's looks, once the run has let go of the
        /// one-row lock: after this many `Status` reads from then, each
        /// `pending` entry of an org named here takes its state, written as
        /// the daemon writes it. An entry not named stays as it is.
        daemon_rekeys: Option<(u32, Vec<(&'static str, RekeyState)>)>,
        /// FR-155 P3-4 — `Status` reads since the run let go of the lock.
        unlocked_reads: u32,
        /// FR-155 P3-4 — `Status` gives no answer once the run has let go of
        /// the lock.
        status_down_unlocked: bool,
        /// FR-155 P3-4 — how long each `Status` read takes on the clock once
        /// the run has let go of the lock, answered or not: on a Mac,
        /// [`STATUS_WITHIN`] at most.
        wait_read_takes: Duration,
        /// FR-155 P3-4 — how many lines the run had said at each let-go of
        /// the lock.
        said_at_let_go: Vec<usize>,
        /// FR-155 P4 — the reads of root's tree: each `read_root` and each
        /// `record_uids`.
        reads: std::cell::Cell<usize>,
        /// FR-155 P4 — every read of these files of root's fails.
        fail_reads: Vec<RootFile>,
        /// FR-155 P4 — the listing of root's uid folders fails.
        uids_fail: bool,
        /// FR-155 P4 — what another run wrote (`Some`) or removed (`None`)
        /// while it held the one-row lock: read in place of root's own.
        elsewhere: std::sync::Arc<std::sync::Mutex<BTreeMap<RootFile, Option<Vec<u8>>>>>,
        /// FR-155 P4 — each `write_root` that wrote, logged here too: a
        /// `FakeLock`'s own log, so the lock's takes and lets-go are in order
        /// with the writes.
        events: Option<std::sync::Arc<std::sync::Mutex<Vec<String>>>>,
    }

    /// FR-155 P2b — what the fault does to the effect it falls on.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Fault {
        /// That effect fails and changes nothing, and the run goes on as it
        /// does after that error.
        Fail,
        /// The run stops there, as at a kill or a power loss: that effect and
        /// every one after it change nothing.
        Stop,
    }

    fn one_row_daemon(kicks: u32) -> NodeStatus {
        match kicks {
            0 => status(true, Some(worker(false, false, None)), &[("third", true)]),
            1 => status(
                true,
                Some(worker(true, true, Some(&["screen-capture", "input"]))),
                &[("third", true), ("contoso", true)],
            ),
            _ => status(true, Some(worker(false, false, None)), &[("third", true)]),
        }
    }

    fn no_grant_daemon(kicks: u32) -> NodeStatus {
        match kicks {
            1 => status(
                true,
                Some(worker(true, true, Some(&["input"]))),
                &[("third", true), ("contoso", true)],
            ),
            _ => one_row_daemon(kicks),
        }
    }

    /// FR-155 P2b — [`one_row_daemon`], with dana's moved org too.
    fn two_moved_daemon(kicks: u32) -> NodeStatus {
        match kicks {
            1 => status(
                true,
                Some(worker(true, true, Some(&["screen-capture", "input"]))),
                &[("third", true), ("contoso", true), ("fabrikam", true)],
            ),
            _ => one_row_daemon(kicks),
        }
    }

    fn toml_of(cfg: &AgentConfig) -> Vec<u8> {
        toml::to_string(cfg).unwrap().into_bytes()
    }

    impl Fake {
        /// Root's file, and casey's (uid 501, at the console, their agent
        /// loaded) with its plist.
        fn new(daemon: fn(u32) -> NodeStatus) -> Self {
            let home = FakeHome {
                config: Some((toml_of(&casey()), 0o600)),
                plist: Some((b"<plist/>".to_vec(), 0o644)),
                ..FakeHome::default()
            };
            Self {
                root: BTreeMap::from([(RootFile::Config, toml_of(&root()))]),
                strays: BTreeSet::new(),
                homes: BTreeMap::from([(501, home)]),
                accounts: BTreeMap::from([(501, account(501, "casey"))]),
                said: Vec::new(),
                calls: Vec::new(),
                counts: HashMap::new(),
                fail: None,
                scripts: HashMap::new(),
                loaded: HashSet::from([501]),
                console: Some(501),
                kicks: 0,
                lag: 2,
                polls_since_kick: 0,
                stuck: false,
                daemon,
                clock: Duration::ZERO,
                workers: HashMap::new(),
                ps_fails: false,
                stop_saves: HashMap::new(),
                login_at: None,
                real: BTreeMap::new(),
                users_read: std::cell::Cell::new(0),
                fed: Vec::new(),
                splice: true,
                fail_writes_of: None,
                renews_at_kick: None,
                renewed: None,
                effects: 0,
                fault: None,
                stopped: false,
                faulted: None,
                lock_elsewhere_until: None,
                locked: false,
                lock_log: Vec::new(),
                daemon_lock: Default::default(),
                rekey: true,
                reports_credentials: false,
                silent: Vec::new(),
                daemon_rekeys: None,
                unlocked_reads: 0,
                status_down_unlocked: false,
                wait_read_takes: Duration::ZERO,
                said_at_let_go: Vec::new(),
                reads: std::cell::Cell::new(0),
                fail_reads: Vec::new(),
                uids_fail: false,
                elsewhere: Default::default(),
                events: None,
            }
        }

        /// FR-155 P4 — root's tree as a read finds it: root's own files, with
        /// what another run wrote or removed in their place.
        fn root_now(&self) -> BTreeMap<RootFile, Vec<u8>> {
            let mut now = self.root.clone();
            for (file, there) in self.elsewhere.lock().unwrap().iter() {
                match there {
                    Some(bytes) => now.insert(*file, bytes.clone()),
                    None => now.remove(file),
                };
            }
            now
        }

        /// FR-155 P3-4 — `uid`'s config is `cfg`'s bytes now.
        fn with_config(mut self, uid: u32, cfg: &AgentConfig) -> Self {
            self.homes.get_mut(&uid).unwrap().config = Some((toml_of(cfg), 0o600));
            self
        }

        /// FR-155 P3-4 — `label`'s `credentials` as P3-2's daemon reports
        /// them (`credential_rotation::status_of`): `current` with no
        /// `rekey.json` or no entry of it, none while the record does not
        /// parse.
        fn credentials_of(&self, label: &str) -> Option<Credentials> {
            let Some(bytes) = self.root.get(&RootFile::Rekey) else {
                return Some(Credentials::Current);
            };
            let record = serde_json::from_slice::<RekeyRecord>(bytes).ok()?;
            Some(match record.entries.iter().find(|e| e.label == label) {
                None => Credentials::Current,
                Some(e) => match e.state {
                    RekeyState::Pending | RekeyState::Requested => Credentials::RekeyPending,
                    RekeyState::Refused => Credentials::RekeyRefused,
                    RekeyState::Done | RekeyState::Moot => Credentials::Current,
                },
            })
        }

        /// FR-155 P3-4 — root's daemon's looks write each `pending` entry of
        /// the orgs named their state, in one replace of the record.
        fn daemon_writes(&mut self, states: &[(&'static str, RekeyState)]) {
            let Some(bytes) = self.root.get(&RootFile::Rekey) else {
                return;
            };
            let mut record: RekeyRecord = serde_json::from_slice(bytes).expect("rekey.json parses");
            for e in &mut record.entries {
                if let Some((_, state)) = states.iter().find(|(label, _)| *label == e.label)
                    && e.state == RekeyState::Pending
                {
                    e.state = *state;
                    e.release = "root's daemon".to_string();
                }
            }
            self.root
                .insert(RootFile::Rekey, serde_json::to_vec_pretty(&record).unwrap());
        }

        /// #4184 — `uid`'s `convert` and `put-back` done by `one_row_home`
        /// itself, each on their files as they are then. #4379: and
        /// `blank-prev`.
        fn with_real_child(mut self, uid: u32) -> Self {
            let h = &self.homes[&uid];
            let home = crate::one_row_home::ChildHome::with(h.config.as_ref(), h.plist.as_ref());
            self.real.insert(uid, home);
            self
        }

        /// A second person, ana (uid 502), whose enrollment the root holds.
        fn with_ana(mut self) -> Self {
            self.accounts.insert(502, account(502, "ana"));
            self.homes.insert(
                502,
                FakeHome {
                    config: Some((toml_of(&cfg("t1", "user-9", "ana-token")), 0o600)),
                    plist: Some((b"<plist ana/>".to_vec(), 0o644)),
                    ..FakeHome::default()
                },
            );
            self
        }

        /// FR-155 P2b — a second person whose enrollment moves: dana (uid
        /// 503, [`dana`]), with a plist.
        fn with_dana(mut self) -> Self {
            self.accounts.insert(503, account(503, "dana"));
            self.homes.insert(
                503,
                FakeHome {
                    config: Some((toml_of(&dana()), 0o600)),
                    plist: Some((b"<plist dana/>".to_vec(), 0o644)),
                    ..FakeHome::default()
                },
            );
            self
        }

        fn hit(&mut self, effect: &'static str) -> Result<()> {
            let n = self.counts.entry(effect).or_default();
            *n += 1;
            let n = *n;
            if let Some((at, call, uid)) = self.login_at
                && (at, call) == (effect, n)
                && self.homes.get(&uid).is_some_and(|h| h.plist.is_some())
            {
                self.loaded.insert(uid);
            }
            if self.fail == Some((effect, n)) {
                bail!("{effect} #{n} failed (the test said so)");
            }
            Ok(())
        }

        /// FR-155 P2b — the `n`-th effect from here that may change something
        /// fails, or the run stops there.
        fn fault_at(&mut self, n: usize, how: Fault) {
            self.effects = 0;
            self.fault = Some((n, how));
            self.stopped = false;
            self.faulted = None;
        }

        /// FR-155 P2b — the run after: no fault, and every effect acts again.
        fn clear_fault(&mut self) {
            self.fault = None;
            self.stopped = false;
        }

        /// FR-155 P2b — one effect that may change something, `what` as
        /// `calls` names it: `Err`, with nothing changed, when the fault falls
        /// on it or the run has stopped.
        fn effect(&mut self, what: impl FnOnce() -> String) -> Result<()> {
            if self.stopped {
                bail!("the run has stopped (the test said so)");
            }
            self.effects += 1;
            let Some((n, how)) = self.fault else {
                return Ok(());
            };
            if n != self.effects {
                return Ok(());
            }
            let what = what();
            self.stopped = how == Fault::Stop;
            let e = anyhow::anyhow!("{what} failed (the test said so)");
            self.faulted = Some(what);
            Err(e)
        }

        /// FR-155 P3-2 — one of root's records written over, as a whole: an
        /// effect `fault_at` counts.
        fn replace_record(&mut self, file: RootFile, bytes: &[u8]) -> Result<()> {
            self.effect(|| format!("replace {file:?}"))?;
            self.root.insert(file, bytes.to_vec());
            self.calls.push(format!("replace {file:?}"));
            Ok(())
        }

        /// Everything on the fake Mac: root's files and every home.
        fn files(&self) -> (BTreeMap<RootFile, Vec<u8>>, BTreeMap<u32, FakeHome>) {
            (self.root.clone(), self.homes.clone())
        }

        fn said(&self) -> String {
            self.said.join("\n")
        }

        fn wrote(&self) -> bool {
            let reads = ["read ", "status: ", "worker "];
            self.calls
                .iter()
                .any(|c| !reads.iter().any(|r| c.starts_with(r)) && c != "dseditgroup")
        }

        /// The person's files as every release before root's side left a
        /// conversion: the config's copy and the plist's in `<F>`, a blank
        /// config in its place, no plist, the agent booted out. Root's own
        /// kept copy is gone: an older revert put it back and stopped.
        fn converted_by_an_older_release(&mut self) {
            let h = self.homes.get_mut(&501).unwrap();
            h.legacy_config = h.config.take();
            h.config = Some((toml_of(&without_enrollments(&casey())), 0o600));
            h.legacy_plist = h.plist.take();
            self.loaded.clear();
        }

        fn root_bytes(&self) -> Vec<u8> {
            self.root[&RootFile::Config].clone()
        }

        fn root_cfg(&self) -> AgentConfig {
            crate::config::parse_text(std::str::from_utf8(&self.root_bytes()).unwrap(), "root")
                .unwrap()
        }

        /// What the person's child does for `verb`, on that person's files.
        /// `Err`: its exit code.
        fn act(
            &mut self,
            uid: u32,
            verb: Verb,
            stdin: &[u8],
            reply: &mut Reply,
        ) -> Result<(), i32> {
            use crate::one_row_home::{ConvertAnswer, Expect, Kept, Legacy, PutBackAnswer};
            let h = self.homes.get_mut(&uid).ok_or(1)?;
            let sum = |f: &Option<(Vec<u8>, u32)>| f.as_ref().map(|(b, _)| sha256_hex(b));
            match verb {
                Verb::Read => {
                    let held = |f: &Option<(Vec<u8>, u32)>| match f {
                        Some((bytes, mode)) => Held::Present {
                            bytes: bytes.clone(),
                            uid,
                            mode: *mode,
                        },
                        None => Held::Absent,
                    };
                    let entry = |f: &Option<(Vec<u8>, u32)>| match f {
                        Some((_, mode)) => Entry {
                            kind: Kind::File,
                            uid: Some(uid),
                            mode: Some(*mode),
                            writable: true,
                        },
                        None => ABSENT,
                    };
                    let mut s = seen(uid);
                    s.config = held(&h.config);
                    s.plist = held(&h.plist);
                    s.legacy = LegacyEntries {
                        config: entry(&h.legacy_config),
                        plist: entry(&h.legacy_plist),
                    };
                    s.legacy_config = held(&h.legacy_config);
                    if h.legacy_roots && h.legacy_config.is_some() {
                        s.legacy.config = Entry {
                            kind: Kind::File,
                            uid: Some(0),
                            mode: Some(0o600),
                            writable: false,
                        };
                        s.legacy_config = Held::Unreadable {
                            error: ReadError::Eacces,
                            uid: Some(0),
                            mode: Some(0o600),
                        };
                    }
                    if h.agents_locked {
                        s.agents_dir = Entry {
                            writable: false,
                            ..dir_of(0, 0o755)
                        };
                    }
                    reply.read = Some(s);
                }
                Verb::Convert { config, plist } => {
                    let of =
                        |f: &Option<(Vec<u8>, u32)>| Expect::of(f.as_ref().map(|(b, _)| &b[..]));
                    if of(&h.config) != config || of(&h.plist) != plist {
                        return Err(3);
                    }
                    if h.plist.is_some() && h.agents_locked {
                        return Err(4);
                    }
                    if let Some((bytes, mode)) = h.config.take() {
                        let cfg =
                            crate::config::parse_text(std::str::from_utf8(&bytes).unwrap(), "p")
                                .unwrap();
                        h.config = Some((toml_of(&without_enrollments(&cfg)), mode));
                    }
                    let plist_removed = h.plist.take().is_some();
                    reply.convert = Some(ConvertAnswer {
                        config_sha256: sum(&h.config),
                        plist_removed,
                    });
                }
                Verb::PutBack => {
                    let kept: Kept = serde_json::from_slice(stdin).map_err(|_| 2)?;
                    if let Some(bytes) = kept.config {
                        h.config = Some((bytes, kept.config_mode.unwrap_or(0o600)));
                    }
                    if let Some(bytes) = kept.plist {
                        if h.agents_locked {
                            return Err(4);
                        }
                        h.plist = Some((bytes, kept.plist_mode.unwrap_or(0o644)));
                    }
                    reply.put_back = Some(PutBackAnswer {
                        config_sha256: sum(&h.config),
                        plist_sha256: sum(&h.plist),
                    });
                }
                Verb::PutBackLegacy => {
                    let config = h.legacy_config.is_some();
                    if config {
                        h.config = h.legacy_config.take();
                    }
                    let plist = h.legacy_plist.is_some();
                    if plist {
                        if h.agents_locked {
                            return Err(4);
                        }
                        h.plist = h.legacy_plist.take();
                    }
                    reply.put_back_legacy = Some(Legacy { config, plist });
                }
                // FR-151: the one-row move never asks it.
                Verb::LiveWork => return Err(2),
                // #4379 — this fake keeps no `.prev`: a home that holds one is
                // a real child's (`with_real_child`).
                Verb::BlankPrev => {
                    reply.blank_prev = Some(crate::one_row_home::BlankPrevAnswer {
                        found: false,
                        sha256: None,
                    });
                }
                // FR-155 P2 — `person` has the real child answer it.
                Verb::RefreshLegacy => return Err(2),
            }
            Ok(())
        }
    }

    #[async_trait]
    impl Host for Fake {
        fn say(&mut self, line: &str) {
            self.said.push(line.to_string());
        }
        fn read_root(&self, file: RootFile) -> Result<Option<Vec<u8>>> {
            self.reads.set(self.reads.get() + 1);
            if self.fail_reads.contains(&file) {
                bail!("reading {file:?} failed (the test said so)");
            }
            if let Some(there) = self.elsewhere.lock().unwrap().get(&file) {
                return Ok(there.clone());
            }
            Ok(self.root.get(&file).cloned())
        }
        fn write_root(&mut self, file: RootFile, bytes: &[u8]) -> Result<()> {
            self.effect(|| format!("write {file:?}"))?;
            self.hit("write_root")?;
            if self.fail_writes_of == Some(file) {
                bail!("writing {file:?} failed (the test said so)");
            }
            assert!(
                file == RootFile::Config || !self.root_now().contains_key(&file),
                "a record is never written over: {file:?}"
            );
            self.root.insert(file, bytes.to_vec());
            self.calls.push(format!("write {file:?}"));
            if let Some(events) = &self.events {
                events.lock().unwrap().push(format!("write {file:?}"));
            }
            Ok(())
        }
        fn replace_root(&mut self, file: RootFile, bytes: &[u8]) -> Result<()> {
            self.replace_record(file, bytes)
        }
        fn remove_root(&mut self, file: RootFile) -> Result<()> {
            self.effect(|| format!("remove {file:?}"))?;
            self.root.remove(&file);
            self.calls.push(format!("remove {file:?}"));
            Ok(())
        }
        fn record_uids(&self) -> Result<Vec<u32>> {
            self.reads.set(self.reads.get() + 1);
            if self.uids_fail {
                bail!("listing /etc/roomler/one-row failed (the test said so)");
            }
            let mut uids: Vec<u32> = self
                .root_now()
                .keys()
                .filter_map(|f| match f {
                    RootFile::Person { uid, .. } | RootFile::Next { uid } => Some(*uid),
                    _ => None,
                })
                .collect();
            uids.sort_unstable();
            uids.dedup();
            Ok(uids)
        }
        fn remove_records_of(&mut self, uid: u32) -> Result<()> {
            self.effect(|| format!("remove records {uid}"))?;
            self.root.retain(|f, _| {
                !matches!(f, RootFile::Person { uid: u, .. } | RootFile::Next { uid: u } if *u == uid)
            });
            self.calls.push(format!("remove records {uid}"));
            Ok(())
        }
        fn record_strays(&self) -> Result<Vec<String>> {
            Ok(self.strays.iter().cloned().collect())
        }
        fn remove_record_stray(&mut self, name: &str) -> Result<()> {
            self.effect(|| format!("remove stray {name}"))?;
            self.strays.remove(name);
            self.calls.push(format!("remove stray {name}"));
            Ok(())
        }
        fn load_root(&self) -> Result<AgentConfig> {
            Ok(self.root_cfg())
        }
        fn save_root(&mut self, cfg: &AgentConfig) -> Result<()> {
            self.effect(|| "save root".to_string())?;
            self.hit("save_root")?;
            self.root.insert(RootFile::Config, toml_of(cfg));
            self.calls.push("save root".to_string());
            Ok(())
        }
        fn users(&self) -> Vec<UsersEntry> {
            self.users_read.set(self.users_read.get() + 1);
            self.homes
                .keys()
                .map(|uid| UsersEntry {
                    // #4379 — a home whose account is gone keeps its folder's
                    // name.
                    name: self
                        .accounts
                        .get(uid)
                        .map_or_else(|| format!("gone-{uid}"), |a| a.name.clone()),
                    uid: *uid,
                    dev: 1,
                    ino: u64::from(*uid),
                })
                .collect()
        }
        fn account(&self, uid: u32) -> Option<Account> {
            self.accounts.get(&uid).cloned()
        }
        fn console_uid(&self) -> Option<u32> {
            self.console
        }
        async fn is_administrator(&mut self, _name: &str) -> bool {
            self.calls.push("dseditgroup".to_string());
            true
        }
        fn agent_loaded(&mut self, uid: u32) -> bool {
            self.loaded.contains(&uid)
        }
        fn bootout_agent(&mut self, uid: u32) -> Result<()> {
            self.effect(|| format!("bootout {uid}"))?;
            self.hit("bootout")?;
            self.loaded.remove(&uid);
            // The agent's graceful stop saves before launchd lets it go.
            if let Some(save) = self.stop_saves.get(&uid).cloned() {
                self.homes.get_mut(&uid).unwrap().config = Some(save);
            }
            self.calls.push(format!("bootout {uid}"));
            Ok(())
        }
        fn bootstrap(&mut self, argv: &[String]) -> Result<()> {
            self.effect(|| format!("bootstrap {}", argv.join(" ")))?;
            self.hit("bootstrap")?;
            let uid: u32 = argv[1].trim_start_matches("gui/").parse().unwrap();
            assert_eq!(argv, bootstrap_argv(uid, &self.accounts[&uid].home));
            assert!(
                self.homes[&uid].plist.is_some(),
                "a LaunchAgent is bootstrapped from its plist"
            );
            // #4227 — launchd refuses a job it has loaded already.
            if self.loaded.contains(&uid) {
                self.calls
                    .push(format!("bootstrap {uid}: refused, already loaded"));
                bail!("Bootstrap failed: 37: Operation already in progress");
            }
            self.loaded.insert(uid);
            self.calls.push(format!("bootstrap {uid}"));
            Ok(())
        }
        async fn gui_worker_runs(&mut self, uid: u32) -> Result<bool> {
            if self.ps_fails {
                self.calls.push(format!("worker {uid}: no answer"));
                bail!("`ps` did not exit within 5 s (the test said so)");
            }
            let runs = match self.workers.get(&uid).copied() {
                None => false,
                Some(None) => true,
                Some(Some(0)) => {
                    self.workers.remove(&uid);
                    false
                }
                Some(Some(n)) => {
                    self.workers.insert(uid, Some(n - 1));
                    true
                }
            };
            let word = if runs { "runs" } else { "gone" };
            self.calls.push(format!("worker {uid}: {word}"));
            Ok(runs)
        }
        fn kickstart_agent(&mut self, uid: u32) -> Result<()> {
            self.effect(|| format!("agent kickstart {uid}"))?;
            self.hit("kickstart_agent")?;
            self.calls.push(format!("agent kickstart {uid}"));
            Ok(())
        }
        async fn person(
            &mut self,
            account: &Account,
            verb: Verb,
            stdin: &[u8],
        ) -> Result<ChildOutput> {
            // FR-155 P2b — `read` and `live-work` change no file.
            if !matches!(verb, Verb::Read | Verb::LiveWork) {
                self.effect(|| format!("{} {}", verb.word(), account.uid))?;
            }
            self.calls.push(format!("{} {}", verb.word(), account.uid));
            self.fed.push((account.uid, verb.word(), stdin.to_vec()));
            let script = self.scripts.get(&(account.uid, verb.word())).copied();
            let out = |code: Option<i32>, stdout: Vec<u8>| ChildOutput {
                pid: 4242,
                code,
                stdout,
                stderr: b" said\x07 this\n".to_vec(),
                ran: Duration::from_millis(300),
            };
            match script {
                Some(Script::Exit(code)) => return Ok(out(Some(code), Vec::new())),
                Some(Script::Garbage) => return Ok(out(Some(0), b"not json".to_vec())),
                Some(Script::NotRun) => bail!("spawning it failed (the test said so)"),
                _ => {}
            }
            // FR-155 P2 — `refresh-legacy` as `one_row_home` does it, on the
            // person's files as they are now, the files an older release
            // kept included; the `config.toml.pre-one-row` it leaves is
            // theirs from then on.
            if verb == Verb::RefreshLegacy
                && let Some(h) = self.homes.get_mut(&account.uid)
            {
                let mut home =
                    crate::one_row_home::ChildHome::with(h.config.as_ref(), h.plist.as_ref());
                home.hold_legacy(h.legacy_config.as_ref(), h.legacy_plist.as_ref());
                let done = home.answer(verb, account.uid, account.gid, stdin);
                h.legacy_config = home.legacy_config();
                return Ok(match script {
                    Some(Script::StoppedAfterActing) => out(None, Vec::new()),
                    Some(Script::FailedAfterActing) => out(Some(1), Vec::new()),
                    _ => ChildOutput {
                        code: Some(done.exit.code()),
                        stdout: done.stdout,
                        stderr: done.stderr.into_bytes(),
                        ..out(None, Vec::new())
                    },
                });
            }
            // #4184 — the verb as `one_row_home` does it, on the files as they
            // are now; what it leaves is the person's files from then on.
            if matches!(verb, Verb::Convert { .. } | Verb::PutBack | Verb::BlankPrev)
                && let Some(home) = self.real.get_mut(&account.uid)
            {
                let h = self.homes.get_mut(&account.uid).unwrap();
                home.hold(h.config.as_ref(), h.plist.as_ref());
                let done = home.answer(verb, account.uid, account.gid, stdin);
                h.config = home.config();
                h.plist = home.plist();
                return Ok(match script {
                    Some(Script::StoppedAfterActing) => out(None, Vec::new()),
                    Some(Script::FailedAfterActing) => out(Some(1), Vec::new()),
                    _ => ChildOutput {
                        code: Some(done.exit.code()),
                        stdout: done.stdout,
                        stderr: done.stderr.into_bytes(),
                        ..out(None, Vec::new())
                    },
                });
            }
            let mut reply = Reply {
                v: crate::one_row_home::FORMAT,
                version: crate::one_row_home::VERSION.to_string(),
                uid: account.uid,
                gid: account.gid,
                groups: vec![account.gid],
                read: None,
                convert: None,
                put_back: None,
                put_back_legacy: None,
                live_work: None,
                blank_prev: None,
                refresh_legacy: None,
            };
            if let Err(code) = self.act(account.uid, verb, stdin, &mut reply) {
                return Ok(out(Some(code), Vec::new()));
            }
            match script {
                Some(Script::StoppedAfterActing) => Ok(out(None, Vec::new())),
                Some(Script::FailedAfterActing) => Ok(out(Some(1), Vec::new())),
                Some(Script::OtherUid) => {
                    reply.uid += 1;
                    Ok(out(Some(0), serde_json::to_vec(&reply).unwrap()))
                }
                _ => Ok(out(Some(0), serde_json::to_vec(&reply).unwrap())),
            }
        }
        async fn status(&mut self) -> Result<NodeStatus> {
            // FR-155 P3-4 — the run has let go of the one-row lock.
            let unlocked = !self.locked && !self.said_at_let_go.is_empty();
            if unlocked {
                self.clock += self.wait_read_takes;
            }
            if unlocked && self.status_down_unlocked {
                self.calls.push("status: no answer".to_string());
                bail!("the daemon did not answer within 5 s (the test said so)");
            }
            self.polls_since_kick += 1;
            // The leaving daemon still answers for a moment after the ask.
            let kicks = if self.stuck {
                0
            } else if self.kicks > 0 && self.polls_since_kick <= self.lag {
                self.kicks - 1
            } else {
                self.kicks
            };
            let mut s = (self.daemon)(kicks);
            s.pid = Some(1000 + kicks);
            s.started_at_ms = Some(u64::from(kicks));
            // Which daemon answered: restarted `kicks` times.
            self.calls.push(format!("status: daemon {kicks}"));
            // FR-155 P3-4 — root's daemon's looks take the lock once the run
            // has let go of it.
            if unlocked {
                self.unlocked_reads += 1;
                if let Some((after, states)) = self.daemon_rekeys.clone()
                    && self.unlocked_reads > after
                {
                    self.daemon_rekeys = None;
                    self.daemon_writes(&states);
                }
            }
            if self.reports_credentials {
                for org in &mut s.orgs {
                    org.credentials = if self.silent.iter().any(|l| *l == org.label) {
                        None
                    } else {
                        self.credentials_of(&org.label)
                    };
                }
            }
            Ok(s)
        }
        fn kickstart(&mut self) -> Result<()> {
            self.effect(|| "kickstart".to_string())?;
            self.hit("kickstart")?;
            self.kicks += 1;
            self.polls_since_kick = 0;
            self.calls.push("kickstart".to_string());
            if let Some(label) = self.renews_at_kick.take() {
                self.renewed = Some(renew(&mut self.root, label));
            }
            Ok(())
        }
        async fn sleep(&mut self, d: Duration) {
            self.clock += d;
        }
        fn now(&self) -> Duration {
            self.clock
        }
        fn splice_on(&self) -> bool {
            self.splice
        }
        fn rekey_on(&self) -> bool {
            self.rekey
        }
        fn try_lock_one_row(&mut self) -> Result<bool> {
            if self
                .lock_elsewhere_until
                .is_some_and(|until| self.clock < until)
                || self.daemon_lock.held()
            {
                return Ok(false);
            }
            if !self.locked {
                self.locked = true;
                self.lock_log.push(("taken", self.calls.len(), self.clock));
            }
            Ok(true)
        }
        fn unlock_one_row(&mut self) {
            if self.locked {
                self.locked = false;
                self.lock_log.push(("let go", self.calls.len(), self.clock));
                self.said_at_let_go.push(self.said.len());
            }
        }
    }

    /// FR-155 P3-2 — root's daemon's look on the fake Mac: `rekey.json`, the
    /// one-row lock through the daemon's own open of it, which a run's hold
    /// or another process's keeps from it, and writes `fault_at` counts.
    impl crate::credential_rotation::Records for Fake {
        fn read(&self) -> Result<Option<Vec<u8>>> {
            self.read_root(RootFile::Rekey)
        }
        fn try_lock(&mut self) -> Result<Option<WritePermit>> {
            if self.locked
                || self
                    .lock_elsewhere_until
                    .is_some_and(|until| self.clock < until)
            {
                return Ok(None);
            }
            Ok(self.daemon_lock.take())
        }
        fn replace(&mut self, _permit: &WritePermit, bytes: &[u8]) -> Result<()> {
            self.replace_record(RootFile::Rekey, bytes)
        }
    }

    /// FR-155 P3 — `rekey.json` with one entry per `(label, state)`, of the
    /// moved org's identity (casey's `contoso`), a `requested` one with its
    /// rotation key ([`KEY`]).
    fn rekey_json(entries: &[(&str, &str)]) -> Vec<u8> {
        let entries: Vec<serde_json::Value> = entries
            .iter()
            .map(|(label, state)| {
                let mut e = serde_json::json!({
                    "label": label,
                    "server_url": SERVER,
                    "tenant_id": "t2",
                    "agent_id": "user-2",
                    "from_gen": 0,
                    "state": state,
                    "release": "test",
                    "at": "2026-11-29T00:00:00Z",
                });
                if *state == "requested" {
                    e["rotation_key"] = serde_json::Value::from(KEY);
                }
                e
            })
            .collect();
        serde_json::to_vec_pretty(&serde_json::json!({ "v": RECORD_FORMAT, "entries": entries }))
            .unwrap()
    }

    /// FR-155 P3 — a rotation key: the base64 of 32 bytes.
    const KEY: &str = "S2V5LWJ5dGVzLW9mLWEtcm90YXRpb24taW4tdGVzdHM=";

    /// Read as the command does it; the read children's calls forgotten.
    async fn read_now(mac: &mut Fake) -> Read {
        let read = read_mac(mac).await.unwrap();
        mac.calls.clear();
        read
    }

    async fn convert_now(mac: &mut Fake) -> Result<()> {
        let read = read_now(mac).await;
        migrate(mac, &read, false, |_| Ok(())).await
    }

    /// `--revert` as the command drives it, without the yes.
    async fn revert_now(mac: &mut Fake) -> Result<()> {
        revert_main(mac, false, |_| Ok(())).await
    }

    /// The people `--revert` gives their old copies back to
    /// (`put-back-legacy`).
    fn legacy_uids(r: &Revert) -> Vec<u32> {
        r.people
            .iter()
            .filter(|p| matches!(p.back, Back::Legacy))
            .map(|p| p.uid)
            .collect()
    }

    fn calls_of(mac: &Fake, words: &[&str]) -> Vec<String> {
        mac.calls
            .iter()
            .filter(|c| words.iter().any(|w| c.starts_with(w)))
            .cloned()
            .collect()
    }

    #[tokio::test]
    async fn a_migration_that_verifies_reports_the_retired_rows_and_keeps_its_copies() {
        let mut mac = Fake::new(one_row_daemon);
        let (root_before, homes_before) = mac.files();
        let read = read_now(&mut mac).await;
        let said = plan_digest(&plan(&read.root, &read.people).unwrap());
        migrate(&mut mac, &read, false, |asked| {
            // What is confirmed is the plan that was said.
            assert_eq!(plan_digest(asked), said);
            Ok(())
        })
        .await
        .unwrap();

        let root_now = mac.root_cfg();
        assert!(root_now.macos_supervise_gui_worker && root_now.macos_one_row);
        assert_eq!(root_now.agent_token, "root-token");
        assert_eq!(
            root_now.find_org("contoso").map(|o| o.agent_token.as_str()),
            Some("user-token-2")
        );
        let home = &mac.homes[&501];
        let person_now = crate::config::parse_text(
            std::str::from_utf8(&home.config.as_ref().unwrap().0).unwrap(),
            "p",
        )
        .unwrap();
        assert!(!person_now.has_primary_enrollment() && person_now.orgs.is_empty());
        assert!(home.plist.is_none(), "the person's own process removed it");
        // Root keeps the files as they were, in its own tree.
        assert_eq!(mac.root[&RootFile::Kept], root_before[&RootFile::Config]);
        let person_file = |part| mac.root[&RootFile::Person { uid: 501, part }].clone();
        assert_eq!(
            person_file(Part::Config),
            homes_before[&501].config.as_ref().unwrap().0
        );
        assert_eq!(person_file(Part::Plist), b"<plist/>".to_vec());
        let record: PersonRecord = serde_json::from_slice(&person_file(Part::Record)).unwrap();
        assert_eq!((record.uid, record.uuid.as_str()), (501, "UUID-501"));
        assert!(record.plist.existed);
        let after: AfterRecord = serde_json::from_slice(&person_file(Part::After)).unwrap();
        assert_eq!(
            after.config_sha256,
            Some(sha256_hex(&home.config.as_ref().unwrap().0))
        );
        assert!(!mac.loaded.contains(&501), "the LaunchAgent is booted out");
        assert_eq!(mac.counts.get("kickstart"), Some(&1));
        let said = mac.said();
        for want in [
            "one row: the root half is connected",
            &format!("DELETE {SERVER}/api/tenant/t1/agent/user-1"),
            &format!("DELETE {SERVER}/api/tenant/t3/agent/user-3"),
            "live sessions end",
            // C8: each child's pid, uid, verb, exit, time and identity.
            "casey's one-row-home convert: pid 4242, uid 501, exit 0, 0.3 s, it ran as uid=501 \
             gid=20 groups=[20], stderr \"said\\u{7} this\"",
        ] {
            assert!(said.contains(want), "{want:?} in {said}");
        }
        assert!(
            !said.contains("agent/user-2"),
            "a moved row is not deleted: {said}"
        );
    }

    #[tokio::test]
    async fn a_dry_run_writes_nothing() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        let read = read_now(&mut mac).await;
        migrate(&mut mac, &read, true, |_| panic!("a dry run asks nothing"))
            .await
            .unwrap();
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
        assert!(mac.said().contains("the plan"));
        assert!(mac.said().contains("--dry-run: nothing has changed"));
    }

    #[tokio::test]
    async fn no_yes_changes_nothing() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        let read = read_now(&mut mac).await;
        let e = migrate(&mut mac, &read, false, |_| bail!("nothing has changed"))
            .await
            .unwrap_err();
        assert!(e.to_string().contains("nothing has changed"));
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote());
    }

    #[tokio::test]
    async fn a_migration_whose_verify_fails_leaves_the_mac_as_it_was() {
        let mut mac = Fake::new(no_grant_daemon);
        let before = mac.files();
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("no Screen Recording grant"), "{e}");
        assert!(e.contains("the Mac is as it was"), "{e}");
        // Root's file and the person's byte for byte, root's records gone.
        assert_eq!(mac.files(), before);
        assert!(mac.loaded.contains(&501), "the LaunchAgent is loaded again");
        // #4092: the bootstrap comes after the undo's own restart.
        assert_eq!(
            calls_of(&mac, &["kickstart", "bootstrap", "put-back"]),
            ["kickstart", "put-back 501", "kickstart", "bootstrap 501"]
        );
    }

    #[tokio::test]
    async fn a_step_that_fails_puts_back_everything_before_it() {
        // Root's file is written after the keeps and the bootout.
        let mut mac = Fake::new(one_row_daemon);
        mac.fail = Some(("save_root", 1));
        let before = mac.files();
        let e = convert_now(&mut mac).await.unwrap_err();
        assert!(format!("{e:#}").contains("the Mac is as it was"), "{e:#}");
        assert_eq!(mac.files(), before);
        assert!(mac.loaded.contains(&501));
        assert_eq!(mac.counts.get("kickstart"), None, "never restarted");
    }

    #[tokio::test]
    async fn a_keep_that_fails_changes_nothing() {
        let mut mac = Fake::new(one_row_daemon);
        mac.fail = Some(("write_root", 2));
        let before = mac.files();
        assert!(convert_now(&mut mac).await.is_err());
        assert_eq!(mac.files(), before);
        assert_eq!(mac.counts.get("bootout"), None);
        assert_eq!(mac.counts.get("save_root"), None);
    }

    /// T7: the undo's restart never answers, then a revert's does not either:
    /// root's records and its kept copy stay, and `--revert` finishes.
    #[tokio::test]
    async fn records_go_only_after_the_restart_answers() {
        let mut mac = Fake::new(one_row_daemon);
        let (root_before, homes_before) = mac.files();
        mac.stuck = true;
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("no restarted daemon answered"), "{e}");
        assert_eq!(mac.homes, homes_before);
        assert_eq!(mac.root_bytes(), root_before[&RootFile::Config]);
        assert!(mac.root.contains_key(&RootFile::Kept));
        assert!(mac.root.contains_key(&RootFile::RootRecord));
        assert!(
            mac.said()
                .contains("`sudo roomlerd one-row --revert` finishes the job")
        );
        assert!(revert_now(&mut mac).await.is_err());
        assert!(mac.root.contains_key(&RootFile::Person {
            uid: 501,
            part: Part::Record
        }));
        assert!(mac.root.contains_key(&RootFile::Kept));
        mac.stuck = false;
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.files(), (root_before, homes_before));
    }

    #[tokio::test]
    async fn copies_from_an_earlier_migration_stop_it_before_anything_changes() {
        let mut mac = Fake::new(one_row_daemon);
        mac.root.insert(RootFile::Kept, b"earlier".to_vec());
        let before = mac.files();
        let e = convert_now(&mut mac).await.unwrap_err();
        assert!(e.to_string().contains("earlier migration"), "{e}");
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote());
    }

    /// T8: a uid folder whose `record.json` never landed.
    #[tokio::test]
    async fn an_unfinished_keep_is_dropped() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        let config = RootFile::Person {
            uid: 501,
            part: Part::Config,
        };
        mac.root.insert(config, b"half".to_vec());
        let e = convert_now(&mut mac).await.unwrap_err().to_string();
        assert!(
            e.contains("earlier migration") && e.contains("/etc/roomler/one-row/501"),
            "{e}"
        );
        revert_now(&mut mac).await.unwrap();
        assert!(
            mac.said().contains("removed: /etc/roomler/one-row/501"),
            "{}",
            mac.said()
        );
        assert_eq!(mac.files(), before);
    }

    /// T8b: a temporary file a power loss left directly under the records'
    /// folder, between its write and its rename, is refused and cleared as T8's
    /// unfinished keep is.
    #[tokio::test]
    async fn a_stray_temporary_file_is_a_leftover_the_revert_removes() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        mac.strays.insert(".root.json.tmp".to_string());
        let e = convert_now(&mut mac).await.unwrap_err().to_string();
        assert!(
            e.contains("earlier migration")
                && e.contains("/etc/roomler/one-row/.root.json.tmp")
                && e.contains("--revert"),
            "{e}"
        );
        assert!(!mac.wrote());
        revert_now(&mut mac).await.unwrap();
        assert!(
            mac.said()
                .contains("removed: /etc/roomler/one-row/.root.json.tmp, a temporary file"),
            "{}",
            mac.said()
        );
        assert!(mac.strays.is_empty());
        assert_eq!(mac.files(), before);
    }

    #[tokio::test]
    async fn a_mac_that_is_one_row_already_is_left_alone() {
        let mut mac = Fake::new(one_row_daemon);
        let mut read = read_now(&mut mac).await;
        read.root.macos_supervise_gui_worker = true;
        read.root.macos_one_row = true;
        read.people[0].config = Some(AgentConfig::for_person_with_no_enrollment("Mac").unwrap());
        read.people[0].has_plist = false;
        mac.loaded.clear();
        let before = mac.files();
        migrate(&mut mac, &read, false, |_| panic!("nothing to ask"))
            .await
            .unwrap();
        assert_eq!(mac.files(), before);
        assert!(mac.said().contains("one row already"));
    }

    /// #4312 — an ephemeral root half stops the plan: one-row restarts the
    /// daemon, and on that stop an ephemeral row deletes itself. Nothing is
    /// written and launchd is asked nothing.
    #[tokio::test]
    async fn an_ephemeral_root_half_stops_the_plan_and_changes_nothing() {
        let mut mac = Fake::new(one_row_daemon);
        let mut ephemeral = root();
        ephemeral.ephemeral = true;
        mac.root.insert(RootFile::Config, toml_of(&ephemeral));
        let before = mac.files();
        let e = convert_now(&mut mac).await.unwrap_err().to_string();
        for want in [
            "the root half's enrollment",
            SERVER,
            "tenant t1",
            "is ephemeral",
            "one-row restarts the daemon, and on that stop an ephemeral row deletes itself",
            "Remove it on the Devices page (an ephemeral row never turns permanent) and enroll",
            "the root half again with a key that is not ephemeral: /etc/roomler/config.toml keeps",
            "Nothing has changed",
        ] {
            assert!(e.contains(want), "{want:?} in {e}");
        }
        assert!(
            !e.contains("into a new"),
            "#4331: the same file works now: {e}"
        );
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
        assert!(mac.loaded.contains(&501), "casey's agent is not booted out");
        // With nobody's enrollment to take, the restart alone is that stop,
        // and a dry run says so too.
        let mut mac = Fake::new(one_row_daemon);
        mac.root.insert(RootFile::Config, toml_of(&ephemeral));
        let mut read = read_now(&mut mac).await;
        read.people[0].config = Some(AgentConfig::for_person_with_no_enrollment("Mac").unwrap());
        let before = mac.files();
        let e = migrate(&mut mac, &read, true, |_| panic!("nothing to ask"))
            .await
            .unwrap_err()
            .to_string();
        assert!(e.contains("the root half's enrollment"), "{e}");
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
    }

    /// #4312 — a Mac that is one row already, its root half ephemeral, is left
    /// alone as before: one-row stops nothing there, so nothing is refused.
    #[tokio::test]
    async fn an_ephemeral_mac_that_is_one_row_already_is_left_alone() {
        let mut mac = Fake::new(one_row_daemon);
        let mut read = read_now(&mut mac).await;
        read.root.ephemeral = true;
        read.root.macos_supervise_gui_worker = true;
        read.root.macos_one_row = true;
        read.people[0].config = Some(AgentConfig::for_person_with_no_enrollment("Mac").unwrap());
        read.people[0].has_plist = false;
        mac.loaded.clear();
        let before = mac.files();
        migrate(&mut mac, &read, false, |_| panic!("nothing to ask"))
            .await
            .unwrap();
        assert_eq!(mac.files(), before);
        assert!(mac.said().contains("one row already"));
    }

    /// #4312 — a permanent root, a permanent person and an ephemeral one: the
    /// plan stops on the ephemeral one before anything is kept, booted out or
    /// written, for either person.
    #[tokio::test]
    async fn a_mixed_mac_stops_on_its_ephemeral_person_and_writes_nothing() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        let mut ana = cfg("t1", "user-9", "ana-token");
        ana.ephemeral = true;
        mac.homes.get_mut(&502).unwrap().config = Some((toml_of(&ana), 0o600));
        mac.loaded.insert(502);
        let before = mac.files();
        let e = convert_now(&mut mac).await.unwrap_err().to_string();
        assert!(
            e.contains("ana's enrollment") && e.contains("is ephemeral"),
            "{e}"
        );
        assert!(
            !e.contains("casey"),
            "the permanent person is no reason: {e}"
        );
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
        assert!(mac.loaded.contains(&501) && mac.loaded.contains(&502));
    }

    /// #4312 — `--revert` restarts the daemon onto root's file put back, and
    /// on that stop an ephemeral row deletes itself. So an ephemeral root file
    /// stops it before anything changes: no file written, no launchctl call.
    /// The file read is the one the restart stops on: root's kept copy where
    /// there is one, which goes back first; else root's own file.
    #[tokio::test]
    async fn revert_refuses_an_ephemeral_root_half_before_any_change() {
        let mut ephemeral = root();
        ephemeral.ephemeral = true;
        // Converted with root's kept copy, which `--revert` writes back.
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        let mut now = mac.root_cfg();
        now.ephemeral = true;
        mac.root.insert(RootFile::Config, toml_of(&now));
        let kept = toml_of(&ephemeral);
        let mut record: RootRecord =
            serde_json::from_slice(&mac.root[&RootFile::RootRecord]).unwrap();
        record.kept_sha256 = sha256_hex(&kept);
        record.kept_len = kept.len() as u64;
        mac.root
            .insert(RootFile::RootRecord, serde_json::to_vec(&record).unwrap());
        mac.root.insert(RootFile::Kept, kept);
        mac.calls.clear();
        let before = mac.files();
        let e = format!("{:#}", revert_now(&mut mac).await.unwrap_err());
        for want in [
            "--revert is refused",
            "/etc/roomler/config.toml.pre-one-row",
            SERVER,
            "tenant t1",
            "is ephemeral",
            "an ephemeral row deletes itself",
            "Remove it on the Devices page (an ephemeral row never turns permanent)",
            "remove /etc/roomler/config.toml.pre-one-row, whose enrollment cannot come back, and",
            "a key that is not ephemeral: /etc/roomler/config.toml keeps its settings",
            "Nothing has changed",
        ] {
            assert!(e.contains(want), "{want:?} in {e}");
        }
        assert!(
            !e.contains("into a new"),
            "#4331: the same file works now: {e}"
        );
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
        // Converted by an older release: its revert reads root's own file.
        let mut old = Fake::new(one_row_daemon);
        old.root.insert(RootFile::Config, toml_of(&ephemeral));
        old.converted_by_an_older_release();
        let before = old.files();
        let e = format!("{:#}", revert_now(&mut old).await.unwrap_err());
        for want in [
            "--revert is refused",
            "tenant t1",
            "is ephemeral",
            "Remove it on the Devices page (an ephemeral row never turns permanent) and enroll",
            "a key that is not ephemeral: /etc/roomler/config.toml keeps its settings",
            "Nothing has changed",
        ] {
            assert!(e.contains(want), "{want:?} in {e}");
        }
        assert!(
            !e.contains("into a new"),
            "#4331: the same file works now: {e}"
        );
        assert!(!e.contains(".pre-one-row"), "{e}");
        assert_eq!(old.files(), before);
        assert!(!old.wrote(), "{:?}", old.calls);
    }

    #[tokio::test]
    async fn revert_gives_back_the_two_row_mac() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        convert_now(&mut mac).await.unwrap();
        assert_ne!(mac.files(), before);
        let r = revert_plan(&mut mac).await.unwrap().unwrap();
        assert_eq!((r.people.len(), r.supervised), (1, false));
        assert_eq!(
            bootstrap_after_revert(r.supervised, r.console_uid),
            Some(501),
            "the root left that half to its LaunchAgent"
        );
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            mac.files(),
            before,
            "the files as they were, root's records gone"
        );
        assert!(mac.loaded.contains(&501));
        assert_eq!(mac.counts.get("kickstart"), Some(&2));
        assert!(revert_plan(&mut mac).await.unwrap().is_none());
    }

    #[test]
    fn revert_bootstraps_only_what_the_root_left_to_launchd() {
        assert_eq!(bootstrap_after_revert(false, Some(501)), Some(501));
        assert_eq!(bootstrap_after_revert(true, Some(501)), None);
        assert_eq!(bootstrap_after_revert(false, None), None);
    }

    /// #4092: until the restart, the one-row daemon's screen worker runs as
    /// the person and holds their single-instance lock, and an agent that
    /// finds it held exits 0 for good. So the person's agent is bootstrapped
    /// only after the restarted daemon has answered and that worker is gone,
    /// then kickstarted without `-k`.
    #[tokio::test]
    async fn revert_starts_the_agent_once_the_restart_has_answered() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "put-back",
                    "kickstart",
                    "status: daemon 2",
                    "worker",
                    "bootstrap",
                    "agent"
                ]
            ),
            [
                "put-back 501",
                "kickstart",
                "status: daemon 2",
                "worker 501: gone",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
        assert!(mac.loaded.contains(&501));
    }

    /// #4092: a worker that still runs for three reads after the restart:
    /// the bootstrap waits until it has gone.
    #[tokio::test]
    async fn revert_waits_for_the_old_screen_worker_to_stop() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.workers.insert(501, Some(3));
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            calls_of(&mac, &["worker", "bootstrap", "agent"]),
            [
                "worker 501: runs",
                "worker 501: runs",
                "worker 501: runs",
                "worker 501: gone",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
        assert!(
            !mac.said().contains("sudo launchctl kickstart"),
            "{}",
            mac.said()
        );
    }

    /// #4092: a worker still there when the bound has passed, and a `ps`
    /// that never answers. The bootstrap and the kickstart run anyway, the
    /// line names what starts the agent once the worker has stopped, and
    /// nothing stops the worker: no call of the `Host` can.
    #[tokio::test]
    async fn revert_bootstraps_after_the_bound_and_leaves_the_worker_alone() {
        for ps_fails in [false, true] {
            let mut mac = Fake::new(one_row_daemon);
            convert_now(&mut mac).await.unwrap();
            mac.workers.insert(501, None);
            mac.ps_fails = ps_fails;
            let start = mac.now();
            revert_now(&mut mac).await.unwrap();
            assert!(
                mac.now() - start >= WORKER_GONE_WITHIN,
                "ps_fails {ps_fails}"
            );
            assert_eq!(
                calls_of(&mac, &["bootstrap", "agent"]),
                ["bootstrap 501", "agent kickstart 501"],
                "ps_fails {ps_fails}"
            );
            let said = mac.said();
            assert!(
                said.contains("`sudo launchctl kickstart gui/501/com.roomler.agent`"),
                "ps_fails {ps_fails}: {said}"
            );
            assert_eq!(
                said.contains("`ps` gave no answer"),
                ps_fails,
                "ps_fails {ps_fails}: {said}"
            );
            assert_eq!(mac.workers.get(&501), Some(&None), "nothing stopped it");
        }
    }

    /// Supervision on before the conversion: the installer had removed the
    /// plist, so `--revert` loads no LaunchAgent, kickstarts none and waits
    /// for no worker, as before #4092.
    #[tokio::test]
    async fn revert_with_supervision_on_starts_no_agent() {
        let mut mac = Fake::new(one_row_daemon);
        let mut on = mac.root_cfg();
        on.macos_supervise_gui_worker = true;
        mac.root.insert(RootFile::Config, toml_of(&on));
        convert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert!(
            calls_of(&mac, &["worker", "bootstrap", "agent"]).is_empty(),
            "{:?}",
            mac.calls
        );
    }

    /// D5 with #4092: the console person's give-back fails, so their agent is
    /// neither bootstrapped nor kickstarted, and ana is still given back.
    #[tokio::test]
    async fn a_person_whose_give_back_fails_gets_no_agent_start() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        convert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        mac.scripts.insert((501, "put-back"), Script::Exit(4));
        let e = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(e.contains("casey"), "{e}");
        assert_eq!(
            calls_of(&mac, &["put-back", "worker", "bootstrap", "agent"]),
            ["put-back 501", "put-back 502"]
        );
    }

    /// Two people given back: only the console person's agent starts, after
    /// the restart, and only their worker is waited for.
    #[tokio::test]
    async fn revert_starts_only_the_console_persons_agent() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        convert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            calls_of(
                &mac,
                &["put-back", "kickstart", "worker", "bootstrap", "agent"]
            ),
            [
                "put-back 501",
                "put-back 502",
                "kickstart",
                "worker 501: gone",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
    }

    /// #4092 in the undo (lab cell C4): the verify fails after the restart,
    /// so the one-row daemon's worker holds the person's lock. The undo
    /// restarts first, waits for that worker, then bootstraps and kickstarts.
    #[tokio::test]
    async fn an_undo_after_the_restart_starts_the_agent_once_the_worker_is_gone() {
        let mut mac = Fake::new(no_grant_daemon);
        mac.workers.insert(501, Some(2));
        assert!(convert_now(&mut mac).await.is_err());
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "kickstart",
                    "put-back",
                    "status: daemon 2",
                    "worker",
                    "bootstrap",
                    "agent"
                ]
            ),
            [
                "kickstart",
                "put-back 501",
                "kickstart",
                "status: daemon 2",
                "worker 501: runs",
                "worker 501: runs",
                "worker 501: gone",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
        assert!(mac.loaded.contains(&501));
    }

    /// The undo of a conversion that stopped before its restart: no one-row
    /// worker ran, so the agent is bootstrapped at once, with no restart and
    /// no wait, then kickstarted without `-k`.
    #[tokio::test]
    async fn an_undo_before_the_restart_starts_the_agent_at_once() {
        let mut mac = Fake::new(one_row_daemon);
        mac.fail = Some(("save_root", 1));
        assert!(convert_now(&mut mac).await.is_err());
        assert_eq!(
            calls_of(
                &mac,
                &["kickstart", "status", "worker", "bootstrap", "agent"]
            ),
            ["bootstrap 501", "agent kickstart 501"]
        );
    }

    /// Supervision on in the root file the undo put back: the restarted
    /// daemon's own supervisor hands the agent back (its `HandBack`), so the
    /// undo waits for no worker, and still loads the agent after the restart.
    #[tokio::test]
    async fn an_undo_onto_supervision_on_waits_for_no_worker() {
        let mut mac = Fake::new(no_grant_daemon);
        let mut on = mac.root_cfg();
        on.macos_supervise_gui_worker = true;
        mac.root.insert(RootFile::Config, toml_of(&on));
        mac.workers.insert(501, None);
        assert!(convert_now(&mut mac).await.is_err());
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "kickstart",
                    "status: daemon 2",
                    "worker",
                    "bootstrap",
                    "agent"
                ]
            ),
            [
                "kickstart",
                "kickstart",
                "status: daemon 2",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
    }

    /// #4092: a restart that never answers. Neither the undo nor `--revert`
    /// loads the person's agent beside a daemon that may still run the
    /// one-row file, whose moved enrollments the person's file holds again.
    /// Each says so, and the `--revert` whose restart answers starts it.
    #[tokio::test]
    async fn a_restart_that_never_answers_starts_no_agent() {
        let mut mac = Fake::new(one_row_daemon);
        mac.stuck = true;
        assert!(convert_now(&mut mac).await.is_err());
        assert!(
            calls_of(&mac, &["bootstrap", "agent"]).is_empty(),
            "{:?}",
            mac.calls
        );
        let line = "gui/501/com.roomler.agent: not bootstrapped";
        assert!(mac.said().contains(line), "{}", mac.said());
        mac.said.clear();
        assert!(revert_now(&mut mac).await.is_err());
        assert!(
            calls_of(&mac, &["bootstrap", "agent"]).is_empty(),
            "{:?}",
            mac.calls
        );
        assert!(mac.said().contains(line), "{}", mac.said());
        mac.stuck = false;
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            calls_of(&mac, &["bootstrap", "agent"]),
            ["bootstrap 501", "agent kickstart 501"]
        );
    }

    /// AC1: a Mac converted by a release before root's side, whose revert has
    /// only the old copies a person's child reports to go on.
    #[tokio::test]
    async fn revert_plan_counts_legacy_names_alone() {
        let mut mac = Fake::new(one_row_daemon);
        mac.converted_by_an_older_release();
        let r = revert_plan(&mut mac)
            .await
            .unwrap()
            .expect("the old copies alone are a revert");
        assert_eq!(legacy_uids(&r), vec![501]);
    }

    /// AC1: an older revert put root's file back and stopped. The switch
    /// `bootstrap_after_revert` reads comes from root's live file, which holds
    /// the kept bytes, and root's file is not written again.
    #[tokio::test]
    async fn resumed_revert_reads_the_bit_without_a_kept_copy() {
        let mut mac = Fake::new(one_row_daemon);
        mac.converted_by_an_older_release();
        assert!(!mac.root_cfg().macos_supervise_gui_worker);
        let root_before = mac.root_bytes();
        revert_now(&mut mac)
            .await
            .expect("the old copies alone are a revert");
        assert!(
            mac.calls.contains(&"bootstrap 501".to_string()),
            "the console person's agent is bootstrapped: {:?}",
            mac.calls
        );
        assert_eq!(mac.root_bytes(), root_before, "root's file is not written");
    }

    /// T3: an earlier revert put root's file and casey's files back, removed
    /// their record, and stopped.
    #[tokio::test]
    async fn a_revert_resumes_from_records_after_roots_file_is_back() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        let before = mac.files();
        convert_now(&mut mac).await.unwrap();
        let kept = mac.root[&RootFile::Kept].clone();
        mac.root.insert(RootFile::Config, kept);
        mac.homes.insert(501, before.1[&501].clone());
        mac.remove_records_of(501).unwrap();
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            calls_of(&mac, &["put-back", "kickstart", "remove"]),
            [
                "put-back 502",
                "kickstart",
                "remove records 502",
                "remove RootRecord",
                "remove Kept"
            ]
        );
        assert_eq!(mac.files().1, before.1);
    }

    /// T4 (D7): a record goes back only to the account it was taken from.
    #[tokio::test]
    async fn a_record_whose_account_uuid_changed_is_not_given_back() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        convert_now(&mut mac).await.unwrap();
        mac.accounts.get_mut(&502).unwrap().uuid = "UUID-someone-else".to_string();
        // Renamed, the same account: given back.
        mac.accounts.get_mut(&501).unwrap().name = "casey2".to_string();
        let e = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(e.contains("ana"), "{e}");
        assert!(
            mac.said()
                .contains("not the one its files were taken from (ana)")
        );
        assert_eq!(calls_of(&mac, &["put-back"]), ["put-back 501"]);
        let record = |uid| RootFile::Person {
            uid,
            part: Part::Record,
        };
        assert!(mac.root.contains_key(&record(502)) && !mac.root.contains_key(&record(501)));
        assert!(mac.root.contains_key(&RootFile::Kept), "somebody failed");
    }

    /// T5 (D5): one person who fails does not stop the others.
    #[tokio::test]
    async fn one_person_who_fails_does_not_stop_the_revert() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        let before = mac.files();
        convert_now(&mut mac).await.unwrap();
        mac.scripts.insert((501, "put-back"), Script::Exit(4));
        let e = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(e.contains("casey"), "{e}");
        assert_eq!(mac.homes[&502], before.1[&502]);
        assert_eq!(mac.counts.get("kickstart"), Some(&2));
        let record = |uid| RootFile::Person {
            uid,
            part: Part::Record,
        };
        assert!(mac.root.contains_key(&record(501)) && !mac.root.contains_key(&record(502)));
        mac.scripts.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.files(), before);
        assert_eq!(mac.counts.get("kickstart"), Some(&3));
    }

    /// D5 in a revert, as ruled: a person whose own process gives no answer
    /// fails, named; the others go on; their record stays for the next run.
    #[tokio::test]
    async fn a_person_whose_read_gives_no_answer_fails_the_revert() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        let before = mac.files();
        convert_now(&mut mac).await.unwrap();
        let converted = mac.homes[&502].clone();
        mac.scripts.insert((502, "read"), Script::Garbage);
        let e = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(e.contains("ana"), "{e}");
        assert!(
            mac.said()
                .contains("not given back: ana (uid 502): their own process gave no answer"),
            "{}",
            mac.said()
        );
        assert_eq!(mac.homes[&501], before.1[&501]);
        assert_eq!(mac.homes[&502], converted);
        assert!(calls_of(&mac, &["put-back 502"]).is_empty());
        let record = |uid| RootFile::Person {
            uid,
            part: Part::Record,
        };
        assert!(mac.root.contains_key(&record(502)) && !mac.root.contains_key(&record(501)));
        assert!(
            mac.root.contains_key(&RootFile::RootRecord) && mac.root.contains_key(&RootFile::Kept)
        );
        mac.scripts.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.files(), before);
    }

    /// The same with nothing else left (a Mac an older release converted):
    /// nothing changes and nothing restarts, and the command names the
    /// person, never "nothing to revert".
    #[tokio::test]
    async fn a_revert_that_reads_nobody_changes_nothing() {
        let mut mac = Fake::new(one_row_daemon);
        mac.converted_by_an_older_release();
        mac.scripts.insert((501, "read"), Script::Exit(3));
        let before = mac.files();
        let e = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(
            e.contains("casey") && !e.contains("nothing to revert"),
            "{e}"
        );
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote());
        assert_eq!(mac.counts.get("kickstart"), None);
        mac.scripts.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(calls_of(&mac, &["put-back-legacy 501"]).len(), 1);
    }

    /// T6: the deadline stopped ana's `convert` after it changed her files.
    #[tokio::test]
    async fn undo_puts_back_every_person_started() {
        let mut mac = Fake::new(one_row_daemon).with_ana();
        let before = mac.files();
        mac.scripts
            .insert((502, "convert"), Script::StoppedAfterActing);
        assert!(convert_now(&mut mac).await.is_err());
        assert_eq!(
            calls_of(&mac, &["put-back", "bootstrap", "kickstart"]),
            ["put-back 501", "put-back 502", "bootstrap 501"]
        );
        assert_eq!(mac.files(), before);
    }

    /// T9: a stored file that is not its record's is never handed on.
    #[tokio::test]
    async fn a_stored_file_that_does_not_match_fails_its_uid() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        let stored = RootFile::Person {
            uid: 501,
            part: Part::Config,
        };
        mac.root.get_mut(&stored).unwrap().push(b'#');
        let e = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(e.contains("casey"), "{e}");
        assert!(
            mac.said()
                .contains("are not the ones its record.json names")
        );
        assert!(calls_of(&mac, &["put-back"]).is_empty());
        assert!(mac.root.contains_key(&RootFile::Person {
            uid: 501,
            part: Part::Record
        }));
    }

    /// FR-155 P2 — an enrollment's token, WireGuard key and key epoch.
    type Creds = (String, Option<String>, u32);

    fn primary_creds(cfg: &AgentConfig) -> Creds {
        (
            cfg.agent_token.clone(),
            cfg.overlay_wg_secret_key.clone(),
            cfg.overlay_wg_key_epoch,
        )
    }

    fn org_creds(cfg: &AgentConfig, label: &str) -> Option<Creds> {
        cfg.orgs.iter().find(|o| o.label == label).map(|o| {
            (
                o.agent_token.clone(),
                o.overlay_wg_secret_key.clone(),
                o.overlay_wg_key_epoch,
            )
        })
    }

    /// `cfg` with `of`'s credentials, enrollment by enrollment in order: what
    /// is left to compare is every other field.
    fn with_credentials_of(cfg: &AgentConfig, of: &AgentConfig) -> AgentConfig {
        let mut c = cfg.clone();
        c.agent_token = of.agent_token.clone();
        c.overlay_wg_secret_key = of.overlay_wg_secret_key.clone();
        c.overlay_wg_key_epoch = of.overlay_wg_key_epoch;
        for (e, o) in c.orgs.iter_mut().zip(&of.orgs) {
            e.agent_token = o.agent_token.clone();
            e.overlay_wg_secret_key = o.overlay_wg_secret_key.clone();
            e.overlay_wg_key_epoch = o.overlay_wg_key_epoch;
        }
        c
    }

    fn text(cfg: &AgentConfig) -> String {
        toml::to_string(cfg).unwrap()
    }

    /// The person's config as it is in their home now.
    fn person_cfg(mac: &Fake, uid: u32) -> AgentConfig {
        let bytes = &mac.homes[&uid].config.as_ref().expect("a config").0;
        crate::config::parse_text(std::str::from_utf8(bytes).unwrap(), "p").unwrap()
    }

    /// Root's daemon has given the moved `label` new credentials since the
    /// conversion: root's file holds them now. Returns them.
    fn given_new_credentials(mac: &mut Fake, label: &str) -> Creds {
        renew(&mut mac.root, label)
    }

    /// Root's file in `root` with new credentials for its org `label`.
    fn renew(root: &mut BTreeMap<RootFile, Vec<u8>>, label: &str) -> Creds {
        let bytes = &root[&RootFile::Config];
        let mut now = crate::config::parse_text(std::str::from_utf8(bytes).unwrap(), "root")
            .expect("root's file parses");
        let entry = now
            .orgs
            .iter_mut()
            .find(|o| o.label == label)
            .expect("root's file holds the moved org");
        entry.agent_token = format!("{}-g2", entry.agent_token);
        entry.overlay_wg_secret_key = Some(format!("wg-{label}-g2"));
        entry.overlay_wg_key_epoch += 1;
        root.insert(RootFile::Config, toml_of(&now));
        org_creds(&now, label).unwrap()
    }

    /// FR-155 P2, M1: each enrollment of the kept file that root's `[[orgs]]`
    /// holds (the server's host, the tenant and the agent id) takes root's
    /// current token, WireGuard key and epoch; an enrollment root's file does
    /// not hold, and every other field, stay as the kept file has them.
    #[test]
    fn splice_gives_the_restored_half_roots_current_credentials() {
        let mut kept = cfg("t4", "user-4", "user-token-4");
        kept.overlay_wg_secret_key = Some("wg-user".to_string());
        kept.overlay_wg_key_epoch = 2;
        kept.auto_grant_session = false;
        kept.orgs
            .push(org("contoso", "t2", "user-2", "user-token-2"));
        // Root's `third` is another agent id: not this enrollment.
        kept.orgs.push(org("third", "t3", "user-3", "user-token-3"));
        let mut now = root();
        let mut primary = moved_primary(&kept, "roomler-example");
        // The host is what is compared, not how the URL is written.
        primary.server_url = format!("{SERVER}/");
        primary.agent_token = "user-token-4-g2".to_string();
        primary.overlay_wg_secret_key = Some("wg-user-g2".to_string());
        primary.overlay_wg_key_epoch = 3;
        now.orgs.push(primary);
        let mut contoso = moved_org(&kept.orgs[0], "contoso");
        contoso.agent_token = "user-token-2-g2".to_string();
        contoso.overlay_wg_secret_key = Some("wg-contoso-g2".to_string());
        contoso.overlay_wg_key_epoch = 4;
        now.orgs.push(contoso);

        let spliced = splice_current(&kept, &now);

        assert_eq!(
            primary_creds(&spliced),
            (
                "user-token-4-g2".to_string(),
                Some("wg-user-g2".to_string()),
                3
            ),
            "the moved primary carries root's current credentials"
        );
        assert_eq!(
            org_creds(&spliced, "contoso"),
            Some((
                "user-token-2-g2".to_string(),
                Some("wg-contoso-g2".to_string()),
                4
            )),
            "the moved org carries root's current credentials"
        );
        assert_eq!(
            org_creds(&spliced, "third"),
            org_creds(&kept, "third"),
            "an enrollment root's file does not hold keeps its own credentials"
        );
        assert_eq!(
            text(&with_credentials_of(&spliced, &kept)),
            text(&kept),
            "every other field is the kept file's"
        );
        assert_eq!(
            text(&splice_current(&kept, &root())),
            text(&kept),
            "a root file that holds none of them changes nothing"
        );
    }

    /// FR-155 P2, M2: root's daemon gave the moved enrollment new credentials
    /// after the conversion. `--revert` gives the person's half those, and
    /// root keeps the spliced file in `rekeep`'s order, `record.json` last,
    /// before root's kept file goes back.
    #[tokio::test]
    async fn a_revert_gives_each_person_roots_current_credentials() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        let current = given_new_credentials(&mut mac, "contoso");
        mac.calls.clear();
        let result = revert_now(&mut mac).await;
        let person = person_cfg(&mac, 501);
        assert_eq!(
            org_creds(&person, "contoso"),
            Some(current),
            "the person's file holds root's current credentials for the moved org (the \
             revert ended {result:?})"
        );
        assert_eq!(
            text(&with_credentials_of(&person, &casey())),
            text(&casey()),
            "everything else is the person's file as root kept it"
        );
        assert_eq!(
            calls_of(
                &mac,
                &["remove Person", "write Person", "write Config", "put-back"]
            ),
            [
                "remove Person { uid: 501, part: Record }",
                "remove Person { uid: 501, part: Config }",
                "write Person { uid: 501, part: Config }",
                "write Person { uid: 501, part: Record }",
                "write Config",
                "put-back 501"
            ],
            "root keeps the spliced file, record.json last, before root's kept file goes back"
        );
        assert!(result.is_ok(), "{result:?}");
    }

    /// FR-155 P2, M3: a revert that stops after its splice (root's kept file
    /// cannot be written) leaves the spliced file in root's records, and the
    /// revert run again gives the person root's current credentials, though
    /// root's file no longer holds them by then.
    #[tokio::test]
    async fn a_revert_that_stops_after_the_splice_resumes_with_it() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        let current = given_new_credentials(&mut mac, "contoso");
        mac.fail_writes_of = Some(RootFile::Config);
        let first = revert_now(&mut mac).await;
        assert!(first.is_err(), "the first revert stops at root's kept file");
        let stored = RootFile::Person {
            uid: 501,
            part: Part::Config,
        };
        let kept_now = mac
            .root
            .get(&stored)
            .and_then(|b| crate::config::parse_text(std::str::from_utf8(b).ok()?, "k").ok());
        assert_eq!(
            kept_now.as_ref().and_then(|k| org_creds(k, "contoso")),
            Some(current.clone()),
            "root's records hold the spliced file once the revert has stopped"
        );
        mac.fail_writes_of = None;
        mac.calls.clear();
        let again = revert_now(&mut mac).await;
        assert_eq!(
            org_creds(&person_cfg(&mac, 501), "contoso"),
            Some(current),
            "the revert run again gives the person root's current credentials (it ended \
             {again:?})"
        );
        assert!(
            calls_of(&mac, &["write Person"]).is_empty(),
            "what the first run kept already holds them: {:?}",
            mac.calls
        );
        assert!(again.is_ok(), "{again:?}");
    }

    /// FR-155 P2, M4: a Mac an earlier release converted: root's kept file
    /// beside root's, the person's `.pre-one-row` files in their folder, no
    /// records. The person's own process writes root's current credentials
    /// into their `config.toml.pre-one-row` (`refresh-legacy`, handed on
    /// stdin root's current credentials for the moved enrollment of theirs
    /// and for nothing else) before root's kept file goes back, and the
    /// revert gives that file back.
    #[tokio::test]
    async fn a_legacy_revert_refreshes_the_kept_file_before_roots_kept_goes_back() {
        let mut mac = Fake::new(one_row_daemon);
        let kept = mac.root_bytes();
        let mut now = root();
        now.macos_supervise_gui_worker = true;
        now.macos_one_row = true;
        now.orgs.push(moved_org(&casey().orgs[0], "contoso"));
        mac.root.insert(RootFile::Config, toml_of(&now));
        mac.root.insert(RootFile::Kept, kept);
        mac.converted_by_an_older_release();
        let current = given_new_credentials(&mut mac, "contoso");
        mac.calls.clear();
        let result = revert_now(&mut mac).await;
        assert_eq!(
            calls_of(&mac, &["refresh-legacy", "write Config", "put-back-legacy"]),
            ["refresh-legacy 501", "write Config", "put-back-legacy 501"],
            "the person's own process refreshes their kept config before root's kept file \
             goes back (the revert ended {result:?})"
        );
        let fed: Vec<&Vec<u8>> = mac
            .fed
            .iter()
            .filter(|(uid, verb, _)| *uid == 501 && *verb == "refresh-legacy")
            .map(|(_, _, stdin)| stdin)
            .collect();
        let refresh: Option<crate::one_row_home::Refresh> = fed
            .first()
            .and_then(|stdin| serde_json::from_slice(stdin).ok());
        assert_eq!(
            refresh.map(|r| r.enrollments),
            Some(vec![crate::one_row_home::Current {
                server_url: SERVER.to_string(),
                tenant_id: "t2".to_string(),
                agent_id: "user-2".to_string(),
                agent_token: current.0.clone(),
                overlay_wg_secret_key: current.1.clone(),
                overlay_wg_key_epoch: current.2,
            }]),
            "on its stdin: root's current credentials for the moved enrollment of theirs, \
             and for no other enrollment"
        );
        let person = person_cfg(&mac, 501);
        assert_eq!(
            org_creds(&person, "contoso"),
            Some(current),
            "the config given back holds root's current credentials"
        );
        assert_eq!(
            text(&with_credentials_of(&person, &casey())),
            text(&casey()),
            "and is otherwise the config the earlier release kept"
        );
        assert!(result.is_ok(), "{result:?}");
    }

    /// FR-155 P2, M5 (AC10, both ways): with `ROOMLERD_ONE_ROW_SPLICE=0` and
    /// root's current credentials differing from the kept ones, the revert
    /// refuses before anything changes, naming the person, the label and the
    /// remedy. With the switch on, the same Mac reverts with root's current
    /// credentials.
    #[tokio::test]
    async fn the_splice_switch_off_refuses_rather_than_restores_other_credentials() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        let current = given_new_credentials(&mut mac, "contoso");
        mac.splice = false;
        mac.calls.clear();
        let before = mac.files();
        let refused = match revert_now(&mut mac).await {
            Ok(()) => String::new(),
            Err(e) => format!("{e:#}"),
        };
        for want in [
            "casey (uid 501)",
            "`contoso`",
            "without ROOMLERD_ONE_ROW_SPLICE=0",
            "Nothing has changed",
        ] {
            assert!(
                refused.contains(want),
                "the switch off refuses, and says {want:?}: {refused:?}"
            );
        }
        assert_eq!(
            mac.files(),
            before,
            "nothing is written for the person, or for anyone"
        );
        assert!(!mac.wrote(), "{:?}", mac.calls);
        mac.splice = true;
        let on = revert_now(&mut mac).await;
        assert_eq!(
            org_creds(&person_cfg(&mac, 501), "contoso"),
            Some(current),
            "with the switch on the revert gives root's current credentials (it ended {on:?})"
        );
    }

    /// FR-155 P2, M6: the verify fails and the undo runs. The person gets the
    /// splice of root's file as the undo reads it, before root's file goes
    /// back: a conversion gives no enrollment new credentials before it
    /// commits, so that splice is the kept file, byte for byte.
    #[tokio::test]
    async fn the_undo_restores_the_credentials_root_holds() {
        let mut mac = Fake::new(no_grant_daemon);
        let (_, homes_before) = mac.files();
        let read = read_now(&mut mac).await;
        let plan = plan(&read.root, &read.people).unwrap();
        let undone = migrate(&mut mac, &read, false, |_| Ok(())).await;
        assert!(undone.is_err(), "the verify fails, and the undo runs");
        assert_eq!(
            text(&splice_current(&casey(), &plan.root_after)),
            text(&casey()),
            "root's converted file holds the kept credentials of every moved enrollment"
        );
        assert_eq!(
            mac.homes[&501].config, homes_before[&501].config,
            "the person gets that splice: the kept file, byte for byte"
        );
    }

    /// FR-155 P2 — the undo reads root's file before it goes back: where root's
    /// daemon gave a moved org new credentials after the conversion's restart,
    /// the person's config goes back with those, and is otherwise the kept one.
    #[tokio::test]
    async fn an_undo_gives_a_moved_org_the_credentials_root_holds_then() {
        let mut mac = Fake::new(no_grant_daemon);
        mac.renews_at_kick = Some("contoso");
        let read = read_now(&mut mac).await;
        let undone = migrate(&mut mac, &read, false, |_| Ok(())).await;
        assert!(undone.is_err(), "the verify fails, and the undo runs");
        let renewed = mac
            .renewed
            .clone()
            .expect("root's daemon renewed at its restart");
        let person = person_cfg(&mac, 501);
        assert_eq!(org_creds(&person, "contoso"), Some(renewed));
        assert_eq!(
            text(&with_credentials_of(&person, &casey())),
            text(&casey())
        );
        assert!(
            mac.said()
                .contains("casey's config goes back with root's current credentials for `contoso`"),
            "{}",
            mac.said()
        );
    }

    /// FR-155 P2 — the switch off refuses only a revert that would splice:
    /// where root's file holds the kept credentials, the revert goes on.
    #[tokio::test]
    async fn the_splice_switch_off_lets_through_a_revert_that_changes_no_credential() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.splice = false;
        let result = revert_now(&mut mac).await;
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(text(&person_cfg(&mac, 501)), text(&casey()));
    }

    /// FR-155 P2 — the config an earlier release kept that its person's own
    /// process cannot read (root's, 0600) stops the revert before anything
    /// changes, and says what to do; made theirs, the revert goes on.
    #[tokio::test]
    async fn a_kept_config_its_person_cannot_read_stops_the_revert_before_anything_changes() {
        let mut mac = Fake::new(one_row_daemon);
        let kept = mac.root_bytes();
        let mut now = root();
        now.macos_one_row = true;
        now.orgs.push(moved_org(&casey().orgs[0], "contoso"));
        mac.root.insert(RootFile::Config, toml_of(&now));
        mac.root.insert(RootFile::Kept, kept);
        mac.converted_by_an_older_release();
        mac.homes.get_mut(&501).unwrap().legacy_roots = true;
        let before = mac.files();
        mac.calls.clear();
        let refused = revert_now(&mut mac).await.unwrap_err().to_string();
        for want in [
            "casey (uid 501)'s own process cannot read",
            "config.toml.pre-one-row (it may not read it, owner uid 0, mode 600)",
            "Make it a file of casey's that they can read",
            "Nothing has changed",
        ] {
            assert!(refused.contains(want), "{want:?}: {refused}");
        }
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
        mac.homes.get_mut(&501).unwrap().legacy_roots = false;
        let result = revert_now(&mut mac).await;
        assert!(result.is_ok(), "{result:?}");
    }

    /// FR-155 P2 — a `refresh-legacy` that fails stops the revert before
    /// root's kept file goes back, and the revert run again goes on.
    #[tokio::test]
    async fn a_refresh_that_fails_stops_the_revert_before_roots_kept_goes_back() {
        let mut mac = Fake::new(one_row_daemon);
        let kept = mac.root_bytes();
        let mut now = root();
        now.macos_one_row = true;
        now.orgs.push(moved_org(&casey().orgs[0], "contoso"));
        mac.root.insert(RootFile::Config, toml_of(&now));
        mac.root.insert(RootFile::Kept, kept);
        mac.converted_by_an_older_release();
        let current = given_new_credentials(&mut mac, "contoso");
        let root_then = mac.root_bytes();
        mac.scripts.insert((501, "refresh-legacy"), Script::Exit(4));
        let stopped = revert_now(&mut mac).await;
        assert!(stopped.is_err());
        assert_eq!(mac.root_bytes(), root_then, "root's file is as it was");
        assert!(calls_of(&mac, &["write Config", "put-back-legacy"]).is_empty());
        mac.scripts.clear();
        let again = revert_now(&mut mac).await;
        assert_eq!(org_creds(&person_cfg(&mac, 501), "contoso"), Some(current));
        assert!(again.is_ok(), "{again:?}");
    }

    /// FR-155 P2 — root's file that does not parse at the revert stops it
    /// before anything changes: the splice reads root's current credentials
    /// there.
    #[tokio::test]
    async fn a_root_file_that_does_not_parse_stops_the_revert_before_anything_changes() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.root.insert(RootFile::Config, b"orgs = [".to_vec());
        let before = mac.files();
        mac.calls.clear();
        let refused = revert_now(&mut mac).await.unwrap_err().to_string();
        assert!(
            refused.contains("/etc/roomler/config.toml does not parse")
                && refused.contains("Nothing has changed"),
            "{refused}"
        );
        assert_eq!(mac.files(), before);
        assert!(!mac.wrote(), "{:?}", mac.calls);
    }

    /// FR-155 P2 — a person whose own process gives no answer fails the
    /// revert (D5), and root's record of them takes root's current
    /// credentials all the same: the run once they answer gives them those,
    /// though root's file no longer holds them then.
    #[tokio::test]
    async fn a_person_who_gives_no_answer_keeps_roots_current_credentials_for_the_next_run() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        let current = given_new_credentials(&mut mac, "contoso");
        mac.scripts.insert((501, "read"), Script::Exit(1));
        mac.calls.clear();
        let first = revert_now(&mut mac).await;
        assert!(first.is_err(), "casey is not given back");
        assert_eq!(
            calls_of(&mac, &["write Person"]),
            [
                "write Person { uid: 501, part: Config }",
                "write Person { uid: 501, part: Record }"
            ],
            "root keeps casey's config again"
        );
        mac.scripts.clear();
        let again = revert_now(&mut mac).await;
        assert_eq!(org_creds(&person_cfg(&mac, 501), "contoso"), Some(current));
        assert!(again.is_ok(), "{again:?}");
    }

    /// FR-155 P2b — a Mac converted, after which root's daemon gave each
    /// moved org of `labels` new credentials: what `--revert` gives back.
    async fn converted_then_renewed(mac: &mut Fake, labels: &[&str]) -> Vec<Creds> {
        convert_now(mac).await.unwrap();
        labels
            .iter()
            .map(|label| given_new_credentials(mac, label))
            .collect()
    }

    /// FR-155 P2b — M4's Mac: converted by an earlier release, after which
    /// root's daemon gave `contoso` new credentials. Returns them.
    fn converted_earlier_then_renewed(mac: &mut Fake) -> Creds {
        let kept = mac.root_bytes();
        let mut now = root();
        now.macos_supervise_gui_worker = true;
        now.macos_one_row = true;
        now.orgs.push(moved_org(&casey().orgs[0], "contoso"));
        mac.root.insert(RootFile::Config, toml_of(&now));
        mac.root.insert(RootFile::Kept, kept);
        mac.converted_by_an_older_release();
        given_new_credentials(mac, "contoso")
    }

    /// FR-155 P2b — casey's Mac converted and `contoso` given new
    /// credentials, then a revert stopped at its `n`-th effect that may
    /// change something: the Mac as that stop leaves it, the fault cleared,
    /// and the effect the stop fell on.
    async fn stopped_at(n: usize) -> (Fake, String) {
        let mut mac = Fake::new(one_row_daemon);
        converted_then_renewed(&mut mac, &["contoso"]).await;
        mac.fault_at(n, Fault::Stop);
        let first = revert_now(&mut mac).await;
        let at = mac
            .faulted
            .clone()
            .unwrap_or_else(|| panic!("the revert ended before its effect {n} ({first:?})"));
        assert!(
            first.is_err(),
            "stopped at {at}, the revert does not finish"
        );
        mac.clear_fault();
        (mac, at)
    }

    /// FR-155 P2b — a stop, or an error, at each point of `--revert`'s step 2
    /// on a Mac where two people's enrollments moved, and right after it. The
    /// plan read then gives each person's files back and removes no folder of
    /// theirs, and its `--dry-run` changes nothing. The revert run again gives
    /// each person root's current credentials for their moved org and the
    /// rest of their config as root kept it, and leaves the Mac as a revert
    /// that never stopped leaves it.
    #[tokio::test]
    async fn a_revert_stopped_at_any_point_of_its_step_2_is_finished_by_a_run_again() {
        let fresh = || Fake::new(two_moved_daemon).with_dana();
        let labels = ["contoso", "fabrikam"];
        let mut twin = fresh();
        let current = converted_then_renewed(&mut twin, &labels).await;
        revert_now(&mut twin).await.unwrap();
        let unstopped = twin.files();
        for how in [Fault::Stop, Fault::Fail] {
            let mut faulted = Vec::new();
            for n in 1..=32 {
                let mut mac = fresh();
                converted_then_renewed(&mut mac, &labels).await;
                mac.fault_at(n, how);
                let first = revert_now(&mut mac).await;
                let at = mac.faulted.clone().unwrap_or_else(|| {
                    panic!("{how:?}: the revert ended before its effect {n} ({first:?})")
                });
                assert!(
                    first.is_err(),
                    "{how:?} at {at}: the revert does not finish"
                );
                if at.starts_with("put-back") {
                    // Past root's kept file: from there on, P2's cells.
                    break;
                }
                mac.clear_fault();
                let plan = revert_plan(&mut mac)
                    .await
                    .unwrap()
                    .expect("a revert to run");
                let lines = describe_revert(&plan).join("\n");
                mac.calls.clear();
                revert_main(&mut mac, true, |_| Ok(())).await.unwrap();
                let dry_run_wrote = mac.wrote();
                let again = revert_now(&mut mac).await;
                for (uid, label, now, kept) in [
                    (501, labels[0], &current[0], casey()),
                    (503, labels[1], &current[1], dana()),
                ] {
                    let person = person_cfg(&mac, uid);
                    assert_eq!(
                        org_creds(&person, label),
                        Some(now.clone()),
                        "{how:?} at {at}: uid {uid}'s config holds root's current credentials for \
                         `{label}` (the run again ended {again:?})"
                    );
                    assert_eq!(
                        text(&with_credentials_of(&person, &kept)),
                        text(&kept),
                        "{how:?} at {at}: the rest of uid {uid}'s config is as root kept it"
                    );
                }
                assert_eq!(
                    mac.files(),
                    unstopped,
                    "{how:?} at {at}: the Mac is as a revert that never stopped leaves it"
                );
                assert!(again.is_ok(), "{how:?} at {at}: {again:?}");
                for uid in [501, 503] {
                    assert!(
                        !plan.unfinished.contains(&uid),
                        "{how:?} at {at}: the plan removes no folder of uid {uid}: {lines}"
                    );
                }
                for line in [
                    "casey (uid 501): their files go back",
                    "dana (uid 503): their files go back",
                ] {
                    assert!(lines.contains(line), "{how:?} at {at}: {line:?}: {lines}");
                }
                assert!(
                    !dry_run_wrote,
                    "{how:?} at {at}: the --dry-run changes nothing: {:?}",
                    mac.calls
                );
                faulted.push(at);
            }
            assert!(
                faulted.iter().any(|at| at == "write Config"),
                "{how:?}: every effect of step 2 was faulted, then root's kept file: {faulted:?}"
            );
        }
    }

    /// FR-155 P2b — a stop at each point of `--revert`'s step 2, and right
    /// after it, then root's daemon gives the moved org newer credentials,
    /// before root's kept file goes back: the revert run again gives casey
    /// those newer credentials and the rest of their config as root kept it.
    #[tokio::test]
    async fn a_run_again_before_roots_kept_file_goes_back_gives_the_credentials_root_holds_then() {
        let mut faulted = Vec::new();
        for n in 1..=16 {
            let (mut mac, at) = stopped_at(n).await;
            let newer = given_new_credentials(&mut mac, "contoso");
            let again = revert_now(&mut mac).await;
            let person = person_cfg(&mac, 501);
            assert_eq!(
                org_creds(&person, "contoso"),
                Some(newer),
                "stopped at {at}: casey gets the credentials root's file holds at the run again \
                 (it ended {again:?})"
            );
            assert_eq!(
                text(&with_credentials_of(&person, &casey())),
                text(&casey()),
                "stopped at {at}"
            );
            assert!(again.is_ok(), "stopped at {at}: {again:?}");
            let last = at == "write Config";
            faulted.push(at);
            if last {
                break;
            }
        }
        assert!(faulted.iter().any(|at| at == "write Config"), "{faulted:?}");
    }

    /// FR-155 P2b — an error at each point of `--revert`'s step 2, in a first
    /// run, and in a run again after a stop at each point of the first's: the
    /// line names casey, says that root holds their config complete in their
    /// folder, that root's file and the `config.toml` in each person's home
    /// are as they were, and what the revert run again does, and never that
    /// nothing more has changed. On a Mac an earlier release converted, the line of a
    /// `refresh-legacy` that does not take says the same of that file.
    #[tokio::test]
    async fn the_line_of_a_step_2_that_does_not_finish_says_what_is_left() {
        fn says_what_is_left(line: &str, at: &str) {
            for want in [
                "casey's config",
                "root holds it complete in /etc/roomler/one-row/501, in config.toml with its \
                 record.json or in next.json",
                "/etc/roomler/config.toml and the config.toml in each person's home are as they \
                 were",
                "`sudo roomlerd one-row --revert` again puts next.json in place where it is \
                 there, gives each half root's credentials as /etc/roomler/config.toml holds them \
                 then, and goes on",
            ] {
                assert!(
                    line.contains(want),
                    "at {at}, the line says {want:?}: {line}"
                );
            }
            assert!(
                !line.to_lowercase().contains("nothing more has changed"),
                "at {at}: {line}"
            );
        }
        let in_step_2 = |at: &str| at != "write Config" && !at.starts_with("remove records");
        let mut faulted = Vec::new();
        for n in 1..=16 {
            let mut mac = Fake::new(one_row_daemon);
            converted_then_renewed(&mut mac, &["contoso"]).await;
            mac.fault_at(n, Fault::Fail);
            let line = format!("{:#}", revert_now(&mut mac).await.unwrap_err());
            let at = mac.faulted.clone().expect("the error fell on an effect");
            if !in_step_2(&at) {
                break;
            }
            says_what_is_left(&line, &at);
            faulted.push(at);
        }
        assert!(faulted.len() >= 4, "every effect of the keep: {faulted:?}");
        for n in 1..=16 {
            let (_, first) = stopped_at(n).await;
            if !in_step_2(&first) {
                break;
            }
            for m in 1..=16 {
                let (mut mac, _) = stopped_at(n).await;
                mac.fault_at(m, Fault::Fail);
                let line = format!("{:#}", revert_now(&mut mac).await.unwrap_err());
                let at = mac.faulted.clone().expect("the error fell on an effect");
                if !in_step_2(&at) {
                    break;
                }
                says_what_is_left(&line, &format!("{first}, then {at}"));
            }
        }
        for (how, fault) in [
            ("refused before it wrote", Some(Script::Exit(4))),
            ("failed after it wrote", Some(Script::FailedAfterActing)),
            ("not started", None),
        ] {
            let mut mac = Fake::new(one_row_daemon);
            converted_earlier_then_renewed(&mut mac);
            match fault {
                Some(script) => {
                    mac.scripts.insert((501, "refresh-legacy"), script);
                }
                None => mac.fault_at(1, Fault::Fail),
            }
            let line = format!("{:#}", revert_now(&mut mac).await.unwrap_err());
            for want in [
                "casey's config.toml.pre-one-row did not take root's current credentials",
                "their own process writes that file in full or not at all, so it holds the \
                 credentials it held or root's current ones",
                "/etc/roomler/config.toml and the config.toml in each person's home are as they \
                 were",
                "`sudo roomlerd one-row --revert` again gives each half root's credentials as \
                 /etc/roomler/config.toml holds them then, and goes on",
            ] {
                assert!(line.contains(want), "{how}, the line says {want:?}: {line}");
            }
            assert!(
                !line.to_lowercase().contains("nothing more has changed"),
                "{how}: {line}"
            );
        }
    }

    /// FR-155 P2b — a stop at each point of `--revert`'s step 2, then the
    /// revert run again with `ROOMLERD_ONE_ROW_SPLICE=0`. Where root's daemon
    /// gave the moved org newer credentials since, the complete run is refused
    /// before anything changes, naming casey, the label and the remedy, and
    /// with the switch on it gives those credentials. Where it did not, the
    /// run is let through exactly when it would splice nothing, and then gives
    /// casey root's current credentials.
    #[tokio::test]
    async fn the_splice_switch_off_after_a_stop_refuses_a_new_splice_and_lets_through_what_was_kept()
     {
        let mut faulted = Vec::new();
        for n in 1..=16 {
            let (mut mac, at) = stopped_at(n).await;
            let newer = given_new_credentials(&mut mac, "contoso");
            mac.splice = false;
            let before = mac.files();
            mac.calls.clear();
            let refused = match revert_now(&mut mac).await {
                Ok(()) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            for want in [
                "casey (uid 501)",
                "`contoso`",
                "without ROOMLERD_ONE_ROW_SPLICE=0",
                "Nothing has changed",
            ] {
                assert!(
                    refused.contains(want),
                    "stopped at {at}, newer credentials since: the switch off refuses, and says \
                     {want:?}: {refused:?}"
                );
            }
            assert_eq!(mac.files(), before, "stopped at {at}: nothing changes");
            assert!(!mac.wrote(), "stopped at {at}: {:?}", mac.calls);
            mac.splice = true;
            let on = revert_now(&mut mac).await;
            assert_eq!(
                org_creds(&person_cfg(&mac, 501), "contoso"),
                Some(newer),
                "stopped at {at}: with the switch on, the newer credentials (it ended {on:?})"
            );
            assert!(on.is_ok(), "stopped at {at}: {on:?}");

            let (mut mac, _) = stopped_at(n).await;
            let current = org_creds(&mac.root_cfg(), "contoso");
            let plan = revert_plan(&mut mac)
                .await
                .unwrap()
                .expect("a revert to run");
            mac.splice = false;
            let before = mac.files();
            let off = revert_now(&mut mac).await;
            if plan.splices.is_empty() {
                assert_eq!(
                    org_creds(&person_cfg(&mac, 501), "contoso"),
                    current,
                    "stopped at {at}, nothing to splice: the switch off lets the run through, \
                     and casey gets root's current credentials (it ended {off:?})"
                );
                assert!(off.is_ok(), "stopped at {at}: {off:?}");
            } else {
                assert!(
                    off.is_err(),
                    "stopped at {at}: a run that would splice is refused"
                );
                assert_eq!(mac.files(), before, "stopped at {at}: nothing changes");
            }
            let last = at == "write Config";
            faulted.push(at);
            if last {
                break;
            }
        }
        assert!(faulted.iter().any(|at| at == "write Config"), "{faulted:?}");
    }

    /// FR-155 P2b — a Mac an earlier release converted: a stop or an error at
    /// each point of `--revert`'s step 2 (`refresh-legacy`) and right after
    /// it, and a `refresh-legacy` stopped or failing after it wrote. The
    /// person's own process writes their `config.toml.pre-one-row` in full or
    /// not at all, so the revert run again gives casey root's current
    /// credentials and leaves the Mac as a revert that never stopped leaves
    /// it. It pins what P2b rests on for this kind, and holds before P2b's
    /// change too.
    #[tokio::test]
    async fn a_legacy_revert_stopped_at_any_point_of_its_step_2_is_finished_by_a_run_again() {
        let mut twin = Fake::new(one_row_daemon);
        let current = converted_earlier_then_renewed(&mut twin);
        revert_now(&mut twin).await.unwrap();
        let unstopped = twin.files();
        let finished = |mac: &Fake, again: &Result<()>, at: &str| {
            assert_eq!(
                org_creds(&person_cfg(mac, 501), "contoso"),
                Some(current.clone()),
                "{at}: casey gets root's current credentials (the run again ended {again:?})"
            );
            assert_eq!(
                mac.files(),
                unstopped,
                "{at}: the Mac is as a revert that never stopped leaves it"
            );
            assert!(again.is_ok(), "{at}: {again:?}");
        };
        for how in [Fault::Stop, Fault::Fail] {
            for n in 1..=8 {
                let mut mac = Fake::new(one_row_daemon);
                converted_earlier_then_renewed(&mut mac);
                mac.fault_at(n, how);
                let first = revert_now(&mut mac).await;
                let at = mac.faulted.clone().unwrap_or_else(|| {
                    panic!("{how:?}: the revert ended before its effect {n} ({first:?})")
                });
                assert!(
                    first.is_err(),
                    "{how:?} at {at}: the revert does not finish"
                );
                mac.clear_fault();
                let again = revert_now(&mut mac).await;
                finished(&mac, &again, &format!("{how:?} at {at}"));
                if at.starts_with("put-back-legacy") {
                    break;
                }
            }
        }
        for script in [Script::StoppedAfterActing, Script::FailedAfterActing] {
            let mut mac = Fake::new(one_row_daemon);
            converted_earlier_then_renewed(&mut mac);
            mac.scripts.insert((501, "refresh-legacy"), script);
            assert!(revert_now(&mut mac).await.is_err(), "{script:?}");
            mac.scripts.clear();
            let again = revert_now(&mut mac).await;
            finished(&mac, &again, &format!("{script:?}"));
        }
    }

    /// FR-155 P2b — a revert that stopped inside casey's keep left their
    /// `next.json`: the plan says it goes in place first, before root's kept
    /// file goes back, and the run says it put it in place.
    #[tokio::test]
    async fn the_plan_says_the_next_json_it_puts_in_place_first() {
        let next = RootFile::Next { uid: 501 };
        let (mut mac, at) = stopped_at(3).await;
        assert!(
            mac.root.contains_key(&next),
            "stopped at {at}: casey's next.json is there"
        );
        let plan = revert_plan(&mut mac)
            .await
            .unwrap()
            .expect("a revert to run");
        let lines = describe_revert(&plan);
        let first = lines
            .iter()
            .position(|l| {
                l == "casey (uid 501): /etc/roomler/one-row/501/next.json goes in place first, by \
                      root: the config and record.json an earlier --revert wrote there in full \
                      before it stopped"
            })
            .unwrap_or_else(|| panic!("the plan names casey's next.json: {lines:#?}"));
        let kept = lines
            .iter()
            .position(|l| l.ends_with("goes back over /etc/roomler/config.toml"))
            .expect("root's kept file goes back");
        assert!(first < kept, "{lines:#?}");
        mac.said.clear();
        revert_now(&mut mac).await.unwrap();
        assert!(
            mac.said.iter().any(|l| l
                == "put in place: casey's config and record.json from \
                    /etc/roomler/one-row/501/next.json"),
            "{:#?}",
            mac.said
        );
        assert!(!mac.root.contains_key(&next), "{:?}", mac.calls);
    }

    /// FR-155 P2b — a `next.json` that does not parse, is of another format,
    /// names another uid, or does not hold the config its record names, with
    /// casey's `record.json` beside it or not: the revert is refused before
    /// anything changes, its line names the file and says it stays, and root
    /// keeps it. The line asks whether a later release wrote the file only
    /// where this release cannot read it.
    #[tokio::test]
    async fn a_next_json_that_does_not_hold_its_config_refuses_the_revert_and_stays() {
        let next = RootFile::Next { uid: 501 };
        // A stop at effect 2 leaves `record.json` beside it; at 3, not.
        for n in [2, 3] {
            let (mac, at) = stopped_at(n).await;
            let complete: NextRecord = serde_json::from_slice(&mac.root[&next]).unwrap();
            let edited = |edit: &dyn Fn(&mut NextRecord)| {
                let mut k = complete.clone();
                edit(&mut k);
                json(&k).unwrap()
            };
            for (why, bytes) in [
                ("does not parse", b"{\"v\": 1, \"config\": ".to_vec()),
                ("is of another format", edited(&|k| k.v = RECORD_FORMAT + 1)),
                ("names another uid", edited(&|k| k.record.uid = 502)),
                (
                    "does not hold the config its record names",
                    edited(&|k| k.config.push_str("# more\n")),
                ),
            ] {
                let (mut mac, _) = stopped_at(n).await;
                mac.root.insert(next, bytes.clone());
                let before = mac.files();
                mac.calls.clear();
                let line = format!("{:#}", revert_now(&mut mac).await.unwrap_err());
                for want in [
                    format!("/etc/roomler/one-row/501/next.json {why}"),
                    "It may hold uid 501's config in full, so it stays. Nothing has changed"
                        .to_string(),
                ] {
                    assert!(
                        line.contains(&want),
                        "stopped at {at}, {why}: {want:?}: {line}"
                    );
                }
                assert_eq!(
                    line.contains("a later release wrote it?"),
                    matches!(why, "does not parse" | "is of another format"),
                    "stopped at {at}, {why}: a later release is asked about only for a file this \
                     one cannot read: {line}"
                );
                assert_eq!(
                    mac.files(),
                    before,
                    "stopped at {at}, {why}: nothing changes"
                );
                assert!(!mac.wrote(), "stopped at {at}, {why}: {:?}", mac.calls);
                assert_eq!(
                    mac.root.get(&next),
                    Some(&bytes),
                    "stopped at {at}, {why}: it stays"
                );
            }
        }
    }

    /// T19: a `convert` that fails, answers nothing a parent can read, answers
    /// as another account, or never answers: the undo runs. #4097: one that
    /// refused before any change (exit 3) is not put back.
    #[tokio::test]
    async fn a_child_that_fails_during_the_conversion_undoes_it() {
        for script in [
            Script::Exit(3),
            Script::Garbage,
            Script::OtherUid,
            Script::StoppedAfterActing,
        ] {
            let mut mac = Fake::new(one_row_daemon);
            let before = mac.files();
            mac.scripts.insert((501, "convert"), script);
            let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
            assert!(e.contains("the Mac is as it was"), "{script:?}: {e}");
            if script == Script::Exit(3) {
                assert!(
                    e.contains("this Mac changed after the plan was said"),
                    "{e}"
                );
            }
            assert_eq!(mac.files(), before, "{script:?}");
            let put_back: &[&str] = match script {
                Script::Exit(3) => &[],
                _ => &["put-back 501"],
            };
            assert_eq!(calls_of(&mac, &["put-back"]), put_back, "{script:?}");
        }
    }

    /// #4097 — casey's agent in its first five minutes: their file has
    /// `last_run_unhealthy` true, and the bootout's graceful stop saves it as
    /// `stopped` makes it from that (`mark_clean_shutdown`, then `edit`).
    /// Returns the bytes the save leaves.
    fn casey_saves_as_it_stops(mac: &mut Fake, edit: fn(&mut AgentConfig)) -> Vec<u8> {
        let mut running = casey();
        crate::config::mark_run_starting(&mut running);
        let mut stopped = running.clone();
        crate::config::mark_clean_shutdown(&mut stopped);
        edit(&mut stopped);
        let stopped = toml_of(&stopped);
        mac.homes.get_mut(&501).unwrap().config = Some((toml_of(&running), 0o600));
        mac.stop_saves.insert(501, (stopped.clone(), 0o600));
        stopped
    }

    /// #4097 T1: the agent's save as the bootout stops it moves only its own
    /// run state. The conversion goes on from that save through the restart
    /// and the verify, and what root keeps of the person is that save.
    #[tokio::test]
    async fn a_save_of_the_agents_own_run_state_as_it_stops_is_converted_from() {
        let mut mac = Fake::new(one_row_daemon);
        let stopped = casey_saves_as_it_stops(&mut mac, |_| {});
        convert_now(&mut mac).await.unwrap();
        let stored = |part| mac.root[&RootFile::Person { uid: 501, part }].clone();
        assert_eq!(stored(Part::Config), stopped, "root keeps the agent's save");
        let record: PersonRecord = serde_json::from_slice(&stored(Part::Record)).unwrap();
        assert!(record.config.matches(Some(&stopped[..])), "{record:?}");
        assert_eq!(record.config.mode, Some(0o600));
        let home = &mac.homes[&501];
        let person_now = crate::config::parse_text(
            std::str::from_utf8(&home.config.as_ref().unwrap().0).unwrap(),
            "p",
        )
        .unwrap();
        assert!(!person_now.has_primary_enrollment() && person_now.orgs.is_empty());
        assert!(!person_now.last_run_unhealthy, "converted from the save");
        assert!(home.plist.is_none());
        let said = mac.said();
        assert!(
            said.contains("casey's daemon saved") && said.contains("last_run_unhealthy"),
            "{said}"
        );
    }

    /// #4097 T3: the save as the agent stops moves another key too. It stops
    /// before root's file is written, writes nothing back to the person, whose
    /// file stays as their agent saved it, and starts their agent again.
    #[tokio::test]
    async fn a_save_that_moves_another_key_stops_it_before_roots_file() {
        type Edit = fn(&mut AgentConfig);
        let edits: [(&str, Edit); 2] = [
            ("name", |c| c.machine_name = "Renamed".to_string()),
            ("orgs", |c| {
                c.orgs[0].agent_token = "user-token-9".to_string()
            }),
        ];
        for (what, edit) in edits {
            let mut mac = Fake::new(one_row_daemon);
            let root_before = mac.root_bytes();
            let stopped = casey_saves_as_it_stops(&mut mac, edit);
            let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
            assert!(
                e.contains("this Mac changed after the plan was said"),
                "{what}: {e}"
            );
            assert_eq!(
                mac.counts.get("save_root"),
                None,
                "{what}: root's file is never written"
            );
            assert_eq!(mac.root_bytes(), root_before, "{what}");
            assert!(
                calls_of(&mac, &["put-back", "convert"]).is_empty(),
                "{what}: {:?}",
                mac.calls
            );
            assert_eq!(
                mac.homes[&501].config,
                Some((stopped, 0o600)),
                "{what}: as the agent saved it"
            );
            assert!(
                mac.loaded.contains(&501),
                "{what}: its agent is started again"
            );
            assert!(
                !mac.root
                    .keys()
                    .any(|f| matches!(f, RootFile::Person { .. })),
                "{what}"
            );
        }
    }

    /// #4097 T2: T1, and the verify fails. The undo puts back the agent's own
    /// save byte for byte, `last_run_unhealthy` false included.
    #[tokio::test]
    async fn an_undo_puts_back_the_agents_own_save() {
        let mut mac = Fake::new(no_grant_daemon);
        let root_before = mac.root_bytes();
        let stopped = casey_saves_as_it_stops(&mut mac, |_| {});
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("no Screen Recording grant"), "{e}");
        assert!(e.contains("the Mac is as it was"), "{e}");
        let home = &mac.homes[&501];
        assert_eq!(
            home.config,
            Some((stopped, 0o600)),
            "the save, byte for byte"
        );
        assert_eq!(home.plist, Some((b"<plist/>".to_vec(), 0o644)));
        assert_eq!(mac.root_bytes(), root_before);
        assert!(mac.loaded.contains(&501));
        assert!(
            !mac.root
                .keys()
                .any(|f| matches!(f, RootFile::Person { .. }))
        );
    }

    /// #4097 T4: a `convert` its own process refuses with exit 3 (ana wrote
    /// her file after Read) or exit 4, which it raises only before its first
    /// change. Nothing goes back to her, and her files stay as they are; casey,
    /// converted before her, is put back.
    #[tokio::test]
    async fn a_person_whose_process_refused_before_any_change_gets_no_put_back() {
        for (code, script) in [(3, None), (4, Some(Script::Exit(4)))] {
            let mut mac = Fake::new(one_row_daemon).with_ana();
            let (root_before, homes_before) = mac.files();
            let read = read_now(&mut mac).await;
            let hers = (b"machine_name = \"ana's own\"\n".to_vec(), 0o600);
            mac.homes.get_mut(&502).unwrap().config = Some(hers.clone());
            if let Some(script) = script {
                mac.scripts.insert((502, "convert"), script);
            }
            let e = format!(
                "{:#}",
                migrate(&mut mac, &read, false, |_| Ok(()))
                    .await
                    .unwrap_err()
            );
            assert!(e.contains("ana's files"), "{code}: {e}");
            assert!(e.contains("the Mac is as it was"), "{code}: {e}");
            assert_eq!(calls_of(&mac, &["put-back"]), ["put-back 501"], "{code}");
            assert_eq!(mac.homes[&502].config, Some(hers), "{code}: as she left it");
            assert_eq!(mac.homes[&502].plist, homes_before[&502].plist, "{code}");
            assert_eq!(
                mac.homes[&501], homes_before[&501],
                "{code}: casey is put back"
            );
            assert_eq!(mac.root_bytes(), root_before[&RootFile::Config], "{code}");
            assert!(
                mac.said().contains(&format!(
                    "not put back: ana's files, which their own process left as they were \
                     (exit {code})"
                )),
                "{code}: {}",
                mac.said()
            );
        }
    }

    /// #4097 T5: a `convert` that may have changed something before it ended
    /// is put back, as before: one the deadline stopped, one that exited 1
    /// after it acted, and one that could not be started.
    #[tokio::test]
    async fn a_convert_that_may_have_changed_something_is_put_back() {
        for script in [
            Script::StoppedAfterActing,
            Script::FailedAfterActing,
            Script::NotRun,
        ] {
            let mut mac = Fake::new(one_row_daemon);
            let before = mac.files();
            mac.scripts.insert((501, "convert"), script);
            let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
            assert!(e.contains("the Mac is as it was"), "{script:?}: {e}");
            assert_eq!(
                calls_of(&mac, &["put-back"]),
                ["put-back 501"],
                "{script:?}"
            );
            assert_eq!(mac.files(), before, "{script:?}");
            assert!(mac.loaded.contains(&501), "{script:?}");
        }
    }

    /// #4097 T6: root's file does not go back in the undo after the
    /// conversion's restart, which comes only once every `convert` answered:
    /// the Mac stays converted, one row. Nobody's files are put back, nothing
    /// restarts again, no agent is bootstrapped or kickstarted, every record
    /// stays, and the command names `--revert`, which then finishes: root's
    /// file back, the person back, the restart, then the console person's
    /// agent.
    #[tokio::test]
    async fn an_undo_whose_root_file_did_not_go_back_starts_no_agent() {
        let mut mac = Fake::new(no_grant_daemon);
        let before = mac.files();
        // Root's copy, `root.json`, casey's config, plist and `record.json`,
        // then `after.json`: the undo's write of root's file is the seventh.
        mac.fail = Some(("write_root", 7));
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("could not be put back"), "{e}");
        assert!(
            calls_of(&mac, &["put-back"]).is_empty(),
            "nobody's files are put back: {:?}",
            mac.calls
        );
        assert_eq!(
            calls_of(&mac, &["kickstart"]),
            ["kickstart"],
            "the conversion's restart alone"
        );
        assert!(
            calls_of(&mac, &["bootstrap", "agent kickstart"]).is_empty(),
            "{:?}",
            mac.calls
        );
        assert!(!mac.loaded.contains(&501));
        assert!(
            mac.root_cfg().macos_one_row,
            "root's file is the converted one"
        );
        let after: AfterRecord = serde_json::from_slice(
            &mac.root[&RootFile::Person {
                uid: 501,
                part: Part::After,
            }],
        )
        .unwrap();
        let home = &mac.homes[&501];
        assert_eq!(
            after.config_sha256,
            Some(sha256_hex(&home.config.as_ref().unwrap().0)),
            "casey's config is as `convert` left it"
        );
        assert!(home.plist.is_none(), "and their plist stays removed");
        for file in [RootFile::Kept, RootFile::RootRecord]
            .into_iter()
            .chain(Part::ALL.map(|part| RootFile::Person { uid: 501, part }))
        {
            assert!(mac.root.contains_key(&file), "{file:?} stays");
        }
        let said = mac.said();
        assert!(
            said.contains(
                "/etc/roomler/config.toml did not go back after the restart, so the Mac stays \
                 converted (one row): nobody's files are put back, no LaunchAgent starts, and \
                 every record stays in /etc/roomler/one-row; `sudo roomlerd one-row --revert` \
                 finishes the job"
            ),
            "{said}"
        );
        assert!(!said.contains("not bootstrapped"), "{said}");
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.files(), before);
        assert!(mac.loaded.contains(&501));
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "write Config",
                    "put-back",
                    "kickstart",
                    "bootstrap",
                    "agent kickstart"
                ]
            ),
            [
                "write Config",
                "put-back 501",
                "kickstart",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
    }

    /// #4097 T8: root's file does not go back in the undo, and the conversion
    /// had not restarted: a `convert` failed, perhaps after it changed
    /// something, so a person may be half converted. Their files are put back,
    /// nothing restarts, no agent is bootstrapped or kickstarted, every record
    /// stays, and the command says what the daemon's next start reads. Then
    /// `--revert` finishes: root's file back, the person back, the restart,
    /// then the console person's agent.
    #[tokio::test]
    async fn an_undo_before_the_restart_whose_root_file_did_not_go_back_puts_the_people_back() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        mac.scripts
            .insert((501, "convert"), Script::FailedAfterActing);
        // Root's copy, `root.json`, casey's config, plist and `record.json`;
        // their `convert` fails, so no `after.json`: the undo's write of
        // root's file is the sixth.
        mac.fail = Some(("write_root", 6));
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("could not be put back"), "{e}");
        assert_eq!(calls_of(&mac, &["put-back"]), ["put-back 501"]);
        assert!(
            calls_of(&mac, &["kickstart", "bootstrap", "agent kickstart"]).is_empty(),
            "{:?}",
            mac.calls
        );
        assert!(!mac.loaded.contains(&501));
        assert!(
            mac.root_cfg().macos_one_row,
            "root's file is the converted one"
        );
        assert_eq!(mac.homes[&501], before.1[&501], "casey's files are back");
        for file in [RootFile::Kept, RootFile::RootRecord].into_iter().chain(
            [Part::Config, Part::Plist, Part::Record]
                .map(|part| RootFile::Person { uid: 501, part }),
        ) {
            assert!(mac.root.contains_key(&file), "{file:?} stays");
        }
        let said = mac.said();
        for want in [
            "gui/501/com.roomler.agent: not bootstrapped, as /etc/roomler/config.toml did not go \
             back",
            "/etc/roomler/config.toml did not go back, so no LaunchAgent starts and every record \
             stays in /etc/roomler/one-row. At the daemon's next start (a reboot or an update) it \
             reads /etc/roomler/config.toml as it is now, which may still be the converted one, so \
             run `--revert` before then: `sudo roomlerd one-row --revert` finishes the job",
        ] {
            assert!(said.contains(want), "{want:?} in {said}");
        }
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.files(), before);
        assert!(mac.loaded.contains(&501));
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "write Config",
                    "put-back",
                    "kickstart",
                    "bootstrap",
                    "agent kickstart"
                ]
            ),
            [
                "write Config",
                "put-back 501",
                "kickstart",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
    }

    /// #4097 T7: a stop inside a keep-again, before its config copy is
    /// written: the uid's folder has no `record.json`, so `--revert` reads it
    /// as an unfinished Keep and removes it, and the person's files are as
    /// their agent's save left them. Through `apply`, the undo writes nothing
    /// back to them and starts their agent again.
    #[tokio::test]
    async fn a_keep_again_that_stops_part_way_is_an_unfinished_keep() {
        // Root's copy, `root.json`, casey's config, plist and `record.json`:
        // the copy of the agent's save is the sixth write.
        let mut mac = Fake::new(one_row_daemon);
        let root_before = mac.root_bytes();
        let stopped = casey_saves_as_it_stops(&mut mac, |_| {});
        mac.fail = Some(("write_root", 6));
        let read = read_now(&mut mac).await;
        let plan = plan(&read.root, &read.people).unwrap();
        // A stop there, as a power loss leaves it: `steps` alone, no undo.
        let mut done = Done::default();
        let e = format!(
            "{:#}",
            steps(&mut mac, &read, &plan, &mut done).await.unwrap_err()
        );
        assert!(e.contains("keeping casey's files again"), "{e}");
        let kept: Vec<Part> = mac
            .root
            .keys()
            .filter_map(|f| match f {
                RootFile::Person { uid: 501, part } => Some(*part),
                _ => None,
            })
            .collect();
        assert_eq!(kept, [Part::Plist], "no record.json, and no config copy");
        let home = mac.homes[&501].clone();
        assert_eq!(
            home.config,
            Some((stopped.clone(), 0o600)),
            "the agent's save"
        );
        assert!(home.plist.is_some());
        let r = revert_plan(&mut mac).await.unwrap().unwrap();
        assert_eq!(r.unfinished, [501]);
        revert(&mut mac, &r).await.unwrap();
        assert!(
            mac.said()
                .contains("removed: /etc/roomler/one-row/501, a keep that never finished"),
            "{}",
            mac.said()
        );
        assert_eq!(mac.root.keys().collect::<Vec<_>>(), [&RootFile::Config]);
        assert_eq!(mac.root_bytes(), root_before);
        assert_eq!(mac.homes[&501], home, "nothing of theirs was written");

        let mut mac = Fake::new(one_row_daemon);
        let stopped = casey_saves_as_it_stops(&mut mac, |_| {});
        mac.fail = Some(("write_root", 6));
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("the Mac is as it was"), "{e}");
        assert!(calls_of(&mac, &["put-back"]).is_empty(), "{:?}", mac.calls);
        assert_eq!(mac.homes[&501].config, Some((stopped, 0o600)));
        assert!(mac.loaded.contains(&501), "its agent is started again");
        assert_eq!(mac.root.keys().collect::<Vec<_>>(), [&RootFile::Config]);
    }

    /// #4122 — T7's stop: a power loss inside casey's keep again, after their
    /// agent was booted out (`steps` alone, no undo). Returns their files as
    /// their agent's save left them; the calls and lines so far are forgotten.
    async fn stopped_inside_the_keep_again(mac: &mut Fake) -> FakeHome {
        let stopped = casey_saves_as_it_stops(mac, |_| {});
        mac.fail = Some(("write_root", 6));
        let read = read_now(mac).await;
        let plan = plan(&read.root, &read.people).unwrap();
        let mut done = Done::default();
        let e = format!(
            "{:#}",
            steps(mac, &read, &plan, &mut done).await.unwrap_err()
        );
        assert!(e.contains("keeping casey's files again"), "{e}");
        assert!(!mac.loaded.contains(&501), "their agent was booted out");
        let home = mac.homes[&501].clone();
        assert_eq!(home.config, Some((stopped, 0o600)), "the agent's save");
        assert!(home.plist.is_some());
        mac.fail = None;
        mac.calls.clear();
        mac.said.clear();
        home
    }

    /// #4122 — a stop inside casey's first keep, at its `record.json`, before
    /// any bootout: their folder is unfinished and their agent still loaded.
    async fn stopped_before_the_bootout(mac: &mut Fake) -> FakeHome {
        // Root's copy, `root.json`, casey's config and plist: `record.json`
        // is the fifth write.
        mac.fail = Some(("write_root", 5));
        let read = read_now(mac).await;
        let plan = plan(&read.root, &read.people).unwrap();
        let mut done = Done::default();
        let e = format!(
            "{:#}",
            steps(mac, &read, &plan, &mut done).await.unwrap_err()
        );
        assert!(
            e.contains("keeping casey's files") && !e.contains("again"),
            "{e}"
        );
        assert!(calls_of(mac, &["bootout"]).is_empty(), "{:?}", mac.calls);
        assert!(mac.loaded.contains(&501), "never booted out");
        mac.fail = None;
        mac.calls.clear();
        mac.said.clear();
        mac.homes[&501].clone()
    }

    /// #4122 T1: a stop inside the keep again, after the bootout, then
    /// `--revert`. The folder goes, casey's files stay as their agent's save
    /// left them, and their LaunchAgent is bootstrapped and kickstarted once
    /// the restart has answered, as a person's given back is.
    #[tokio::test]
    async fn a_revert_after_a_stop_inside_the_keep_again_starts_the_booted_out_agent() {
        let mut mac = Fake::new(one_row_daemon);
        let root_before = mac.root_bytes();
        let home = stopped_inside_the_keep_again(&mut mac).await;
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.root.keys().collect::<Vec<_>>(), [&RootFile::Config]);
        assert_eq!(mac.root_bytes(), root_before);
        assert_eq!(mac.homes[&501], home, "nothing of theirs was written");
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "remove records",
                    "write Config",
                    "kickstart",
                    "status: daemon 1",
                    "worker",
                    "bootstrap",
                    "agent"
                ]
            ),
            [
                "remove records 501",
                "write Config",
                "kickstart",
                "status: daemon 1",
                "worker 501: gone",
                "bootstrap 501",
                "agent kickstart 501"
            ]
        );
        assert!(mac.loaded.contains(&501));
    }

    /// #4122 T2: a keep that stopped before the bootout, then `--revert`. The
    /// folder goes, and the job, still loaded, is not bootstrapped again.
    #[tokio::test]
    async fn a_revert_after_a_stop_before_the_bootout_leaves_the_loaded_agent_alone() {
        let mut mac = Fake::new(one_row_daemon);
        let root_before = mac.root_bytes();
        let home = stopped_before_the_bootout(&mut mac).await;
        revert_now(&mut mac).await.unwrap();
        assert!(
            mac.said()
                .contains("removed: /etc/roomler/one-row/501, a keep that never finished"),
            "{}",
            mac.said()
        );
        assert_eq!(mac.root.keys().collect::<Vec<_>>(), [&RootFile::Config]);
        assert_eq!(mac.root_bytes(), root_before);
        assert_eq!(mac.homes[&501], home);
        assert!(
            calls_of(&mac, &["worker", "bootstrap", "agent"]).is_empty(),
            "{:?}",
            mac.calls
        );
        assert!(mac.loaded.contains(&501));
    }

    /// #4122 T3: the plan names that bootstrap for T1's stop and not for
    /// T2's, in the words a person given back gets, and the two plans'
    /// digests differ, so a yes to one is no yes to the other.
    #[tokio::test]
    async fn the_revert_plan_names_the_agent_a_keep_again_booted_out() {
        let mut t1 = Fake::new(one_row_daemon);
        stopped_inside_the_keep_again(&mut t1).await;
        let r1 = revert_plan(&mut t1).await.unwrap().unwrap();
        let mut t2 = Fake::new(one_row_daemon);
        stopped_before_the_bootout(&mut t2).await;
        let r2 = revert_plan(&mut t2).await.unwrap().unwrap();
        assert_eq!(r1.unfinished, [501]);
        assert_eq!(r2.unfinished, [501]);
        let words = |r: &Revert| describe_revert(r).join("\n");
        let named = "/etc/roomler/one-row/501 is removed: a keep of casey's files that never \
                     finished, and their LaunchAgent is bootstrapped after the restart, once the \
                     one-row screen worker that runs as them has stopped";
        assert!(words(&r1).lines().any(|l| l == named), "{}", words(&r1));
        let plain = "/etc/roomler/one-row/501 is removed: a keep that never finished";
        assert!(words(&r2).lines().any(|l| l == plain), "{}", words(&r2));
        assert!(!words(&r2).contains("LaunchAgent"), "{}", words(&r2));
        let again = revert_plan(&mut t1).await.unwrap().unwrap();
        assert_eq!(revert_digest(&r1), revert_digest(&again));
        assert_ne!(revert_digest(&r1), revert_digest(&r2));
    }

    /// #4122 — after T1's stop, the cells where the rule names nobody and
    /// the revert loads no agent: supervision on in root's file before the
    /// conversion, another person or nobody at the console, and no plist in
    /// casey's home.
    #[tokio::test]
    async fn a_revert_after_a_keep_again_loads_no_agent_the_rule_does_not_name() {
        type Edit = fn(&mut Fake);
        let cells: [(&str, Edit, Edit); 4] = [
            (
                "supervision on",
                |mac| {
                    let mut on = mac.root_cfg();
                    on.macos_supervise_gui_worker = true;
                    mac.root.insert(RootFile::Config, toml_of(&on));
                },
                |_| {},
            ),
            (
                "another person at the console",
                |_| {},
                |mac| {
                    mac.accounts.insert(502, account(502, "ana"));
                    mac.console = Some(502);
                },
            ),
            ("nobody at the console", |_| {}, |mac| mac.console = None),
            (
                "no plist in their home",
                |_| {},
                |mac| {
                    mac.homes.get_mut(&501).unwrap().plist = None;
                },
            ),
        ];
        for (cell, before, after) in cells {
            let mut mac = Fake::new(one_row_daemon);
            before(&mut mac);
            stopped_inside_the_keep_again(&mut mac).await;
            after(&mut mac);
            let r = revert_plan(&mut mac).await.unwrap().unwrap();
            assert_eq!(r.unfinished, [501], "{cell}");
            let words = describe_revert(&r).join("\n");
            assert!(!words.contains("LaunchAgent"), "{cell}: {words}");
            revert(&mut mac, &r).await.unwrap();
            assert!(
                calls_of(&mac, &["worker", "bootstrap", "agent"]).is_empty(),
                "{cell}: {:?}",
                mac.calls
            );
            assert!(!mac.loaded.contains(&501), "{cell}");
        }
    }

    /// #4122 — a restart that does not answer: the agent T1's stop booted out
    /// is not bootstrapped, as a person's given back is not, and the revert
    /// says so in the same line.
    #[tokio::test]
    async fn a_revert_whose_restart_never_answers_names_the_agent_a_keep_again_booted_out() {
        let mut mac = Fake::new(one_row_daemon);
        stopped_inside_the_keep_again(&mut mac).await;
        mac.stuck = true;
        assert!(revert_now(&mut mac).await.is_err());
        assert!(
            calls_of(&mac, &["worker", "bootstrap", "agent"]).is_empty(),
            "{:?}",
            mac.calls
        );
        let line = "gui/501/com.roomler.agent: not bootstrapped, as the daemon did not restart \
                    onto the files put back; launchd loads it at the next login";
        assert!(mac.said().contains(line), "{}", mac.said());
    }

    /// #4122 — a bootstrap that fails is said in the line a person given back
    /// gets, and the revert goes on.
    #[tokio::test]
    async fn a_failed_bootstrap_of_the_agent_a_keep_again_booted_out_is_said() {
        let mut mac = Fake::new(one_row_daemon);
        stopped_inside_the_keep_again(&mut mac).await;
        mac.fail = Some(("bootstrap", 1));
        revert_now(&mut mac).await.unwrap();
        let line = "gui/501/com.roomler.agent did not start (bootstrap #1 failed (the test said \
                    so)); launchd loads it at the next login";
        assert!(mac.said().contains(line), "{}", mac.said());
        assert!(calls_of(&mac, &["agent"]).is_empty(), "{:?}", mac.calls);
        assert_eq!(mac.root.keys().collect::<Vec<_>>(), [&RootFile::Config]);
    }

    /// #4227 — the line `start_agent` says of casey's job when it finds it
    /// loaded.
    const ALREADY_LOADED_501: &str =
        "gui/501/com.roomler.agent: already loaded, so it is not bootstrapped again";

    /// #4122, #4227 R4 — the job is loaded between the plan and the bootstrap
    /// (casey logged in again meanwhile): read again right before, it is not
    /// bootstrapped again, one line says so, and it is kickstarted without
    /// `-k` once the worker is gone.
    #[tokio::test]
    async fn an_agent_loaded_after_the_revert_plan_is_kickstarted_not_bootstrapped() {
        let mut mac = Fake::new(one_row_daemon);
        stopped_inside_the_keep_again(&mut mac).await;
        let r = revert_plan(&mut mac).await.unwrap().unwrap();
        mac.loaded.insert(501);
        revert(&mut mac, &r).await.unwrap();
        assert_eq!(
            calls_of(&mac, &["worker", "bootstrap", "agent"]),
            ["worker 501: gone", "agent kickstart 501"]
        );
        let said = mac.said();
        assert!(said.contains(ALREADY_LOADED_501), "{said}");
        assert!(
            said.contains("kickstarted: gui/501/com.roomler.agent"),
            "{said}"
        );
        assert!(!said.contains("did not start"), "{said}");
        assert!(mac.loaded.contains(&501));
    }

    /// #4227 — a stop after casey's Keep has finished (their `record.json`
    /// written) and before the bootout: their record whole, their job still
    /// loaded. The bootout's first call fails before it changes anything,
    /// which leaves the Mac as a stop there does (`steps` alone, no undo).
    async fn stopped_after_the_keep(mac: &mut Fake) {
        mac.fail = Some(("bootout", 1));
        let read = read_now(mac).await;
        let plan = plan(&read.root, &read.people).unwrap();
        let mut done = Done::default();
        let e = format!(
            "{:#}",
            steps(mac, &read, &plan, &mut done).await.unwrap_err()
        );
        assert!(e.contains("booting out casey's LaunchAgent"), "{e}");
        let record = RootFile::Person {
            uid: 501,
            part: Part::Record,
        };
        assert!(mac.root.contains_key(&record), "their Keep finished");
        assert!(mac.loaded.contains(&501), "never booted out");
        mac.fail = None;
        mac.calls.clear();
        mac.said.clear();
    }

    /// #4227 R1 — after that stop, `--revert` gives casey back and does not
    /// bootstrap their job again, which launchd refuses: one line says so,
    /// and the kickstart without `-k` follows once the restart has answered
    /// and the worker is gone. Before, the bootstrap failed and the revert's
    /// last word was that the agent did not start, while it ran.
    #[tokio::test]
    async fn a_person_given_back_whose_agent_is_still_loaded_is_not_bootstrapped_again() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        stopped_after_the_keep(&mut mac).await;
        revert_now(&mut mac).await.unwrap();
        assert_eq!(
            mac.files(),
            before,
            "the files as they were, root's records gone"
        );
        assert_eq!(
            calls_of(
                &mac,
                &[
                    "write Config",
                    "put-back",
                    "kickstart",
                    "status: daemon 1",
                    "worker",
                    "bootstrap",
                    "agent"
                ]
            ),
            [
                "write Config",
                "put-back 501",
                "kickstart",
                "status: daemon 1",
                "worker 501: gone",
                "agent kickstart 501"
            ]
        );
        let said = mac.said();
        assert!(said.contains(ALREADY_LOADED_501), "{said}");
        assert!(
            said.contains("kickstarted: gui/501/com.roomler.agent"),
            "{said}"
        );
        assert!(!said.contains("did not start"), "{said}");
        assert!(mac.loaded.contains(&501));
    }

    /// #4227 R2 — the plan says it: R1's plan does not say "bootstrapped"
    /// for casey, but that their LaunchAgent, already loaded, is started if
    /// it is not running. The same Mac with the job not loaded is another
    /// plan, with another digest.
    #[tokio::test]
    async fn the_revert_plan_says_a_loaded_agent_is_started_not_bootstrapped() {
        let mut mac = Fake::new(one_row_daemon);
        stopped_after_the_keep(&mut mac).await;
        let loaded = revert_plan(&mut mac).await.unwrap().unwrap();
        let words = describe_revert(&loaded).join("\n");
        let line = "casey (uid 501): their files go back from what root keeps in \
                    /etc/roomler/one-row/501, by their own process, and their LaunchAgent, \
                    already loaded, is started after the restart if it is not running, once \
                    the one-row screen worker that runs as them has stopped";
        assert!(words.lines().any(|l| l == line), "{words}");
        assert!(!words.contains("bootstrapped"), "{words}");
        mac.loaded.remove(&501);
        let not_loaded = revert_plan(&mut mac).await.unwrap().unwrap();
        let words = describe_revert(&not_loaded).join("\n");
        assert!(
            words.contains("and their LaunchAgent is bootstrapped after the restart"),
            "{words}"
        );
        assert_ne!(revert_digest(&loaded), revert_digest(&not_loaded));
    }

    /// #4227 R3 — the undo: casey logs in again after the run booted their
    /// agent out, and launchd loads it from the plist in their home before
    /// the undo starts it. It is not bootstrapped again: the line, then the
    /// kickstart without `-k`. Before the conversion's restart (root's file
    /// fails, and the login comes as the undo writes root's file back) at
    /// once; after it (the verify fails, and the login comes with the undo's
    /// restart, once casey's plist is back) once the worker is gone.
    #[tokio::test]
    async fn an_undo_never_bootstraps_an_agent_loaded_again() {
        type Cell = (
            &'static str,
            fn(u32) -> NodeStatus,
            Option<(&'static str, usize)>,
            (&'static str, usize, u32),
            &'static [&'static str],
        );
        let cells: [Cell; 2] = [
            (
                "before the restart",
                one_row_daemon,
                Some(("save_root", 1)),
                ("write_root", 6, 501),
                &["bootout 501", "agent kickstart 501"],
            ),
            (
                "after the restart",
                no_grant_daemon,
                None,
                ("kickstart", 2, 501),
                &[
                    "bootout 501",
                    "kickstart",
                    "put-back 501",
                    "kickstart",
                    "status: daemon 2",
                    "worker 501: gone",
                    "agent kickstart 501",
                ],
            ),
        ];
        for (cell, daemon, fail, login, want) in cells {
            let mut mac = Fake::new(daemon);
            let before = mac.files();
            mac.fail = fail;
            mac.login_at = Some(login);
            let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
            assert!(e.contains("the Mac is as it was"), "{cell}: {e}");
            assert_eq!(mac.files(), before, "{cell}");
            assert_eq!(
                calls_of(
                    &mac,
                    &[
                        "bootout",
                        "put-back",
                        "kickstart",
                        "status: daemon 2",
                        "worker",
                        "bootstrap",
                        "agent"
                    ]
                ),
                want,
                "{cell}"
            );
            let said = mac.said();
            assert!(said.contains(ALREADY_LOADED_501), "{cell}: {said}");
            assert!(
                said.contains("kickstarted: gui/501/com.roomler.agent"),
                "{cell}: {said}"
            );
            assert!(mac.loaded.contains(&501), "{cell}");
        }
    }

    /// #4287 — the two lines `--revert` and the undo say of casey's job when
    /// the restart onto the files put back does not answer: not loaded, it
    /// loads at the next login, as before; loaded, it was not started here,
    /// and `kickstart` starts it if its agent is not running.
    const NOT_BOOTSTRAPPED_501: &str = "gui/501/com.roomler.agent: not bootstrapped, as the \
                                        daemon did not restart onto the files put back; launchd \
                                        loads it at the next login";
    const LOADED_NOT_STARTED_501: &str = "gui/501/com.roomler.agent: already loaded, and not \
                                          started here, as the daemon did not restart onto the \
                                          files put back; if roomlerd is not running, `sudo \
                                          launchctl kickstart gui/501/com.roomler.agent` starts it";

    /// #4287 — a `--revert` whose restart does not answer starts no agent, and
    /// reads casey's job as it says the line. Not loaded (a conversion, then
    /// the revert): the line as before. Loaded again by a login as the revert
    /// restarts, after its plan read it not loaded, or still loaded after a
    /// stop after the Keep: no "next login", but that it is loaded and how it
    /// starts.
    #[tokio::test]
    async fn a_revert_whose_restart_does_not_answer_says_whether_the_agent_is_loaded() {
        type Cell = (
            &'static str,
            bool,
            Option<(&'static str, usize, u32)>,
            &'static str,
            &'static str,
        );
        let cells: [Cell; 3] = [
            (
                "not loaded",
                false,
                None,
                "their LaunchAgent is bootstrapped after the restart",
                NOT_BOOTSTRAPPED_501,
            ),
            (
                "loaded again by a login as the revert restarts",
                false,
                Some(("kickstart", 2, 501)),
                "their LaunchAgent is bootstrapped after the restart",
                LOADED_NOT_STARTED_501,
            ),
            (
                "still loaded after a stop after the Keep",
                true,
                None,
                "their LaunchAgent, already loaded, is started after the restart",
                LOADED_NOT_STARTED_501,
            ),
        ];
        for (cell, stopped, login, plan, line) in cells {
            let mut mac = Fake::new(one_row_daemon);
            if stopped {
                stopped_after_the_keep(&mut mac).await;
            } else {
                convert_now(&mut mac).await.unwrap();
                mac.calls.clear();
                mac.said.clear();
            }
            mac.stuck = true;
            mac.login_at = login;
            let e = format!("{:#}", revert_now(&mut mac).await.unwrap_err());
            assert!(
                e.contains("the restart onto the files put back"),
                "{cell}: {e}"
            );
            assert!(
                calls_of(&mac, &["bootstrap", "agent"]).is_empty(),
                "{cell}: {:?}",
                mac.calls
            );
            let said = mac.said();
            assert!(said.contains(plan), "{cell}: {said}");
            assert!(said.lines().any(|l| l == line), "{cell}: {said}");
            let loaded = line == LOADED_NOT_STARTED_501;
            assert_eq!(mac.loaded.contains(&501), loaded, "{cell}");
            assert_eq!(said.contains("next login"), !loaded, "{cell}: {said}");
        }
    }

    /// #4287 — the undo whose restart does not answer starts no agent, and
    /// reads each job it booted out as it says the line. casey's job not
    /// loaded: the line as before. Loaded again by a login as the undo
    /// restarts, their plist back: that it is loaded and how it starts.
    #[tokio::test]
    async fn an_undo_whose_restart_does_not_answer_says_whether_the_agent_is_loaded() {
        type Cell = (
            &'static str,
            Option<(&'static str, usize, u32)>,
            &'static str,
        );
        let cells: [Cell; 2] = [
            ("not loaded", None, NOT_BOOTSTRAPPED_501),
            (
                "loaded again by a login as the undo restarts",
                Some(("kickstart", 2, 501)),
                LOADED_NOT_STARTED_501,
            ),
        ];
        for (cell, login, line) in cells {
            let mut mac = Fake::new(one_row_daemon);
            mac.stuck = true;
            mac.login_at = login;
            let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
            assert!(
                e.contains("2 thing(s) could not be put back"),
                "{cell}: {e}"
            );
            assert_eq!(
                calls_of(
                    &mac,
                    &["bootout", "put-back", "kickstart", "bootstrap", "agent"]
                ),
                ["bootout 501", "kickstart", "put-back 501", "kickstart"],
                "{cell}"
            );
            let said = mac.said();
            let want = format!("could not put back: {line}");
            assert!(said.lines().any(|l| l == want), "{cell}: {said}");
            let loaded = line == LOADED_NOT_STARTED_501;
            assert_eq!(mac.loaded.contains(&501), loaded, "{cell}");
            assert_eq!(said.contains("next login"), !loaded, "{cell}: {said}");
        }
    }

    /// #4097 — the second `read` lets through only a save of the agent's own
    /// run state: the same owner, Read's mode or the 0600 a save writes, and
    /// no other key; every other entry as Read found it.
    #[test]
    fn since_read_lets_through_only_the_agents_own_save() {
        let config = |cfg: &AgentConfig, uid: u32, mode: u32| Held::Present {
            bytes: toml::to_string(cfg).unwrap().into_bytes(),
            uid,
            mode,
        };
        let mut running = casey();
        crate::config::mark_run_starting(&mut running);
        let mut stopped = running.clone();
        crate::config::mark_clean_shutdown(&mut stopped);
        let mut renamed = stopped.clone();
        renamed.machine_name = "Renamed".to_string();
        let then = ReadAnswer {
            config: config(&running, 501, 0o600),
            ..seen(501)
        };
        let saved = ReadAnswer {
            config: config(&stopped, 501, 0o600),
            ..then.clone()
        };
        assert_eq!(since_read(&then, &then.clone()), Since::Same);
        assert_eq!(
            since_read(&then, &saved),
            Since::RunState(vec!["last_run_unhealthy"])
        );
        // 0644 at Read, then the 0600 every save writes: the agent's own save.
        let then_0644 = ReadAnswer {
            config: config(&running, 501, 0o644),
            ..then.clone()
        };
        assert_eq!(
            since_read(&then_0644, &saved),
            Since::RunState(vec!["last_run_unhealthy"])
        );
        assert_eq!(since_read(&then_0644, &then), Since::RunState(vec![]));
        type Change<'a> = Box<dyn Fn(&mut ReadAnswer) + 'a>;
        let changed: [(&str, Change<'_>); 14] = [
            (
                "a mode no save writes",
                Box::new(|n| n.config = config(&stopped, 501, 0o640)),
            ),
            (
                "another owner",
                Box::new(|n| n.config = config(&stopped, 0, 0o600)),
            ),
            (
                "another key",
                Box::new(|n| n.config = config(&renamed, 501, 0o600)),
            ),
            ("the config gone", Box::new(|n| n.config = Held::Absent)),
            (
                "not UTF-8",
                Box::new(|n| {
                    n.config = Held::Present {
                        bytes: vec![0xff, 0xfe],
                        uid: 501,
                        mode: 0o600,
                    }
                }),
            ),
            ("the plist", Box::new(|n| n.plist = Held::Absent)),
            ("the home", Box::new(|n| n.home.ino = Some(9))),
            ("the Library", Box::new(|n| n.library.mode = Some(0o755))),
            ("Application Support", Box::new(|n| n.support.uid = Some(0))),
            ("LaunchAgents", Box::new(|n| n.agents_dir.writable = false)),
            ("the folder", Box::new(|n| n.folder.mode = Some(0o700))),
            ("the segment", Box::new(|n| n.segment = Segment::Legacy)),
            (
                "an old copy",
                Box::new(|n| {
                    n.legacy.config = Entry {
                        kind: Kind::File,
                        ..ABSENT
                    }
                }),
            ),
            (
                "the config an earlier release kept",
                Box::new(|n| {
                    n.legacy_config = Held::Present {
                        bytes: b"x = 2\n".to_vec(),
                        uid: 501,
                        mode: 0o600,
                    }
                }),
            ),
        ];
        for (what, edit) in changed {
            let mut now = saved.clone();
            edit(&mut now);
            assert!(
                matches!(since_read(&then, &now), Since::Changed(_)),
                "{what}: {:?}",
                since_read(&then, &now)
            );
        }
    }

    /// T15: R1 to R5 refuse the conversion at Read, before any effect.
    #[tokio::test]
    async fn refusals_stop_it_at_read_before_any_effect() {
        type Tweak = fn(&mut Fake, &mut Read);
        let cases: [(&str, Tweak); 5] = [
            ("R1", |mac, read| {
                mac.homes.get_mut(&501).unwrap().agents_locked = true;
                read.people[0].seen.agents_dir.writable = false;
                read.people[0].seen.agents_dir.uid = Some(0);
            }),
            ("R2", |_, read| read.people[0].seen.folder.uid = Some(0)),
            ("R3", |_, read| {
                read.people[0].seen.config = Held::Unreadable {
                    error: ReadError::Eacces,
                    uid: Some(0),
                    mode: Some(0o600),
                };
                read.people[0].config = None;
                read.people[0].has_plist = true;
            }),
            ("R4", |_, read| {
                read.people[0].config = Some(without_enrollments(&casey()));
                read.people[0].seen.folder.uid = Some(0);
            }),
            ("R5", |mac, read| {
                read.console_uid = 502;
                mac.loaded.insert(502);
            }),
        ];
        for (name, tweak) in cases {
            let mut mac = Fake::new(one_row_daemon);
            let mut read = read_now(&mut mac).await;
            tweak(&mut mac, &mut read);
            let before = mac.files();
            let e = migrate(&mut mac, &read, false, |_| {
                panic!("{name}: refused before the ask")
            })
            .await
            .unwrap_err()
            .to_string();
            assert!(
                e.contains("refused") && e.contains("nothing has changed"),
                "{name}: {e}"
            );
            assert_eq!(mac.files(), before, "{name}");
            assert!(!mac.wrote(), "{name}: {:?}", mac.calls);
        }
    }

    /// The detached copy goes ahead only on the plan a person said yes to:
    /// T16, the bytes it showed included.
    #[test]
    fn the_digest_is_what_the_plan_does() {
        let people = vec![person(
            "casey",
            501,
            Path::new("/Users/casey"),
            Some(casey()),
        )];
        let said = plan(&root(), &people).unwrap();
        assert_eq!(
            plan_digest(&said),
            plan_digest(&plan(&root(), &people).unwrap()),
            "the same files make the same plan"
        );
        // Another enrollment in the person's file is another plan.
        let mut more = casey();
        more.orgs
            .push(org("fourth", "t4", "user-4", "user-token-4"));
        let other = vec![person("casey", 501, Path::new("/Users/casey"), Some(more))];
        assert_ne!(
            plan_digest(&said),
            plan_digest(&plan(&root(), &other).unwrap())
        );
        // So is a root that now holds what was to move.
        let mut holds = root();
        holds
            .orgs
            .push(org("contoso", "t2", "root-2", "root-token-2"));
        assert_ne!(
            plan_digest(&said),
            plan_digest(&plan(&holds, &people).unwrap())
        );
        // T16: the same keys in other bytes, a config or a plist.
        let mut bytes = people.clone();
        if let Held::Present { bytes, .. } = &mut bytes[0].seen.config {
            bytes.extend_from_slice(b"# a comment\n");
        }
        assert_ne!(
            plan_digest(&said),
            plan_digest(&plan(&root(), &bytes).unwrap())
        );
        let mut plists = people.clone();
        plists[0].has_plist = true;
        plists[0].seen.plist = Held::Present {
            bytes: b"<plist/>".to_vec(),
            uid: 501,
            mode: 0o644,
        };
        let with_plist = plan_digest(&plan(&root(), &plists).unwrap());
        plists[0].seen.plist = Held::Present {
            bytes: b"<plist other/>".to_vec(),
            uid: 501,
            mode: 0o644,
        };
        assert_ne!(with_plist, plan_digest(&plan(&root(), &plists).unwrap()));

        let r = Revert {
            root_kept: Some(b"kept".to_vec()),
            root_record: None,
            supervised: false,
            supervised_from: "root.json",
            people: Vec::new(),
            unfinished: Vec::new(),
            unfinished_agent: None,
            agent_loaded: false,
            strays: Vec::new(),
            unread: Vec::new(),
            console_uid: Some(501),
            next: Vec::new(),
            splices: Vec::new(),
            splice_stop: None,
            rekey: None,
        };
        let mut r2 = r.clone();
        assert_eq!(revert_digest(&r), revert_digest(&r2));
        r2.unfinished.push(501);
        assert_ne!(revert_digest(&r), revert_digest(&r2));
        let mut r3 = r.clone();
        r3.strays.push(".root.json.tmp".to_string());
        assert_ne!(revert_digest(&r), revert_digest(&r3));
        // FR-155 P2 — what a half takes of root's file is part of the plan.
        let spliced = |config: &[u8]| Splice {
            uid: 501,
            name: "casey".to_string(),
            labels: vec!["contoso".to_string()],
            lost: Vec::new(),
            how: SpliceHow::Record {
                config: config.to_vec(),
                record: Box::new(PersonRecord {
                    v: RECORD_FORMAT,
                    uid: 501,
                    uuid: "U".to_string(),
                    name: "casey".to_string(),
                    segment: Segment::Current,
                    config: FileRecord::of(Some((b"kept", 0o600))),
                    plist: FileRecord::of(None),
                    release: "r".to_string(),
                    at: "t".to_string(),
                }),
            },
        };
        let mut r4 = r.clone();
        r4.splices.push(spliced(b"one"));
        assert_ne!(revert_digest(&r), revert_digest(&r4));
        let mut r5 = r.clone();
        r5.splices.push(spliced(b"two"));
        assert_ne!(revert_digest(&r4), revert_digest(&r5));
        // FR-155 P2b — so is each `next.json` that goes in place first.
        let next = |bytes: &[u8]| {
            let SpliceHow::Record { record, .. } = spliced(b"kept").how else {
                unreachable!("a record's splice")
            };
            NextKeep {
                uid: 501,
                name: "casey".to_string(),
                bytes: bytes.to_vec(),
                next: NextRecord {
                    v: RECORD_FORMAT,
                    config: "kept".to_string(),
                    record: *record,
                },
            }
        };
        let mut r6 = r.clone();
        r6.next.push(next(b"one"));
        assert_ne!(revert_digest(&r), revert_digest(&r6));
        let mut r7 = r.clone();
        r7.next.push(next(b"two"));
        assert_ne!(revert_digest(&r6), revert_digest(&r7));
    }

    #[test]
    fn a_kept_copy_sits_beside_its_file() {
        assert_eq!(
            kept_path(Path::new("/etc/roomler/config.toml")),
            PathBuf::from("/etc/roomler/config.toml.pre-one-row")
        );
    }

    #[cfg(unix)]
    #[test]
    fn scan_users_reads_each_entry_as_stat_does() {
        let users = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let u = users.path();
        std::fs::create_dir(u.join("admin")).unwrap();
        std::os::unix::fs::symlink(u.join("admin"), u.join("runner")).unwrap();
        std::fs::create_dir(elsewhere.path().join("bob")).unwrap();
        std::os::unix::fs::symlink(elsewhere.path().join("bob"), u.join("bob")).unwrap();
        // None of these is an account.
        std::fs::create_dir(u.join("Shared")).unwrap();
        std::fs::create_dir(u.join(".hidden")).unwrap();
        std::fs::write(u.join("notes.txt"), b"x").unwrap();
        std::os::unix::fs::symlink(u.join("gone"), u.join("dangling")).unwrap();

        let found = scan_users(u);
        let names: Vec<&str> = found.iter().map(|e| e.name.as_str()).collect();
        assert_eq!(names, ["admin", "bob", "runner"]);
        assert_eq!(
            (found[0].dev, found[0].ino),
            (found[2].dev, found[2].ino),
            "the link leads to admin's folder, as stat reads it"
        );
    }

    // ---- FR-147 P1: root's side, the pure core ----

    use crate::one_row_home::{
        Entry, Held, HomeEntry, Kind, LegacyEntries, ReadAnswer, ReadError, Segment, Verb,
    };

    fn account(uid: u32, name: &str) -> Account {
        Account {
            uid,
            gid: 20,
            name: name.to_string(),
            home: format!("/Users/{name}"),
            uuid: format!("UUID-{uid}"),
        }
    }

    fn dir_of(uid: u32, mode: u32) -> Entry {
        Entry {
            kind: Kind::Dir,
            uid: Some(uid),
            mode: Some(mode),
            writable: true,
        }
    }

    const ABSENT: Entry = Entry {
        kind: Kind::Absent,
        uid: None,
        mode: None,
        writable: false,
    };

    /// A home as the package leaves it, every folder the person's, as the
    /// child of `uid` reports it.
    fn seen(uid: u32) -> ReadAnswer {
        ReadAnswer {
            home: HomeEntry {
                kind: Kind::Dir,
                uid: Some(uid),
                mode: Some(0o750),
                absolute: true,
                dev: Some(1),
                ino: Some(u64::from(uid)),
            },
            library: dir_of(uid, 0o700),
            support: dir_of(uid, 0o755),
            agents_dir: dir_of(uid, 0o755),
            folder: dir_of(uid, 0o755),
            segment: Segment::Current,
            config: Held::Present {
                bytes: b"x = 1\n".to_vec(),
                uid,
                mode: 0o600,
            },
            plist: Held::Present {
                bytes: b"<plist/>".to_vec(),
                uid,
                mode: 0o644,
            },
            legacy: LegacyEntries {
                config: ABSENT,
                plist: ABSENT,
            },
            legacy_config: Held::Absent,
        }
    }

    const ADMIN_AT_CONSOLE: Rights = Rights {
        at_console: true,
        administrator: true,
    };

    #[test]
    fn root_path_maps_into_root_trees_only() {
        let mut every = vec![
            RootFile::Config,
            RootFile::Kept,
            RootFile::RootRecord,
            RootFile::Rekey,
            RootFile::Log,
        ];
        for uid in [501, 0, u32::MAX] {
            every.extend(Part::ALL.map(|part| RootFile::Person { uid, part }));
            every.push(RootFile::Next { uid });
        }
        for file in every {
            let path = root_path(file);
            assert!(
                path.starts_with("/etc/roomler") || path.starts_with("/var/log/roomler"),
                "{file:?} -> {}",
                path.display()
            );
            assert!(
                path.components()
                    .all(|c| !matches!(c, std::path::Component::ParentDir)),
                "{file:?} -> {}",
                path.display()
            );
        }
        assert_eq!(
            root_path(RootFile::Person {
                uid: 501,
                part: Part::Record
            }),
            Path::new(RECORDS).join("501").join("record.json")
        );
        assert_eq!(
            root_path(RootFile::Kept),
            Path::new("/etc/roomler/config.toml.pre-one-row")
        );
        assert_eq!(
            root_path(RootFile::Rekey),
            Path::new("/etc/roomler/one-row/rekey.json")
        );
    }

    #[test]
    fn an_entry_that_is_not_its_owners_home_is_left_alone() {
        // Another account's folder behind an entry owned by 501.
        let entries = [UsersEntry {
            name: "shadow".into(),
            uid: 501,
            dev: 1,
            ino: 9999,
        }];
        let asked = accounts_to_ask(&entries, |uid| Some(account(uid, "a")));
        assert_eq!(asked.accounts.len(), 1, "its owner's child reads the home");
        let (leads, alone) = entries_of_home(&entries, &asked.accounts[0], &seen(501).home);
        assert!(
            !leads,
            "no entry of 501 leads to 501's home: no person, no convert"
        );
        assert_eq!(alone.len(), 1);
        assert!(alone[0].1.contains("/Users/shadow"), "{}", alone[0].1);
        assert!(alone[0].1.contains("does not lead"), "{}", alone[0].1);
    }

    #[test]
    fn two_entries_of_one_uid_are_one_person() {
        // The tart image: `/Users/runner`, a link to `/Users/admin`, and an
        // entry of the same uid that leads elsewhere.
        let entries = [
            UsersEntry {
                name: "runner".into(),
                uid: 501,
                dev: 1,
                ino: 501,
            },
            UsersEntry {
                name: "admin".into(),
                uid: 501,
                dev: 1,
                ino: 501,
            },
            UsersEntry {
                name: "old".into(),
                uid: 501,
                dev: 1,
                ino: 7,
            },
        ];
        let asked = accounts_to_ask(&entries, |uid| Some(account(uid, "admin")));
        assert_eq!(asked.accounts, vec![account(501, "admin")], "one child");
        assert!(asked.left_alone.is_empty());
        let (leads, alone) = entries_of_home(&entries, &asked.accounts[0], &seen(501).home);
        assert!(leads);
        let lines: Vec<&str> = alone.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(lines.len(), 1, "{lines:?}");
        assert!(lines[0].contains("/Users/old"), "{lines:?}");
    }

    #[test]
    fn a_home_with_no_account_is_left_alone() {
        let entry = |name: &str, uid: u32| UsersEntry {
            name: name.into(),
            uid,
            dev: 1,
            ino: u64::from(uid),
        };
        let entries = [
            entry("ghost", 777),
            entry("daemon", 300),
            entry("wheelie", 502),
            entry("root", 0),
        ];
        let asked = accounts_to_ask(&entries, |uid| match uid {
            502 => Some(Account {
                gid: 0,
                ..account(502, "wheelie")
            }),
            300 => Some(account(300, "daemon")),
            _ => None,
        });
        assert!(asked.accounts.is_empty(), "no child is started");
        let said: Vec<(u32, &str)> = asked
            .left_alone
            .iter()
            .map(|(uid, l)| (*uid, l.as_str()))
            .collect();
        assert_eq!(said.len(), 4, "{said:?}");
        let line = |uid: u32| said.iter().find(|(u, _)| *u == uid).unwrap().1;
        assert!(line(0).contains("root's"), "{said:?}");
        assert!(line(300).contains("under 500"), "{said:?}");
        assert!(line(502).contains("primary group is 0"), "{said:?}");
        assert!(line(777).contains("no account has uid 777"), "{said:?}");
        assert!(line(777).contains("/Users/ghost"), "{said:?}");
    }

    /// D2: an administrator's line only where all four conditions hold, and
    /// #3846's printing tests pass; each failing alone gives the words.
    #[test]
    fn sudo_line_only_where_it_fits() {
        let a = account(501, "casey");
        let mut l_roots = seen(501);
        l_roots.agents_dir = Entry {
            kind: Kind::Dir,
            uid: Some(0),
            mode: Some(0o755),
            writable: false,
        };
        let mut config_roots = seen(501);
        config_roots.config = Held::Unreadable {
            error: ReadError::Eacces,
            uid: Some(0),
            mode: Some(0o600),
        };
        let line_for = |path: &str| {
            format!(
                "casey is an administrator of this Mac and can run this, then run `sudo roomlerd \
                 one-row` again:\n    sudo chown -h 'casey' '{path}'"
            )
        };
        let config_path = format!(
            "{}/config.toml",
            folder_display("/Users/casey", Segment::Current)
        );
        for (target, base, path) in [
            (
                Target::AgentsDir,
                &l_roots,
                "/Users/casey/Library/LaunchAgents".to_string(),
            ),
            (Target::Config, &config_roots, config_path),
        ] {
            let words = chown_words(&a, base, target, ADMIN_AT_CONSOLE, "root");
            assert!(words.contains(&line_for(&path)), "{words}");
            assert!(
                words.starts_with(&format!("{path} (")) && words.contains("uid 0, mode"),
                "{words}"
            );
            let no_command = |words: &str, case: &str| {
                assert!(!words.contains("sudo chown"), "{case}: {words}");
                assert!(words.contains(INSTALL_DOC), "{case}: {words}");
                assert!(words.contains("belongs to root (uid 0"), "{case}: {words}");
            };
            // 1. Not the console person's home.
            let rights = Rights {
                at_console: false,
                ..ADMIN_AT_CONSOLE
            };
            no_command(
                &chown_words(&a, base, target, rights, "root"),
                "not at the console",
            );
            // 2. Not an administrator.
            let rights = Rights {
                administrator: false,
                ..ADMIN_AT_CONSOLE
            };
            no_command(&chown_words(&a, base, target, rights, "root"), "not admin");
            // 3. The home is no plain absolute folder, or its Library is not
            // a folder of the person's.
            let mut s = base.clone();
            s.home.absolute = false;
            no_command(
                &chown_words(&a, &s, target, ADMIN_AT_CONSOLE, "root"),
                "home not absolute",
            );
            let mut s = base.clone();
            s.home.kind = Kind::Link;
            no_command(
                &chown_words(&a, &s, target, ADMIN_AT_CONSOLE, "root"),
                "home a link",
            );
            let mut s = base.clone();
            s.library.uid = Some(0);
            no_command(
                &chown_words(&a, &s, target, ADMIN_AT_CONSOLE, "root"),
                "Library root's",
            );
            let mut s = base.clone();
            s.library.kind = Kind::Link;
            no_command(
                &chown_words(&a, &s, target, ADMIN_AT_CONSOLE, "root"),
                "Library a link",
            );
            // #3846's printing tests: the name, and a path that would not
            // survive `sh -c "…"` or not display as it runs.
            let odd = Account {
                name: "ca sey".into(),
                ..a.clone()
            };
            let words = chown_words(&odd, base, target, ADMIN_AT_CONSOLE, "root");
            assert!(!words.contains("sudo chown"), "{words}");
            for home in ["/Users/ca$sey", "/Users/ca\u{202E}sey"] {
                let odd = Account {
                    home: home.into(),
                    ..a.clone()
                };
                let words = chown_words(&odd, base, target, ADMIN_AT_CONSOLE, "root");
                assert!(!words.contains("sudo chown"), "{home}: {words}");
            }
        }
        // 4. The target is not root's, or not a folder (R1) or a file (R3).
        let mut s = l_roots.clone();
        s.agents_dir.uid = Some(502);
        let words = chown_words(&a, &s, Target::AgentsDir, ADMIN_AT_CONSOLE, "bob");
        assert!(!words.contains("sudo chown"), "{words}");
        assert!(words.contains("belongs to bob (uid 502"), "{words}");
        let mut s = l_roots.clone();
        s.agents_dir.kind = Kind::Link;
        let words = chown_words(&a, &s, Target::AgentsDir, ADMIN_AT_CONSOLE, "root");
        assert!(!words.contains("sudo chown"), "{words}");
        assert!(words.contains("(a link)"), "{words}");
        let mut s = config_roots.clone();
        s.config = Held::Unreadable {
            error: ReadError::Eacces,
            uid: Some(502),
            mode: Some(0o600),
        };
        let words = chown_words(&a, &s, Target::Config, ADMIN_AT_CONSOLE, "bob");
        assert!(!words.contains("sudo chown"), "{words}");
        // The person's own folder, but not writable: no command, and never
        // "belongs to".
        let mut s = l_roots.clone();
        s.agents_dir.uid = Some(501);
        s.agents_dir.mode = Some(0o555);
        let words = chown_words(&a, &s, Target::AgentsDir, ADMIN_AT_CONSOLE, "casey");
        assert!(!words.contains("sudo chown"), "{words}");
        assert!(
            words.contains("is casey's own (uid 501, mode 555)"),
            "{words}"
        );
    }

    /// R2 and R4 (#3802): #3846's text, from the child's report alone. A
    /// folder that holds a config (R2) never gets a command; one that does
    /// not (R4) gets the administrator's `sudo mv` where the package's rule
    /// fits.
    #[test]
    fn the_folder_refusals_print_move_asides_own_text() {
        let a = account(501, "casey");
        let mut r2 = seen(501);
        r2.folder = Entry {
            kind: Kind::Dir,
            uid: Some(0),
            mode: Some(0o755),
            writable: false,
        };
        let folder = folder_display("/Users/casey", Segment::Current);
        assert_eq!(
            folder,
            "/Users/casey/Library/Application Support/live.roomler.roomler"
        );
        let words = folder_words(&a, &r2, ADMIN_AT_CONSOLE, "root", "20261119T060000Z");
        assert!(
            words.starts_with(&format!(
                "{folder} (a folder) belongs to root (uid 0, mode 755), not to casey."
            )),
            "{words}"
        );
        assert!(words.contains("an entry named config.toml"), "{words}");
        assert!(
            !words.contains("sudo mv"),
            "R2 never gets a command: {words}"
        );

        let mut r4 = r2.clone();
        r4.config = Held::Absent;
        let words = folder_words(&a, &r4, ADMIN_AT_CONSOLE, "root", "20261119T060000Z");
        assert!(words.contains("sudo mv"), "{words}");
        assert!(
            words.contains(&format!("{folder}.made-by-root-20261119T060000Z")),
            "{words}"
        );
        // Not at the console, not an administrator, or Application Support
        // not the person's own: the words, no command.
        for (case, rights, support_uid) in [
            (
                "not at the console",
                Rights {
                    at_console: false,
                    ..ADMIN_AT_CONSOLE
                },
                501,
            ),
            (
                "not admin",
                Rights {
                    administrator: false,
                    ..ADMIN_AT_CONSOLE
                },
                501,
            ),
            ("support root's", ADMIN_AT_CONSOLE, 0),
        ] {
            let mut s = r4.clone();
            s.support.uid = Some(support_uid);
            let words = folder_words(&a, &s, rights, "root", "20261119T060000Z");
            assert!(!words.contains("sudo mv"), "{case}: {words}");
            assert!(
                words.contains("Only an administrator of this Mac can move it aside"),
                "{case}: {words}"
            );
        }
    }

    #[test]
    fn r5_says_why_the_console_person_was_left_alone() {
        let words = r5_words(501, Some("no account has uid 501"));
        assert!(words.contains("uid 501"), "{words}");
        assert!(words.contains("no account has uid 501"), "{words}");
        assert!(words.contains("the verify would fail"), "{words}");
        assert!(!words.contains("sudo "), "no command: {words}");
    }

    #[test]
    fn bootstrap_argv_is_todays_root_form() {
        assert_eq!(
            bootstrap_argv(501, "/Users/a"),
            [
                "bootstrap",
                "gui/501",
                "/Users/a/Library/LaunchAgents/com.roomler.agent.plist"
            ]
        );
    }

    /// D7's UUID reads as `dsmemberutil getuuid` prints it.
    #[test]
    fn an_account_uuid_reads_as_the_system_prints_it() {
        let uu = [
            0x0a, 0x1b, 0x2c, 0x3d, 0x4e, 0x5f, 0x60, 0x71, 0x82, 0x93, 0xa4, 0xb5, 0xc6, 0xd7,
            0xe8, 0xf9,
        ];
        assert_eq!(uuid_text(&uu), "0A1B2C3D-4E5F-6071-8293-A4B5C6D7E8F9");
        assert_eq!(uuid_text(&[0; 16]), "00000000-0000-0000-0000-000000000000");
    }

    #[test]
    fn the_spawn_plan_is_the_packages_binary_as_the_person() {
        let a = account(501, "a");
        for verb in [Verb::Read, Verb::PutBack, Verb::PutBackLegacy] {
            let plan = spawn_plan(&a, verb);
            assert_eq!(
                plan.program,
                "/Library/Roomler/roomlerd.app/Contents/MacOS/roomlerd"
            );
            assert_eq!(
                plan.args,
                crate::one_row_home::child_args(501, 20, verb),
                "child_args(uid, pw_gid, verb)"
            );
            assert!(plan.env.is_empty(), "an empty environment");
            assert_eq!(plan.dir, "/");
            assert_eq!((plan.uid, plan.gid), (501, 20));
        }
        // Started only when `lstat` reads a regular file of uid 0 that group
        // and others cannot write.
        assert_eq!(program_refusal(Ok((0, 0o100755))), None);
        for (case, stat) in [
            ("a link", Ok((0, 0o120755))),
            ("not root's", Ok((501, 0o100755))),
            ("group-writable", Ok((0, 0o100775))),
            ("other-writable", Ok((0, 0o100757))),
            ("a folder", Ok((0, 0o040755))),
            (
                "unread",
                Err(std::io::Error::from(std::io::ErrorKind::NotFound)),
            ),
        ] {
            let why = program_refusal(stat);
            assert!(why.is_some(), "{case} is refused");
        }
    }

    /// #4184 — a conversion as the command drives it, casey's own process
    /// doing `convert` and `put-back` as `one_row_home` does them: root's
    /// records hold the outgoing config, and nothing in casey's folder does.
    /// The new config is kept as its `.prev` too, so no load of casey's
    /// config, with the file as it is, removed or unreadable, makes an
    /// enrollment live again, and root's records stay as the conversion left
    /// them. `--revert` gives the outgoing bytes back from those records.
    #[tokio::test]
    async fn after_a_conversion_roots_records_are_the_only_copy_of_the_enrollment() {
        let mut mac = Fake::new(one_row_daemon).with_real_child(501);
        let (_, homes_before) = mac.files();
        let outgoing = homes_before[&501].config.clone().unwrap();
        convert_now(&mut mac).await.unwrap();
        let records = mac.root.clone();
        let person_file = |part| records[&RootFile::Person { uid: 501, part }].clone();
        assert_eq!(person_file(Part::Config), outgoing.0);
        let record: PersonRecord = serde_json::from_slice(&person_file(Part::Record)).unwrap();
        assert_eq!(record.config.sha256, Some(sha256_hex(&outgoing.0)));
        let home = &mac.real[&501];
        let now = home.config().expect("casey's new config");
        assert_eq!(mac.homes[&501].config, Some(now.clone()));
        assert_eq!(
            home.prev(),
            Some(now),
            "the new config is kept as its `.prev` too"
        );
        assert_eq!(home.plist(), None);
        let dir = tempfile::tempdir().unwrap();
        crate::one_row_home::assert_no_load_brings_an_enrollment_back(&home.on_disk(dir.path()));
        assert_eq!(mac.root, records, "root's records are unchanged");
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.real[&501].config(), Some(outgoing));
        assert_eq!(mac.homes[&501], homes_before[&501]);
    }

    /// #4184 — a conversion stopped at each of its steps, and at each step of
    /// its undo that can fail, casey's own process doing `convert` and
    /// `put-back` as `one_row_home` does them: casey is left a config that
    /// loads. Where the undo puts their files back, the config and the plist
    /// are as they were; where it leaves them converted, no load of the
    /// config brings an enrollment back. A `.prev` their process cannot
    /// replace stops their `convert` (exit 1) with the plist already gone,
    /// and the undo puts both back.
    #[tokio::test]
    async fn a_conversion_stopped_at_any_step_leaves_the_person_a_config_that_loads() {
        // The step, the daemon's answers, how the step fails, and whether
        // casey stays converted after the undo.
        type Case = (&'static str, fn(u32) -> NodeStatus, fn(&mut Fake), bool);
        let cases: [Case; 17] = [
            (
                "root's kept copy",
                one_row_daemon,
                |m| m.fail = Some(("write_root", 1)),
                false,
            ),
            (
                "root.json",
                one_row_daemon,
                |m| m.fail = Some(("write_root", 2)),
                false,
            ),
            (
                "casey's kept config",
                one_row_daemon,
                |m| m.fail = Some(("write_root", 3)),
                false,
            ),
            (
                "casey's kept plist",
                one_row_daemon,
                |m| m.fail = Some(("write_root", 4)),
                false,
            ),
            (
                "casey's record.json",
                one_row_daemon,
                |m| m.fail = Some(("write_root", 5)),
                false,
            ),
            (
                "the bootout",
                one_row_daemon,
                |m| m.fail = Some(("bootout", 1)),
                false,
            ),
            (
                "root's file",
                one_row_daemon,
                |m| m.fail = Some(("save_root", 1)),
                false,
            ),
            (
                "a convert that exits 1 before it acts",
                one_row_daemon,
                |m| {
                    m.scripts.insert((501, "convert"), Script::Exit(1));
                },
                false,
            ),
            (
                "a convert stopped after it acted",
                one_row_daemon,
                |m| {
                    m.scripts
                        .insert((501, "convert"), Script::StoppedAfterActing);
                },
                false,
            ),
            (
                "a convert that exits 1 after it acted",
                one_row_daemon,
                |m| {
                    m.scripts
                        .insert((501, "convert"), Script::FailedAfterActing);
                },
                false,
            ),
            (
                "a `.prev` casey's process cannot replace",
                one_row_daemon,
                |m| m.real.get_mut(&501).unwrap().prev_cannot_be_replaced(),
                false,
            ),
            (
                "casey's after.json",
                one_row_daemon,
                |m| m.fail = Some(("write_root", 6)),
                false,
            ),
            (
                "the restart",
                one_row_daemon,
                |m| m.fail = Some(("kickstart", 1)),
                false,
            ),
            ("the verify", no_grant_daemon, |_| {}, false),
            // The undo's own steps.
            (
                "the undo's root file, before the restart",
                one_row_daemon,
                |m| {
                    m.scripts
                        .insert((501, "convert"), Script::FailedAfterActing);
                    m.fail = Some(("write_root", 6));
                },
                false,
            ),
            (
                "the undo's root file, after the restart",
                no_grant_daemon,
                |m| m.fail = Some(("write_root", 7)),
                true,
            ),
            (
                // Casey's agent is not loaded, so the undo starts none.
                "the undo's put-back",
                no_grant_daemon,
                |m| {
                    m.loaded.clear();
                    m.scripts.insert((501, "put-back"), Script::Exit(1));
                },
                true,
            ),
        ];
        for (step, daemon, stop, stays_converted) in cases {
            let mut mac = Fake::new(daemon).with_real_child(501);
            let before = mac.homes[&501].clone();
            stop(&mut mac);
            assert!(
                convert_now(&mut mac).await.is_err(),
                "{step}: {}",
                mac.said()
            );
            let home = &mac.real[&501];
            assert_eq!(home.config(), mac.homes[&501].config, "{step}");
            let dir = tempfile::tempdir().unwrap();
            let path = home.on_disk(dir.path());
            let cfg = crate::config::load(&path).unwrap_or_else(|e| panic!("{step}: {e:#}"));
            if stays_converted {
                assert!(mac.homes[&501].plist.is_none(), "{step}");
                assert!(
                    !cfg.has_primary_enrollment() && cfg.orgs.is_empty(),
                    "{step}"
                );
                crate::one_row_home::assert_no_load_brings_an_enrollment_back(&path);
            } else {
                assert_eq!(
                    mac.homes[&501], before,
                    "{step}: casey's files are as they were"
                );
                assert!(cfg.has_primary_enrollment(), "{step}");
            }
        }
    }

    /// #4184 — a `.prev` casey's process cannot replace: their `convert`
    /// stops before the config (exit 1), its line in the output says what to
    /// do, and the undo puts the config and the plist back and starts their
    /// agent again.
    #[tokio::test]
    async fn a_prev_the_person_cannot_replace_stops_the_conversion_and_says_what_to_do() {
        let mut mac = Fake::new(one_row_daemon).with_real_child(501);
        let before = mac.files();
        mac.real.get_mut(&501).unwrap().prev_cannot_be_replaced();
        let e = format!("{:#}", convert_now(&mut mac).await.unwrap_err());
        assert!(e.contains("the Mac is as it was"), "{e}");
        let said = mac.said();
        for want in [
            "casey's one-row-home convert: pid 4242, uid 501, exit 1",
            "config.toml.prev could not be replaced",
            "then run `sudo roomlerd one-row` again",
        ] {
            assert!(said.contains(want), "{want:?} in {said}");
        }
        assert_eq!(calls_of(&mac, &["put-back"]), ["put-back 501"]);
        assert_eq!(mac.files(), before);
        assert!(mac.loaded.contains(&501));
    }

    /// #4379 — casey (uid 501, at the console) and ana (502, not logged in)
    /// converted, each person's own process doing the verbs as
    /// `one_row_home` does them; then each `.prev` made what a conversion
    /// before #4184 left there: their outgoing, enrolled config. The
    /// outgoing bytes, by uid.
    async fn converted_with_held_prevs() -> (Fake, BTreeMap<u32, (Vec<u8>, u32)>) {
        let mut mac = Fake::new(one_row_daemon)
            .with_ana()
            .with_real_child(501)
            .with_real_child(502);
        let outgoing: BTreeMap<u32, (Vec<u8>, u32)> = mac
            .homes
            .iter()
            .map(|(uid, h)| (*uid, h.config.clone().unwrap()))
            .collect();
        convert_now(&mut mac).await.unwrap();
        for (uid, file) in &outgoing {
            mac.real.get_mut(uid).unwrap().hold_prev(Some(file));
        }
        mac.calls.clear();
        mac.said.clear();
        mac.fed.clear();
        mac.users_read.set(0);
        (mac, outgoing)
    }

    /// `name`'s lines from their `blank-prev` child.
    fn blank_prev_lines(mac: &Fake, name: &str) -> Vec<String> {
        let start = format!("{name}'s one-row-home blank-prev: ");
        mac.said
            .iter()
            .filter(|l| l.starts_with(&start))
            .cloned()
            .collect()
    }

    /// `uid`'s `.prev` is its config's bytes, and no load of the config, as
    /// it is, removed, all NUL or not TOML, brings an enrollment back.
    fn prev_is_the_config(mac: &Fake, uid: u32) {
        let home = &mac.real[&uid];
        let config = home.config().expect("the converted config");
        assert_eq!(home.prev(), Some((config.0, 0o600)), "{uid}");
        let dir = tempfile::tempdir().unwrap();
        crate::one_row_home::assert_no_load_brings_an_enrollment_back(&home.on_disk(dir.path()));
    }

    /// #4379, cell 14 — a Mac with no conversion's records: the sweep reads
    /// no `/Users`, starts no child and says nothing, even beside a `.prev`
    /// that holds an enrollment root's file holds.
    #[tokio::test]
    async fn the_sweep_does_nothing_on_a_mac_with_no_records() {
        let mut mac = Fake::new(one_row_daemon).with_ana().with_real_child(501);
        let held = mac.homes[&501].config.clone();
        mac.real.get_mut(&501).unwrap().hold_prev(held.as_ref());
        let before = mac.files();
        sweep(&mut mac).await;
        assert_eq!(mac.users_read.get(), 0);
        assert!(mac.calls.is_empty(), "{:?}", mac.calls);
        assert!(mac.said.is_empty(), "{}", mac.said());
        assert_eq!(mac.files(), before);
        assert_eq!(mac.real[&501].prev(), held);
    }

    /// #4379, cell 15 — the sweep asks each person's own process, console
    /// or not, in uid order: each `.prev` that holds the enrollments that
    /// moved to root (a primary root's own retired, an org it moved) becomes
    /// their converted config's bytes, with one line each that says whom it
    /// ran as. The same where root kept a conversion's every record (this
    /// release's) or its own kept copy alone (an older release's). Root's
    /// files are not written, and `--revert` still gives each person's
    /// config back from the records.
    #[tokio::test]
    async fn the_sweep_blanks_each_persons_held_prev_console_or_not() {
        for records in ["every record", "root's kept copy only"] {
            let (mut mac, outgoing) = converted_with_held_prevs().await;
            if records == "root's kept copy only" {
                mac.root
                    .retain(|f, _| matches!(f, RootFile::Config | RootFile::Kept));
            }
            let root_before = mac.root.clone();
            sweep(&mut mac).await;
            assert_eq!(
                calls_of(&mac, &["blank-prev"]),
                ["blank-prev 501", "blank-prev 502"],
                "{records}"
            );
            for uid in [501, 502] {
                prev_is_the_config(&mac, uid);
            }
            for name in ["casey", "ana"] {
                let lines = blank_prev_lines(&mac, name);
                assert_eq!(lines.len(), 1, "{records}: {}", mac.said());
                assert!(lines[0].contains(", exit 0, "), "{records}: {}", lines[0]);
                assert!(
                    lines[0].contains("it ran as uid="),
                    "{records}: {}",
                    lines[0]
                );
            }
            assert_eq!(mac.root, root_before, "{records}: root's files");
            if records == "every record" {
                revert_now(&mut mac).await.unwrap();
                for uid in [501, 502] {
                    assert_eq!(mac.real[&uid].config(), Some(outgoing[&uid].clone()));
                }
            }
        }
    }

    /// #4379, cell 16 — each child is fed the server and tenant of every
    /// enrollment root's file holds after the conversion (its primary, its
    /// own org, the org it moved), and nothing else: no token, agent id or
    /// key of root's or of the person's. Its command line is the one every
    /// child of a person's has.
    #[tokio::test]
    async fn the_sweep_hands_the_child_root_orgs_and_no_secret() {
        let (mut mac, outgoing) = converted_with_held_prevs().await;
        sweep(&mut mac).await;
        let root = mac.root_cfg();
        let mut secrets: Vec<String> = vec![
            root.agent_token.clone(),
            root.agent_id.clone(),
            "user-token".to_string(),
            "user-1".to_string(),
            "wg-user".to_string(),
            "ana-token".to_string(),
            "user-9".to_string(),
        ];
        secrets.extend(root.overlay_wg_secret_key.clone());
        for o in &root.orgs {
            secrets.extend([o.agent_token.clone(), o.agent_id.clone()]);
            secrets.extend(o.overlay_wg_secret_key.clone());
        }
        let fed: Vec<&(u32, &str, Vec<u8>)> = mac
            .fed
            .iter()
            .filter(|(_, verb, _)| *verb == "blank-prev")
            .collect();
        assert_eq!(fed.len(), 2, "{:?}", mac.calls);
        for (uid, _, stdin) in fed {
            let held: crate::one_row_home::HeldOrgs = serde_json::from_slice(stdin).unwrap();
            assert_eq!(held.v, crate::one_row_home::FORMAT);
            let pairs: Vec<(&str, &str)> = held
                .orgs
                .iter()
                .map(|o| (o.server_url.as_str(), o.tenant_id.as_str()))
                .collect();
            assert_eq!(pairs, [(SERVER, "t1"), (SERVER, "t3"), (SERVER, "t2")]);
            let text = String::from_utf8(stdin.clone()).unwrap();
            for secret in secrets.iter().filter(|s| !s.is_empty()) {
                assert!(!text.contains(secret.as_str()), "{secret} in {text}");
            }
            let account = mac.accounts[uid].clone();
            assert_eq!(
                spawn_plan(&account, Verb::BlankPrev).args,
                crate::one_row_home::child_args(*uid, account.gid, Verb::BlankPrev)
            );
            assert!(outgoing.contains_key(uid));
        }
    }

    /// #4379, cell 17 — a revert that put casey's enrolled config back and
    /// stopped before its records went: the sweep runs, and casey's own
    /// process leaves the config and its `.prev` byte for byte, and names
    /// both. The person's live config is theirs to change.
    #[tokio::test]
    async fn the_sweep_leaves_a_person_a_revert_put_back() {
        let (mut mac, outgoing) = converted_with_held_prevs().await;
        let kept = mac.root[&RootFile::Kept].clone();
        mac.root.insert(RootFile::Config, kept);
        let plist = mac.homes[&501].plist.clone();
        mac.homes.get_mut(&501).unwrap().config = Some(outgoing[&501].clone());
        mac.real
            .get_mut(&501)
            .unwrap()
            .hold(Some(&outgoing[&501]), plist.as_ref());
        sweep(&mut mac).await;
        let home = &mac.real[&501];
        assert_eq!(home.config(), Some(outgoing[&501].clone()));
        assert_eq!(home.prev(), Some(outgoing[&501].clone()));
        let lines = blank_prev_lines(&mac, "casey");
        assert_eq!(lines.len(), 1, "{}", mac.said());
        assert!(
            lines[0].contains("are left as they are") && lines[0].contains("config.toml.prev"),
            "{}",
            lines[0]
        );
    }

    /// #4379, cell 18 — a child of casey's that fails (exit 1, not started, a
    /// reply that does not parse, stopped at its deadline, a folder it may
    /// not write) is its one line, asked once, and ana's own process goes on.
    #[tokio::test]
    async fn a_failed_child_is_one_line_and_the_next_person_goes_on() {
        let cases: [(&str, Option<Script>); 5] = [
            ("exit 1", Some(Script::Exit(1))),
            ("not started", Some(Script::NotRun)),
            ("garbage", Some(Script::Garbage)),
            ("its deadline", Some(Script::StoppedAfterActing)),
            ("a folder it may not write", None),
        ];
        for (case, script) in cases {
            let (mut mac, _) = converted_with_held_prevs().await;
            match script {
                Some(script) => {
                    mac.scripts.insert((501, "blank-prev"), script);
                }
                None => mac.real.get_mut(&501).unwrap().folder_not_writable(),
            }
            sweep(&mut mac).await;
            assert_eq!(
                calls_of(&mac, &["blank-prev"]),
                ["blank-prev 501", "blank-prev 502"],
                "{case}"
            );
            assert_eq!(
                blank_prev_lines(&mac, "casey").len(),
                1,
                "{case}: {}",
                mac.said()
            );
            prev_is_the_config(&mac, 502);
            assert_eq!(
                blank_prev_lines(&mac, "ana").len(),
                1,
                "{case}: {}",
                mac.said()
            );
        }
    }

    /// #4379, cell 19 — a home whose account is gone: no child of that uid,
    /// and its `.prev` is left as it is.
    #[tokio::test]
    async fn the_sweep_asks_no_uid_without_an_account() {
        let (mut mac, outgoing) = converted_with_held_prevs().await;
        mac.accounts.remove(&502);
        sweep(&mut mac).await;
        assert_eq!(calls_of(&mac, &["blank-prev"]), ["blank-prev 501"]);
        prev_is_the_config(&mac, 501);
        assert_eq!(mac.real[&502].prev(), Some(outgoing[&502].clone()));
    }

    /// #4379, cell 20 — one row turned off by hand in root's file: the
    /// conversion's records stay, and so does the sweep.
    #[tokio::test]
    async fn the_sweep_runs_with_one_row_turned_off_by_hand() {
        let (mut mac, _) = converted_with_held_prevs().await;
        let mut root = mac.root_cfg();
        root.macos_one_row = false;
        mac.root.insert(RootFile::Config, toml_of(&root));
        sweep(&mut mac).await;
        assert_eq!(
            calls_of(&mac, &["blank-prev"]),
            ["blank-prev 501", "blank-prev 502"]
        );
        for uid in [501, 502] {
            prev_is_the_config(&mac, uid);
        }
    }

    /// #4379, cell 21 — after a revert that finished, root's tree holds no
    /// record: the sweep reads no `/Users`, starts no child, says nothing and
    /// changes nothing.
    #[tokio::test]
    async fn the_sweep_after_a_finished_revert_does_nothing() {
        let (mut mac, _) = converted_with_held_prevs().await;
        revert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        mac.said.clear();
        mac.users_read.set(0);
        let before = mac.files();
        let prevs: Vec<_> = [501, 502].map(|uid| mac.real[&uid].prev()).into();
        sweep(&mut mac).await;
        assert_eq!(mac.users_read.get(), 0);
        assert!(mac.calls.is_empty(), "{:?}", mac.calls);
        assert!(mac.said.is_empty(), "{}", mac.said());
        assert_eq!(mac.files(), before);
        let after: Vec<_> = [501, 502].map(|uid| mac.real[&uid].prev()).into();
        assert_eq!(after, prevs);
    }

    /// #4417 — a sweep planned before a revert, whose children run after the
    /// revert put each person's config back: every config is left as the
    /// revert wrote it, and so is each `.prev` beside it (the moved
    /// enrollment's, or one an earlier sweep replaced), and root's files are
    /// as the revert left them. The sweep writes no person's config, so it
    /// needs no order against a revert.
    #[tokio::test]
    async fn a_sweep_planned_before_a_revert_leaves_the_configs_the_revert_put_back() {
        for prevs in ["the moved enrollment's", "one an earlier sweep replaced"] {
            let (mut mac, outgoing) = converted_with_held_prevs().await;
            if prevs == "one an earlier sweep replaced" {
                sweep(&mut mac).await;
            }
            let planned = sweep_plan(&mut mac).expect("the conversion's records");
            revert_now(&mut mac).await.unwrap();
            let put_back = |mac: &Fake| [501, 502].map(|uid| mac.real[&uid].config());
            let given_back = [501, 502].map(|uid| Some(outgoing[&uid].clone()));
            assert_eq!(put_back(&mac), given_back, "{prevs}: the revert");
            let before = mac.files();
            let prevs_before = [501, 502].map(|uid| mac.real[&uid].prev());
            if prevs == "the moved enrollment's" {
                assert_eq!(
                    prevs_before, given_back,
                    "each .prev holds the outgoing config"
                );
            }
            mac.calls.clear();
            sweep_run(&mut mac, &planned).await;
            assert_eq!(
                calls_of(&mac, &["blank-prev"]),
                ["blank-prev 501", "blank-prev 502"],
                "{prevs}"
            );
            assert_eq!(put_back(&mac), given_back, "{prevs}: the configs");
            assert_eq!(mac.files(), before, "{prevs}: root's files and the homes");
            let prevs_after = [501, 502].map(|uid| mac.real[&uid].prev());
            assert_eq!(prevs_after, prevs_before, "{prevs}: each .prev");
        }
    }

    /// FR-155 P3 (M19) — a revert that finds an entry of `rekey.json`
    /// `requested` changes nothing, names that label and no other, and exits
    /// with an error. In every other state the revert runs, and `rekey.json`
    /// goes with root's records.
    #[tokio::test]
    async fn a_revert_waits_for_a_rekey_in_flight() {
        for entries in [
            vec![("contoso", "requested")],
            vec![("contoso", "requested"), ("fabrikam", "done")],
        ] {
            let mut mac = Fake::new(one_row_daemon);
            convert_now(&mut mac).await.unwrap();
            mac.root.insert(RootFile::Rekey, rekey_json(&entries));
            mac.calls.clear();
            let before = mac.files();
            let refused = revert_now(&mut mac)
                .await
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default();
            assert!(
                refused.contains("contoso") && refused.contains("roomler status"),
                "{entries:?}: the revert waits, and names the label: {refused:?}"
            );
            assert!(!refused.contains("fabrikam"), "{entries:?}: {refused}");
            assert!(!mac.wrote(), "{entries:?}: {:?}", mac.calls);
            assert_eq!(mac.files(), before, "{entries:?}");
        }
        for state in ["pending", "done", "refused", "moot"] {
            let mut mac = Fake::new(one_row_daemon);
            convert_now(&mut mac).await.unwrap();
            mac.root
                .insert(RootFile::Rekey, rekey_json(&[("contoso", state)]));
            let ran = revert_now(&mut mac).await;
            assert!(ran.is_ok(), "{state}: {ran:?}");
            for file in [RootFile::Rekey, RootFile::RootRecord, RootFile::Kept] {
                assert!(
                    !mac.root.contains_key(&file),
                    "{state}: {file:?} goes with root's records"
                );
            }
        }
    }

    /// FR-155 P3b (M79) — a `requested` entry whose enrollment root's file
    /// holds nowhere (a root verb took it, and stopped before its
    /// `rekey.json` write) holds no revert back: nothing can finish it. M19
    /// keeps the one root's file still holds.
    #[tokio::test]
    async fn a_requested_entry_root_holds_nowhere_does_not_hold_the_revert() {
        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.root
            .insert(RootFile::Rekey, rekey_json(&[("contoso", "requested")]));
        let mut root = mac.root_cfg();
        root.orgs.retain(|o| o.label != "contoso");
        mac.root.insert(
            RootFile::Config,
            toml::to_string(&root).unwrap().into_bytes(),
        );
        let ran = revert_now(&mut mac).await;
        assert!(ran.is_ok(), "the revert runs: {ran:?}");
    }

    /// FR-155 P3 — a `rekey.json` the revert cannot read refuses it before
    /// anything changes, and the line names the file: one that does not
    /// parse, one of another format, one with a field or a state this release
    /// does not know.
    #[tokio::test]
    async fn a_revert_refuses_a_rekey_record_it_cannot_read() {
        let done = || String::from_utf8(rekey_json(&[("contoso", "done")])).unwrap();
        let cases = [
            ("not JSON", "{".to_string()),
            (
                "another format",
                done().replacen(
                    &format!("\"v\": {RECORD_FORMAT}"),
                    &format!("\"v\": {}", RECORD_FORMAT + 1),
                    1,
                ),
            ),
            (
                "an unknown field",
                done().replacen("\"from_gen\"", "\"later\": 1, \"from_gen\"", 1),
            ),
            (
                "an unknown state",
                done().replacen("\"done\"", "\"later\"", 1),
            ),
        ];
        for (what, text) in cases {
            assert_ne!(text, done(), "{what}");
            let mut mac = Fake::new(one_row_daemon);
            convert_now(&mut mac).await.unwrap();
            mac.root.insert(RootFile::Rekey, text.into_bytes());
            mac.calls.clear();
            let before = mac.files();
            let refused = revert_now(&mut mac)
                .await
                .err()
                .map(|e| format!("{e:#}"))
                .unwrap_or_default();
            assert!(
                refused.contains("/etc/roomler/one-row/rekey.json")
                    && refused.contains("Nothing has changed"),
                "{what}: the revert is refused, naming the file: {refused:?}"
            );
            assert!(!mac.wrote(), "{what}: {:?}", mac.calls);
            assert_eq!(mac.files(), before, "{what}");
        }
    }

    /// FR-155 P3 — `--revert` removes `rekey.json` after root's other
    /// records: a stop at each of its removals leaves `rekey.json` wherever
    /// `root.json`, root's kept file or a uid folder is still there, and the
    /// run after removes every one of them. A person not given back keeps
    /// `rekey.json` with `root.json`, for the run again.
    #[tokio::test]
    async fn a_revert_removes_the_rekey_record_after_roots_other_records() {
        async fn converted() -> Fake {
            let mut mac = Fake::new(one_row_daemon);
            convert_now(&mut mac).await.unwrap();
            mac.root
                .insert(RootFile::Rekey, rekey_json(&[("contoso", "done")]));
            mac
        }
        fn records(mac: &Fake) -> bool {
            mac.root.contains_key(&RootFile::RootRecord)
                || mac.root.contains_key(&RootFile::Kept)
                || !mac.record_uids().unwrap().is_empty()
        }
        let mut stops = Vec::new();
        for n in 1..=64 {
            let mut mac = converted().await;
            mac.fault_at(n, Fault::Stop);
            let first = revert_now(&mut mac).await;
            let Some(at) = mac.faulted.clone() else {
                assert!(first.is_ok(), "the revert with no stop: {first:?}");
                break;
            };
            if !at.starts_with("remove") {
                continue;
            }
            assert!(
                !records(&mac) || mac.root.contains_key(&RootFile::Rekey),
                "stopped at {at}: root's records are there, and rekey.json with them"
            );
            mac.clear_fault();
            let again = revert_now(&mut mac).await;
            assert!(again.is_ok(), "stopped at {at}: the run after: {again:?}");
            assert!(
                !records(&mac) && !mac.root.contains_key(&RootFile::Rekey),
                "stopped at {at}: the run after removes root's records and rekey.json"
            );
            stops.push(at);
        }
        assert_eq!(
            stops.last().map(String::as_str),
            Some("remove Rekey"),
            "rekey.json is the last record removed: {stops:?}"
        );

        let mut mac = converted().await;
        mac.scripts.insert((501, "put-back"), Script::Exit(4));
        let failed = revert_now(&mut mac).await;
        assert!(failed.is_err(), "{failed:?}");
        for file in [RootFile::RootRecord, RootFile::Rekey] {
            assert!(
                mac.root.contains_key(&file),
                "{file:?} stays for the run again"
            );
        }
    }

    /// FR-155 P3-2 — the states of `rekey.json`'s entries, in order; none
    /// where it is not there.
    fn rekey_states(mac: &Fake) -> Vec<String> {
        mac.root
            .get(&RootFile::Rekey)
            .map(|bytes| {
                serde_json::from_slice::<RekeyRecord>(bytes)
                    .expect("rekey.json parses")
                    .entries
                    .iter()
                    .map(|e| {
                        serde_json::to_value(e.state)
                            .unwrap()
                            .as_str()
                            .unwrap()
                            .to_string()
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// FR-155 P3-2 — root's daemon's look before a connect attempt of
    /// `contoso`'s loop, with no live work and the switch as `enabled` says:
    /// how many requests it made. While root's file holds casey's `contoso`,
    /// its token is of generation 0.
    async fn rekey_look(mac: &mut Fake, enabled: bool) -> usize {
        use crate::credential_rotation::{self as cr, testing};
        let log = testing::Log::default();
        let named = cr::Named {
            label: "contoso".into(),
            server_url: SERVER.into(),
            tenant_id: "t2".into(),
            agent_id: "user-2".into(),
        };
        let held = mac.load_root().unwrap().orgs.iter().any(|o| {
            o.label == named.label
                && o.server_url == named.server_url
                && o.tenant_id == named.tenant_id
                && o.agent_id == named.agent_id
        });
        let g0 = testing::fresh(Some(0), "g0");
        let file = if held {
            vec![(named, g0.clone())]
        } else {
            Vec::new()
        };
        let tokens = testing::Tokens::holding(file, log.clone());
        let server = testing::Server::new(testing::fresh(Some(1), "g1"), Vec::new(), log);
        let slot = crate::token_slot::TokenSlot::new(g0);
        let mut carry = cr::Carry::new(cr::StatusCell::default());
        let env = cr::Env {
            records: mac,
            tokens: &tokens,
            server: &server,
            busy: crate::busy::Busy::IDLE,
            now_unix: testing::NOW,
            horizon: None,
            settings: cr::Settings {
                enabled,
                ..cr::Settings::default()
            },
        };
        cr::before_connect(&mut carry, "contoso", &slot, env).await;
        server.asked().len()
    }

    /// FR-155 P3-2 (M38, R1) — a revert begun is followed by no request: its
    /// first effect makes every `pending` entry `moot`, so after a revert
    /// stopped right after it, or at any later point, root's daemon's look
    /// asks nothing, with the switch on or off. The control: a revert stopped
    /// before that first effect changed nothing, and the look asks. The
    /// revert reads no switch; with no `rekey.json`, as a conversion run with
    /// the switch off leaves none, it writes none.
    #[tokio::test]
    async fn a_revert_begun_is_followed_by_no_request() {
        async fn converted() -> Fake {
            let mut mac = Fake::new(one_row_daemon);
            convert_now(&mut mac).await.unwrap();
            mac.root
                .insert(RootFile::Rekey, rekey_json(&[("contoso", "pending")]));
            mac.calls.clear();
            mac
        }

        let mut mac = converted().await;
        mac.fault_at(1, Fault::Stop);
        let stopped = revert_now(&mut mac).await;
        assert!(stopped.is_err(), "{stopped:?}");
        assert_eq!(
            mac.faulted.as_deref(),
            Some("replace Rekey"),
            "the revert's first effect: {:?}",
            mac.calls
        );
        mac.clear_fault();
        assert_eq!(rekey_states(&mac), ["pending"], "stopped before it");
        assert_eq!(
            rekey_look(&mut mac, true).await,
            1,
            "and root's daemon asks"
        );

        let mut stops = Vec::new();
        for n in 2..=64 {
            let mut mac = converted().await;
            mac.fault_at(n, Fault::Stop);
            let first = revert_now(&mut mac).await;
            let Some(at) = mac.faulted.clone() else {
                assert!(first.is_ok(), "the revert with no stop: {first:?}");
                assert!(rekey_states(&mac).is_empty(), "rekey.json goes");
                assert_eq!(rekey_look(&mut mac, true).await, 0);
                break;
            };
            mac.clear_fault();
            let states = rekey_states(&mac);
            assert!(
                !states.iter().any(|s| s == "pending"),
                "stopped at {at}: an entry is pending: {states:?}"
            );
            for enabled in [false, true] {
                assert_eq!(
                    rekey_look(&mut mac, enabled).await,
                    0,
                    "stopped at {at}, the switch {}: a request",
                    if enabled { "on" } else { "off" }
                );
            }
            stops.push(at);
        }
        assert!(!stops.is_empty(), "the revert has effects after its first");

        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        revert_now(&mut mac).await.unwrap();
        assert!(
            !mac.calls.iter().any(|c| c.contains("Rekey")),
            "no rekey.json, none written: {:?}",
            mac.calls
        );
    }

    /// FR-155 P3 — `rekey.json` is one of root's records: alone, or beside
    /// root's other records, a run again names it among the leftovers before
    /// anything changes, and `--revert` removes it.
    #[tokio::test]
    async fn a_run_again_names_the_rekey_record_among_the_leftovers() {
        let mut mac = Fake::new(one_row_daemon);
        let before = mac.files();
        mac.root
            .insert(RootFile::Rekey, rekey_json(&[("contoso", "moot")]));
        let refused = convert_now(&mut mac)
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        assert!(
            refused.contains("earlier migration")
                && refused.contains("/etc/roomler/one-row/rekey.json")
                && refused.contains("--revert"),
            "alone: {refused:?}"
        );
        assert!(!mac.wrote(), "{:?}", mac.calls);
        revert_now(&mut mac).await.unwrap();
        assert_eq!(mac.files(), before, "--revert removes it");

        let mut mac = Fake::new(one_row_daemon);
        convert_now(&mut mac).await.unwrap();
        mac.root
            .insert(RootFile::Rekey, rekey_json(&[("contoso", "done")]));
        mac.calls.clear();
        let refused = convert_now(&mut mac)
            .await
            .err()
            .map(|e| e.to_string())
            .unwrap_or_default();
        for name in [REKEY_NAME, "root.json"] {
            assert!(
                refused.contains(&format!("/etc/roomler/one-row/{name}")),
                "beside the records: {name}: {refused:?}"
            );
        }
        assert!(!mac.wrote(), "{:?}", mac.calls);
    }

    /// FR-155 P3 — the conversion and `--revert` hold the one-row lock from
    /// before their first effect to after their last. While another process
    /// holds it they wait; past [`LOCK_WITHIN`] they refuse, with nothing
    /// changed. A `--dry-run` takes no lock and never waits.
    #[tokio::test]
    async fn the_conversion_and_the_revert_hold_the_one_row_lock() {
        let mut mac = Fake::new(one_row_daemon);
        convert_main(&mut mac, false, |_| Ok(())).await.unwrap();
        assert_eq!(
            mac.lock_log,
            [
                ("taken", 0, Duration::ZERO),
                ("let go", mac.calls.len(), mac.clock)
            ],
            "the conversion: {:?}",
            mac.calls
        );
        mac.lock_log.clear();
        let (from, at) = (mac.calls.len(), mac.clock);
        revert_main(&mut mac, false, |_| Ok(())).await.unwrap();
        assert_eq!(
            mac.lock_log,
            [("taken", from, at), ("let go", mac.calls.len(), mac.clock)],
            "the revert: {:?}",
            mac.calls
        );

        let mut mac = Fake::new(one_row_daemon);
        mac.lock_elsewhere_until = Some(Duration::from_secs(10));
        convert_main(&mut mac, false, |_| Ok(())).await.unwrap();
        let taken = mac.lock_log.first().copied();
        assert!(
            taken.is_some_and(|(what, calls, at)| what == "taken"
                && calls == 0
                && at >= Duration::from_secs(10)
                && at < LOCK_WITHIN),
            "the conversion waits for the lock, then goes on: {taken:?}"
        );
        assert!(mac.root.contains_key(&RootFile::RootRecord));

        for revert in [false, true] {
            let mut mac = Fake::new(one_row_daemon);
            if revert {
                convert_now(&mut mac).await.unwrap();
                mac.calls.clear();
            }
            let (before, start) = (mac.files(), mac.clock);
            mac.lock_elsewhere_until = Some(Duration::MAX);
            let run = if revert {
                revert_main(&mut mac, false, |_| Ok(())).await
            } else {
                convert_main(&mut mac, false, |_| Ok(())).await
            };
            let refused = run.err().map(|e| format!("{e:#}")).unwrap_or_default();
            assert!(
                refused.contains(ONE_ROW_LOCK) && refused.contains("Nothing has changed"),
                "revert {revert}: refused past the bound: {refused:?}"
            );
            assert!(
                mac.clock >= start + LOCK_WITHIN,
                "revert {revert}: it waited {:?}",
                mac.clock - start
            );
            assert!(!mac.wrote(), "revert {revert}: {:?}", mac.calls);
            assert_eq!(mac.files(), before, "revert {revert}");
            assert!(mac.lock_log.is_empty(), "revert {revert}");
        }

        let mut mac = Fake::new(one_row_daemon);
        mac.lock_elsewhere_until = Some(Duration::MAX);
        convert_main(&mut mac, true, |_| Ok(())).await.unwrap();
        assert!(mac.said().contains("--dry-run: nothing has changed"));
        convert_now(&mut mac).await.unwrap();
        mac.calls.clear();
        revert_main(&mut mac, true, |_| Ok(())).await.unwrap();
        assert!(mac.said().contains("--dry-run: nothing has changed"));
        assert!(!mac.wrote(), "{:?}", mac.calls);
        assert!(mac.lock_log.is_empty(), "{:?}", mac.lock_log);
    }

    /// FR-155 P3b, M82 — a conversion or a `--revert` refused for the
    /// one-row lock names every kind of run that takes it: another
    /// `roomlerd one-row` run or its `--revert`, a root `roomlerd` verb, and
    /// a write of root's daemon. It says that nothing has changed, and to run
    /// it again once the lock is free.
    #[tokio::test]
    async fn a_run_refused_for_the_lock_names_every_kind_of_run_that_takes_it() {
        for revert in [false, true] {
            let mut mac = Fake::new(one_row_daemon);
            if revert {
                convert_now(&mut mac).await.unwrap();
                mac.calls.clear();
            }
            mac.lock_elsewhere_until = Some(Duration::MAX);
            let run = if revert {
                revert_main(&mut mac, false, |_| Ok(())).await
            } else {
                convert_main(&mut mac, false, |_| Ok(())).await
            };
            let refused = run.err().map(|e| format!("{e:#}")).unwrap_or_default();
            for words in [
                "another `roomlerd one-row` run or its `--revert`",
                "a root `roomlerd` verb",
                "a write of root's daemon",
                ONE_ROW_LOCK,
                "Nothing has changed",
                "run this again once it is free",
            ] {
                assert!(
                    refused.contains(words),
                    "revert {revert}: {words:?} in {refused:?}"
                );
            }
        }
    }

    /// FR-155 P3 — `rekey.json` is one of root's records, never a stray the
    /// revert clears first; a temporary file of it is a stray.
    #[test]
    fn the_records_listing_takes_rekey_json_for_a_record() {
        assert_eq!(record_name(REKEY_NAME, false), RecordName::Record);
        assert_eq!(record_name("root.json", false), RecordName::Record);
        assert_eq!(record_name(".rekey.json.tmp", false), RecordName::Stray);
        assert_eq!(record_name("501", true), RecordName::Uid(501));
        assert_eq!(record_name("501", false), RecordName::Stray);
        assert_eq!(record_name("0501", true), RecordName::Stray);
    }

    /// FR-155 P3 — a rotation key is a secret: no `Debug` of the record, of
    /// an entry or of the key shows it.
    #[test]
    fn a_rotation_key_never_shows_in_debug() {
        let record: RekeyRecord =
            serde_json::from_slice(&rekey_json(&[("contoso", "requested")])).unwrap();
        let key = record.entries[0].rotation_key.clone();
        assert_eq!(key.as_ref().map(RotationKey::as_str), Some(KEY));
        for shown in [
            format!("{record:?}"),
            format!("{:?}", record.entries[0]),
            format!("{key:?}"),
        ] {
            assert!(
                !shown.contains(KEY) && shown.contains("<redacted>"),
                "{shown}"
            );
        }
    }

    /// FR-155 P3-4 — a token as the server mints one: of generation `g`, far
    /// from its renewal, named `name`.
    fn minted(g: u32, name: &str) -> String {
        crate::credential_rotation::testing::fresh(Some(g), name)
    }

    /// FR-155 P3-4 — casey's and dana's Mac, whose moved orgs carry tokens as
    /// the server mints them: `contoso` of generation 0, `fabrikam` of 2.
    /// Root's daemon reports `credentials` as P3-2's does.
    fn rekey_mac() -> Fake {
        let mut theirs = casey();
        theirs.orgs[0].agent_token = minted(0, "contoso-g0");
        let mut hers = dana();
        hers.orgs[0].agent_token = minted(2, "fabrikam-g2");
        let mut mac = Fake::new(two_moved_daemon)
            .with_dana()
            .with_config(501, &theirs)
            .with_config(503, &hers);
        mac.reports_credentials = true;
        mac
    }

    /// FR-155 P3-4 — [`one_row_daemon`], with each person's primary and
    /// `[[orgs]]` entry moved.
    fn four_moved_daemon(kicks: u32) -> NodeStatus {
        match kicks {
            1 => status(
                true,
                Some(worker(true, true, Some(&["screen-capture", "input"]))),
                &[
                    ("third", true),
                    ("roomler-example", true),
                    ("contoso", true),
                    ("roomler-example-2", true),
                    ("fabrikam", true),
                ],
            ),
            _ => one_row_daemon(kicks),
        }
    }

    /// FR-155 P3-4 — the conversion as the command runs it, the one-row lock
    /// included.
    async fn convert_locked(mac: &mut Fake) -> Result<()> {
        convert_main(mac, false, |_| Ok(())).await
    }

    /// FR-155 P3-4 — what the run said once it had let go of the one-row lock.
    fn after_the_wait(mac: &Fake) -> Vec<String> {
        let from = mac
            .said_at_let_go
            .first()
            .copied()
            .unwrap_or(mac.said.len());
        mac.said[from..].to_vec()
    }

    /// FR-155 P3-4 — the line, once the run had let go of the lock, that
    /// names `label`.
    fn line_of(mac: &Fake, label: &str) -> String {
        let named = format!("`{label}`: ");
        let line = after_the_wait(mac)
            .into_iter()
            .find(|l| l.starts_with(&named));
        assert!(
            line.is_some(),
            "no line after the wait names {label}: {:#?}",
            mac.said
        );
        line.unwrap_or_default()
    }

    /// FR-155 P3-4 — `rekey.json` as root's tree holds it.
    fn rekey_record_of(mac: &Fake) -> RekeyRecord {
        serde_json::from_slice(mac.root.get(&RootFile::Rekey).expect("rekey.json is there"))
            .expect("rekey.json parses as P3-2's record")
    }

    /// FR-155 P3-4 — the labels of `rekey.json`'s entries, in order; none
    /// where it is not there.
    fn rekey_labels(mac: &Fake) -> Vec<String> {
        mac.root
            .get(&RootFile::Rekey)
            .map(|bytes| {
                serde_json::from_slice::<RekeyRecord>(bytes)
                    .expect("rekey.json parses")
                    .entries
                    .into_iter()
                    .map(|e| e.label)
                    .collect()
            })
            .unwrap_or_default()
    }

    /// FR-155 P3-4 — the clock from the let-go of the lock to the run's end.
    fn waited(mac: &Fake) -> Duration {
        let at = mac
            .lock_log
            .iter()
            .find(|(what, _, _)| *what == "let go")
            .map(|(_, _, at)| *at)
            .expect("the lock is let go");
        mac.clock - at
    }

    /// FR-155 P3-4 (M7) — two people, each with a primary and an `[[orgs]]`
    /// entry that move: `rekey.json` lists every moved label as `pending`,
    /// each named as root's file names it after the move, with its token's
    /// generation and no rotation key, and it is written before root's file.
    /// A moved primary is named after its server; root's own primary and orgs
    /// are never in it.
    #[tokio::test]
    async fn a_conversion_records_each_moved_enrollment_before_roots_file() {
        let mut theirs = cfg("t21", "user-21", &minted(0, "casey-g0"));
        theirs
            .orgs
            .push(org("contoso", "t2", "user-2", &minted(1, "contoso-g1")));
        let mut hers = cfg("t31", "user-31", &minted(3, "dana-g3"));
        hers.orgs
            .push(org("fabrikam", "t5", "user-5", &minted(0, "fabrikam-g0")));
        let mut mac = Fake::new(four_moved_daemon)
            .with_dana()
            .with_config(501, &theirs)
            .with_config(503, &hers);
        mac.reports_credentials = true;
        convert_locked(&mut mac).await.unwrap();

        let written = mac.calls.iter().position(|c| c == "replace Rekey");
        let saved = mac.calls.iter().position(|c| c == "save root");
        assert!(
            written.is_some() && written < saved,
            "rekey.json, then root's file: {:?}",
            mac.calls
        );
        let record = rekey_record_of(&mac);
        assert_eq!(record.v, RECORD_FORMAT);
        let named: Vec<(&str, u32)> = record
            .entries
            .iter()
            .map(|e| (e.label.as_str(), e.from_gen))
            .collect();
        assert_eq!(
            named,
            [
                ("roomler-example", 0),
                ("contoso", 1),
                ("roomler-example-2", 3),
                ("fabrikam", 0)
            ],
            "every moved label, a moved primary named after its server"
        );
        let root_now = mac.root_cfg();
        for e in &record.entries {
            assert_eq!(e.state, RekeyState::Pending, "{}", e.label);
            assert!(
                e.rotation_key.is_none(),
                "{}: no key before root's daemon asks",
                e.label
            );
            let held = root_now
                .find_org(&e.label)
                .unwrap_or_else(|| panic!("{} is one of root's [[orgs]]", e.label));
            assert_eq!(
                (&e.server_url, &e.tenant_id, &e.agent_id),
                (&held.server_url, &held.tenant_id, &held.agent_id),
                "{}: named as root's file names it",
                e.label
            );
        }
        assert!(
            !record.entries.iter().any(|e| e.label == PRIMARY_ORG_LABEL
                || e.label == "third"
                || e.agent_id == root_now.agent_id),
            "root's own enrollments are never in it: {record:?}"
        );
    }

    /// FR-155 P3-4 (M8) — the verify fails and the undo runs: no `rekey.json`
    /// remains, though the run wrote one.
    #[tokio::test]
    async fn an_undone_conversion_leaves_nothing_to_rekey() {
        let mut mac = rekey_mac();
        mac.daemon = no_grant_daemon;
        let undone = convert_locked(&mut mac).await;
        assert!(undone.is_err(), "the verify fails: {undone:?}");
        assert!(
            mac.calls.iter().any(|c| c == "replace Rekey"),
            "the run wrote rekey.json: {:?}",
            mac.calls
        );
        assert!(
            !mac.root.contains_key(&RootFile::Rekey),
            "no rekey.json remains: {}",
            mac.said()
        );
    }

    /// FR-155 P3-4 (M14) — the description before the confirm and the report
    /// name new credentials for each moved label, and the line after the wait
    /// names what is true: in place once root's daemon has them; where they
    /// are pending (live work holds them, or the server has not given them,
    /// a 404 among its answers), that they come once the server gives them
    /// and once that work ends, and never that they are in place.
    #[tokio::test]
    async fn the_report_names_new_credentials() {
        for finished in [true, false] {
            let mut mac = rekey_mac();
            if finished {
                mac.daemon_rekeys = Some((
                    1,
                    vec![
                        ("contoso", RekeyState::Done),
                        ("fabrikam", RekeyState::Done),
                    ],
                ));
            }
            convert_locked(&mut mac).await.unwrap();
            let kept = mac
                .said
                .iter()
                .position(|l| l.starts_with("kept: "))
                .expect("the apply's first line");
            let described = &mac.said[..kept];
            let connected = mac
                .said
                .iter()
                .position(|l| l.starts_with("one row: the root half is connected"))
                .expect("the report");
            let reported = &mac.said[connected..mac.said_at_let_go[0]];
            for label in ["contoso", "fabrikam"] {
                assert!(
                    described
                        .windows(2)
                        .any(|w| w[0].contains(&format!("as `{label}`"))
                            && w[1].contains("new credentials")),
                    "finished {finished}: the description names new credentials for {label}: \
                     {described:#?}"
                );
                assert!(
                    reported.iter().any(
                        |l| l.contains("new credentials") && l.contains(&format!("`{label}`"))
                    ),
                    "finished {finished}: the report names new credentials for {label}: \
                     {reported:#?}"
                );
                let line = line_of(&mac, label);
                if finished {
                    assert_eq!(line, format!("`{label}`: new credentials, in place"));
                } else {
                    assert!(
                        line.contains("new credentials pending")
                            && line.contains("once the server gives them")
                            && line.contains("once that work ends")
                            && !line.contains("in place"),
                        "{line}"
                    );
                }
            }
        }
    }

    /// FR-155 P3-4 (M39) — `ROOMLERD_CREDENTIAL_ROTATION=0`: the conversion
    /// writes no `rekey.json`, and its effects are a conversion's before P3.
    /// Against the same conversion with the switch on: the same calls less the
    /// record's write and the wait's reads, the same files less the record, the
    /// same lines less those of new credentials, and no wait. The control:
    /// with the switch on, the record is written.
    #[tokio::test]
    async fn a_conversion_with_the_switch_off_writes_no_rekey_record() {
        async fn converted(on: bool) -> Fake {
            let mut mac = rekey_mac();
            mac.rekey = on;
            mac.daemon_rekeys = Some((
                0,
                vec![
                    ("contoso", RekeyState::Done),
                    ("fabrikam", RekeyState::Done),
                ],
            ));
            convert_locked(&mut mac).await.unwrap();
            mac
        }
        let on = converted(true).await;
        let off = converted(false).await;
        assert!(
            on.root.contains_key(&RootFile::Rekey),
            "the control: with the switch on, rekey.json is written"
        );
        assert!(!off.root.contains_key(&RootFile::Rekey));
        assert!(
            !off.calls.iter().any(|c| c.contains("Rekey")),
            "{:?}",
            off.calls
        );
        let let_go = |m: &Fake| {
            m.lock_log
                .iter()
                .find(|(what, _, _)| *what == "let go")
                .map(|(_, calls, _)| *calls)
                .expect("the lock is let go")
        };
        let before_p3: Vec<&String> = on.calls[..let_go(&on)]
            .iter()
            .filter(|c| *c != "replace Rekey")
            .collect();
        assert_eq!(
            off.calls.iter().collect::<Vec<_>>(),
            before_p3,
            "the same calls"
        );
        assert_eq!(let_go(&off), off.calls.len(), "no read after the let-go");
        assert_eq!(off.homes, on.homes, "the same homes");
        let records: Vec<&RootFile> = on.root.keys().filter(|f| **f != RootFile::Rekey).collect();
        assert_eq!(off.root.keys().collect::<Vec<_>>(), records);
        assert_eq!(
            off.root[&RootFile::Config],
            on.root[&RootFile::Config],
            "root's file"
        );
        let words: Vec<&String> = on
            .said
            .iter()
            .filter(|l| !l.contains("new credentials"))
            .collect();
        assert_eq!(
            off.said.iter().collect::<Vec<_>>(),
            words,
            "the same lines, less those of new credentials"
        );
    }

    /// FR-155 P3-4 (M50) — an error at each effect of a conversion that
    /// re-keys: wherever the undo runs, no `rekey.json` remains, and such
    /// errors fall at its write and past it.
    #[tokio::test]
    async fn an_undo_at_any_point_of_the_conversion_leaves_no_rekey_record() {
        let mut past_the_write = Vec::new();
        for n in 1..=48 {
            let mut mac = rekey_mac();
            mac.fault_at(n, Fault::Fail);
            let run = convert_locked(&mut mac).await;
            let Some(at) = mac.faulted.clone() else {
                assert!(run.is_ok(), "no error fell: {run:?}");
                break;
            };
            if run.is_err() {
                assert!(
                    !mac.root.contains_key(&RootFile::Rekey),
                    "an error at {at}, then the undo: rekey.json remains: {}",
                    mac.said()
                );
                if at == "replace Rekey" || mac.calls.iter().any(|c| c == "replace Rekey") {
                    past_the_write.push(at);
                }
            }
        }
        for at in ["replace Rekey", "save root", "kickstart"] {
            assert!(
                past_the_write.iter().any(|p| p == at),
                "an error at {at}: {past_the_write:?}"
            );
        }
    }

    /// FR-155 P3-4 (M51) — a stop at each effect of a conversion that
    /// re-keys, as at a kill or a power loss: before the record's write no
    /// `rekey.json`; past it, every planned label `pending` with no rotation
    /// key, for root's daemon to re-key from; and `--revert` after the stop
    /// runs to its end and leaves none.
    #[tokio::test]
    async fn a_conversion_stopped_at_any_point_leaves_the_rekey_record_only_past_its_write() {
        let mut past = Vec::new();
        for n in 1..=48 {
            let mut mac = rekey_mac();
            mac.fault_at(n, Fault::Stop);
            let run = convert_locked(&mut mac).await;
            let Some(at) = mac.faulted.clone() else {
                assert!(run.is_ok(), "no stop fell: {run:?}");
                break;
            };
            mac.clear_fault();
            let written = mac.calls.iter().any(|c| c == "replace Rekey");
            let Some(bytes) = mac.root.get(&RootFile::Rekey) else {
                assert!(!written, "stopped at {at}: written, and not there");
                continue;
            };
            let record: RekeyRecord = serde_json::from_slice(bytes).expect("rekey.json parses");
            let entries: Vec<(&str, RekeyState, bool)> = record
                .entries
                .iter()
                .map(|e| (e.label.as_str(), e.state, e.rotation_key.is_some()))
                .collect();
            assert_eq!(
                entries,
                [
                    ("contoso", RekeyState::Pending, false),
                    ("fabrikam", RekeyState::Pending, false)
                ],
                "stopped at {at}"
            );
            let again = revert_now(&mut mac).await;
            assert!(
                again.is_ok(),
                "stopped at {at}: the revert after it: {again:?}\n{}",
                mac.said()
            );
            assert!(
                !mac.root.contains_key(&RootFile::Rekey),
                "stopped at {at}: the revert leaves none"
            );
            past.push(at);
        }
        assert!(
            past.iter().any(|at| at == "save root"),
            "stops past the write: {past:?}"
        );
    }

    /// FR-155 P3-4 (M52) — a re-key still pending never undoes a conversion:
    /// with root's daemon not finishing it, and with `Status` not answering
    /// once the report is said, the conversion succeeds, root's file and
    /// records stay converted, `rekey.json` stays `pending`, and the line
    /// after the wait says so.
    #[tokio::test]
    async fn a_pending_rekey_never_undoes_a_conversion() {
        for down in [false, true] {
            let mut mac = rekey_mac();
            mac.status_down_unlocked = down;
            let run = convert_locked(&mut mac).await;
            assert!(run.is_ok(), "Status down {down}: {run:?}");
            let root_now = mac.root_cfg();
            assert!(
                root_now.macos_one_row
                    && root_now.find_org("contoso").is_some()
                    && root_now.find_org("fabrikam").is_some(),
                "Status down {down}: root's file stays converted"
            );
            for file in [RootFile::Kept, RootFile::RootRecord] {
                assert!(
                    mac.root.contains_key(&file),
                    "Status down {down}: {file:?} stays"
                );
            }
            assert_eq!(
                rekey_states(&mac),
                ["pending", "pending"],
                "Status down {down}"
            );
            assert!(
                !mac.said().contains("putting back"),
                "Status down {down}: {}",
                mac.said()
            );
            for label in ["contoso", "fabrikam"] {
                let line = line_of(&mac, label);
                assert!(
                    line.contains("new credentials pending") && !line.contains("in place"),
                    "Status down {down}: {line}"
                );
            }
        }
    }

    /// FR-155 P3-4 (M53) — the conversion holds the one-row lock from before
    /// its Read to its report, and lets go of it before the wait: after the
    /// report's line of new credentials, with nothing but the wait's `Status`
    /// reads after it, so root's daemon's look takes it during the wait.
    #[tokio::test]
    async fn the_one_row_lock_is_let_go_after_the_report_and_before_the_wait() {
        let mut mac = rekey_mac();
        mac.daemon_rekeys = Some((
            0,
            vec![
                ("contoso", RekeyState::Done),
                ("fabrikam", RekeyState::Done),
            ],
        ));
        convert_locked(&mut mac).await.unwrap();
        assert_eq!(
            mac.lock_log.len(),
            2,
            "taken once, let go once: {:?}",
            mac.lock_log
        );
        let ((taken, from, _), (let_go, calls_at, _)) = (mac.lock_log[0], mac.lock_log[1]);
        assert_eq!((taken, from, let_go), ("taken", 0, "let go"));
        let reported = mac
            .said
            .iter()
            .position(|l| l.starts_with("new credentials pending for"));
        assert!(
            reported.is_some_and(|r| r < mac.said_at_let_go[0]),
            "the report's line of new credentials, then the let-go: {:#?}",
            mac.said
        );
        let lines = after_the_wait(&mac);
        assert!(
            !lines.is_empty() && lines.iter().all(|l| l.starts_with('`')),
            "only the lines after the wait follow: {lines:#?}"
        );
        let reads = &mac.calls[calls_at..];
        assert!(
            !reads.is_empty() && reads.iter().all(|c| c.starts_with("status: ")),
            "only the wait's reads after the let-go: {reads:?}"
        );
        assert_eq!(
            rekey_states(&mac),
            ["done", "done"],
            "root's daemon took the lock during the wait"
        );
    }

    /// FR-155 P3-4 (M54) — the wait reads `Status` every 500 ms from the
    /// let-go of the lock, and ends at the read on which each label reads
    /// `current` or `rekey_refused`. With one that stays `rekey_pending` it
    /// lasts 90 s at most: no read starts that its own bound
    /// ([`STATUS_WITHIN`], 5 s) could carry past the 90 s, and the wait ends
    /// no sooner than that makes it, also where each read takes its full
    /// bound.
    #[tokio::test]
    async fn the_wait_ends_once_each_label_reads_current_and_lasts_90_s_at_most() {
        // Within the 90 s, and over only where the read after one more poll
        // could carry the wait past them.
        fn bounded(took: Duration) -> bool {
            took <= REKEY_WITHIN && took + POLL + STATUS_WITHIN > REKEY_WITHIN
        }
        let mut mac = rekey_mac();
        mac.daemon_rekeys = Some((
            4,
            vec![
                ("contoso", RekeyState::Done),
                ("fabrikam", RekeyState::Refused),
            ],
        ));
        convert_locked(&mut mac).await.unwrap();
        assert_eq!(
            (waited(&mac), mac.unlocked_reads),
            (POLL * 4, 5),
            "it ends at the fifth read, the first with both settled"
        );

        let mut mac = rekey_mac();
        mac.daemon_rekeys = Some((0, vec![("contoso", RekeyState::Done)]));
        convert_locked(&mut mac).await.unwrap();
        let took = waited(&mac);
        assert!(bounded(took), "fabrikam stays pending: {took:?}");
        assert_eq!(rekey_states(&mac), ["done", "pending"]);

        // Each read of the wait takes its full bound, as one the daemon does
        // not answer within it: the wait still ends within 90 s.
        let mut mac = rekey_mac();
        mac.wait_read_takes = STATUS_WITHIN;
        mac.status_down_unlocked = true;
        convert_locked(&mut mac).await.unwrap();
        let took = waited(&mac);
        assert!(bounded(took), "each read takes {STATUS_WITHIN:?}: {took:?}");
    }

    /// FR-155 P3-4 (M55) — the line after the wait names, for each label,
    /// what `rekey.json` and the last word of `Status` say: in place only for
    /// `done`; the server's refusal; pending, root's daemon carrying it;
    /// pending and not reported (a record its loop cannot read, a daemon
    /// before P3-2); `Status` not answering, whose last word is then the
    /// verify's; and an entry made `moot` meanwhile, which is no new
    /// credentials although `Status` reads `current` for it.
    #[tokio::test]
    async fn the_last_line_names_what_is_true_for_each_label() {
        const IN_PLACE: &str = "new credentials, in place";
        const REFUSED: &str = "the server refused new credentials";
        const CARRIED: &str = "root's daemon finishes them once the server gives them";
        const UNREPORTED: &str = "root's daemon has not reported on them";
        const NOT_SHOWN: &str = "rekey.json does not show new credentials for it";
        struct Case {
            looks: Vec<(&'static str, RekeyState)>,
            silent: Vec<&'static str>,
            reports: bool,
            down: bool,
            want: [(&'static str, &'static str); 2],
        }
        let cases = [
            Case {
                looks: vec![
                    ("contoso", RekeyState::Done),
                    ("fabrikam", RekeyState::Refused),
                ],
                silent: Vec::new(),
                reports: true,
                down: false,
                want: [("contoso", IN_PLACE), ("fabrikam", REFUSED)],
            },
            Case {
                looks: Vec::new(),
                silent: vec!["fabrikam"],
                reports: true,
                down: false,
                want: [("contoso", CARRIED), ("fabrikam", UNREPORTED)],
            },
            Case {
                looks: Vec::new(),
                silent: Vec::new(),
                reports: false,
                down: false,
                want: [("contoso", UNREPORTED), ("fabrikam", UNREPORTED)],
            },
            Case {
                looks: Vec::new(),
                silent: Vec::new(),
                reports: true,
                down: true,
                want: [("contoso", CARRIED), ("fabrikam", CARRIED)],
            },
            Case {
                looks: vec![
                    ("contoso", RekeyState::Moot),
                    ("fabrikam", RekeyState::Done),
                ],
                silent: Vec::new(),
                reports: true,
                down: false,
                want: [("contoso", NOT_SHOWN), ("fabrikam", IN_PLACE)],
            },
        ];
        for (i, case) in cases.into_iter().enumerate() {
            let mut mac = rekey_mac();
            mac.daemon_rekeys = Some((0, case.looks));
            mac.silent = case.silent;
            mac.reports_credentials = case.reports;
            mac.status_down_unlocked = case.down;
            convert_locked(&mut mac).await.unwrap();
            for (label, want) in case.want {
                let line = line_of(&mac, label);
                assert!(line.contains(want), "case {i}: {label}: {line}");
                assert_eq!(
                    line.contains("in place"),
                    want == IN_PLACE,
                    "case {i}: {label}: {line}"
                );
            }
        }
    }

    /// FR-155 P3-4 (M56) — the record the conversion wrote is the one root's
    /// daemon carries: P3-2's own look before `contoso`'s next connect, with
    /// no live work and a server that answers, asks once with the token
    /// root's file holds, saves the next generation's and writes `done`;
    /// `fabrikam`'s entry stays as it was.
    #[tokio::test]
    async fn root_daemons_look_finishes_what_the_conversion_recorded() {
        use crate::credential_rotation::{self as cr, testing};
        let mut mac = rekey_mac();
        convert_locked(&mut mac).await.unwrap();
        let held = mac
            .root_cfg()
            .find_org("contoso")
            .cloned()
            .expect("root's file holds contoso");
        let named = cr::Named {
            label: held.label.clone(),
            server_url: held.server_url.clone(),
            tenant_id: held.tenant_id.clone(),
            agent_id: held.agent_id.clone(),
        };
        let log = testing::Log::default();
        let tokens = testing::Tokens::holding(vec![(named, held.agent_token.clone())], log.clone());
        let server = testing::Server::new(testing::fresh(Some(1), "contoso-g1"), Vec::new(), log);
        let slot = crate::token_slot::TokenSlot::new(held.agent_token.clone());
        let mut carry = cr::Carry::new(cr::StatusCell::default());
        let env = cr::Env {
            records: &mut mac,
            tokens: &tokens,
            server: &server,
            busy: crate::busy::Busy::IDLE,
            now_unix: testing::NOW,
            horizon: None,
            settings: cr::Settings::default(),
        };
        cr::before_connect(&mut carry, "contoso", &slot, env).await;
        let asked: Vec<String> = server.asked().into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            asked,
            std::slice::from_ref(&held.agent_token),
            "one request, with root's file's token"
        );
        assert_eq!(rekey_states(&mac), ["done", "pending"]);
        assert_eq!(
            tokens
                .token_of("contoso")
                .map(|t| testing::name_of(&t))
                .as_deref(),
            Some("contoso-g1")
        );
        assert_eq!(carry.status.get(), Some(Credentials::Current));
    }

    /// FR-155 P3-4 (M57) — of two moved labels, the one whose token carries
    /// no generation this release reads, which no token the server mints
    /// does, gets no entry and the words before P3; the other is recorded and
    /// named.
    #[tokio::test]
    async fn a_moved_token_whose_generation_does_not_read_gets_no_entry() {
        let mut theirs = casey();
        theirs.orgs[0].agent_token = minted(0, "contoso-g0");
        // dana's `fabrikam` keeps `dana-token-5`, which is no JWT.
        let mut mac = Fake::new(two_moved_daemon)
            .with_dana()
            .with_config(501, &theirs);
        mac.reports_credentials = true;
        mac.daemon_rekeys = Some((0, vec![("contoso", RekeyState::Done)]));
        convert_locked(&mut mac).await.unwrap();
        assert_eq!(rekey_labels(&mac), ["contoso"]);
        assert_eq!(
            line_of(&mac, "contoso"),
            "`contoso`: new credentials, in place"
        );
        let moved = mac
            .said
            .iter()
            .position(|l| l.contains("as `fabrikam`"))
            .expect("fabrikam's move is described");
        assert_eq!(
            mac.said[moved],
            "    moved: into the root's [[orgs]] as `fabrikam`, its token and WireGuard key \
             unchanged. It keeps its row"
        );
        assert!(
            !mac.said
                .iter()
                .any(|l| l.contains("`fabrikam`") && l.contains("new credentials")),
            "{:#?}",
            mac.said
        );
    }

    /// FR-155 P4 — both of a start's switches on.
    const ON: existing::Switches = existing::Switches {
        existing: true,
        rotation: true,
    };

    /// FR-155 P4 — casey's and dana's Mac as a conversion before P3 left it:
    /// [`rekey_mac`]'s, converted with the re-key's switch at 0, so with no
    /// `rekey.json`. Root's own tokens are as the server mints them, so only
    /// a rule or a check keeps `third` out. Each person's kept config is
    /// there (rule 1).
    async fn converted_earlier() -> Fake {
        let mut roots = root();
        roots.agent_token = minted(0, "root-g0");
        roots.orgs[0].agent_token = minted(0, "third-g0");
        let mut mac = rekey_mac();
        mac.root.insert(RootFile::Config, toml_of(&roots));
        mac.rekey = false;
        convert_locked(&mut mac).await.unwrap();
        mac.rekey = true;
        assert!(
            !mac.root.contains_key(&RootFile::Rekey),
            "converted as before P3"
        );
        let labels: Vec<String> = mac.root_cfg().orgs.into_iter().map(|o| o.label).collect();
        assert_eq!(labels, ["third", "contoso", "fabrikam"]);
        mac.calls.clear();
        mac.said.clear();
        mac
    }

    /// FR-155 P4 — the same Mac with rule 2's record alone: root's kept file,
    /// and no person's kept config.
    async fn converted_earlier_by_roots_kept_file() -> Fake {
        let mut mac = converted_earlier().await;
        mac.root.retain(|f, _| {
            !matches!(
                f,
                RootFile::Person {
                    part: Part::Config,
                    ..
                }
            )
        });
        mac
    }

    /// FR-155 P4 — root's daemon's start over `lock`, its gate from now.
    async fn start(mac: &mut Fake, lock: &write::testing::FakeLock, on: existing::Switches) {
        existing::at_start(mac, lock, on, existing::gate()).await;
    }

    /// FR-155 P4 — a lock whose log is the fake Mac's too, so a write is in
    /// order with the lock's takes and lets-go.
    fn lock_of(mac: &mut Fake) -> std::sync::Arc<write::testing::FakeLock> {
        let lock = write::testing::FakeLock::new();
        mac.events = Some(lock.log.clone());
        lock
    }

    /// FR-155 P4 — the line a start says when it records nothing.
    fn nothing_said(why: &str) -> String {
        format!("root's daemon's start recorded no new credentials: {why}")
    }

    /// FR-155 P4 — the line a start says when `rekey.json` is there.
    fn decided_said() -> String {
        nothing_said(
            "/etc/roomler/one-row/rekey.json is there, so what each moved enrollment gets was \
             decided before",
        )
    }

    /// FR-155 P4 — the line a start says of each label it recorded.
    fn recorded_said(label: &str, why: &str) -> String {
        format!(
            "`{label}`: new credentials pending, recorded in /etc/roomler/one-row/rekey.json at \
             root's daemon's start, as root's records name it moved: {why}"
        )
    }

    /// FR-155 P4 — the line a start says of a named label it left out.
    fn left_out_said(label: &str, why: &str) -> String {
        format!("`{label}`: not recorded for new credentials at root's daemon's start: {why}")
    }

    /// FR-155 P4 (M20) — a Mac converted before P3, with no `rekey.json`:
    /// after the clean-run gate, one `pending` entry for each moved label, by
    /// rule 1 (each person's kept config) and by rule 2 (root's kept file
    /// alone), named as root's `[[orgs]]` names it, with no rotation key and
    /// its token's generation; never `third`, which root held before the
    /// conversion, nor root's primary. The record is written once, under the
    /// one-row lock, and nothing else changes; a line names each label and
    /// what names it moved. A second start changes nothing, and neither does
    /// one once root's daemon has finished the entries.
    #[tokio::test(start_paused = true)]
    async fn a_mac_converted_earlier_records_its_moved_enrollments_once() {
        for rule in [1, 2] {
            let mut mac = match rule {
                1 => converted_earlier().await,
                _ => converted_earlier_by_roots_kept_file().await,
            };
            let before = mac.files();
            let lock = lock_of(&mut mac);
            start(&mut mac, &lock, ON).await;
            let record = rekey_record_of(&mac);
            assert_eq!(record.v, RECORD_FORMAT);
            let entries: Vec<_> = record
                .entries
                .iter()
                .map(|e| {
                    (
                        e.label.as_str(),
                        e.server_url.as_str(),
                        e.tenant_id.as_str(),
                        e.agent_id.as_str(),
                        e.from_gen,
                        e.state,
                        e.rotation_key.is_none(),
                        e.release.as_str(),
                    )
                })
                .collect();
            let release = crate::one_row_home::VERSION;
            assert_eq!(
                entries,
                [
                    (
                        "contoso",
                        SERVER,
                        "t2",
                        "user-2",
                        0,
                        RekeyState::Pending,
                        true,
                        release
                    ),
                    (
                        "fabrikam",
                        SERVER,
                        "t5",
                        "user-5",
                        2,
                        RekeyState::Pending,
                        true,
                        release
                    ),
                ],
                "rule {rule}"
            );
            assert!(
                record
                    .entries
                    .iter()
                    .all(|e| e.at.len() == 20 && e.at.ends_with('Z')),
                "{record:?}"
            );
            let (mut root_after, homes_after) = mac.files();
            root_after.remove(&RootFile::Rekey);
            assert_eq!((root_after, homes_after), before, "nothing else changes");
            assert_eq!(mac.calls, ["write Rekey"]);
            assert_eq!(lock.events(), ["take", "write Rekey", "let go"]);
            let why = |uid: u32| match rule {
                1 => format!("/etc/roomler/one-row/{uid}/config.toml holds it"),
                _ => "root's kept file /etc/roomler/config.toml.pre-one-row does not hold it"
                    .to_string(),
            };
            assert_eq!(
                mac.said,
                [
                    recorded_said("contoso", &why(501)),
                    recorded_said("fabrikam", &why(503)),
                ],
                "rule {rule}"
            );
            // A second start, then one after root's daemon finished the entries.
            for finished in [false, true] {
                if finished {
                    mac.daemon_writes(&[
                        ("contoso", RekeyState::Done),
                        ("fabrikam", RekeyState::Moot),
                    ]);
                }
                let kept = mac.root[&RootFile::Rekey].clone();
                mac.calls.clear();
                mac.said.clear();
                start(&mut mac, &lock, ON).await;
                assert_eq!(mac.root[&RootFile::Rekey], kept, "rule {rule}");
                assert!(mac.calls.is_empty(), "{:?}", mac.calls);
                assert_eq!(mac.said, [decided_said()]);
                assert_eq!(
                    lock.opens(),
                    1,
                    "a start that records nothing opens no lock"
                );
            }
        }
    }

    /// FR-155 P4 (M21) — `ROOMLERD_ONE_ROW_REKEY_EXISTING=0`: the start reads
    /// nothing, opens no lock, says nothing, waits for nothing and records
    /// nothing. The control: with it on, the same Mac records.
    #[tokio::test(start_paused = true)]
    async fn the_existing_mac_switch_off_records_nothing() {
        let mut mac = converted_earlier().await;
        let before = mac.files();
        let lock = lock_of(&mut mac);
        mac.reads.set(0);
        let at = tokio::time::Instant::now();
        let off = existing::Switches {
            existing: false,
            rotation: true,
        };
        start(&mut mac, &lock, off).await;
        assert_eq!(at.elapsed(), Duration::ZERO, "no wait");
        assert_eq!(mac.files(), before);
        assert_eq!(mac.reads.get(), 0, "nothing read");
        assert_eq!(lock.opens(), 0);
        assert!(mac.said.is_empty() && mac.calls.is_empty());
        start(&mut mac, &lock, ON).await;
        assert_eq!(
            rekey_labels(&mac),
            ["contoso", "fabrikam"],
            "the control: with the switch on, the start records"
        );
    }

    /// FR-155 P4 (M84) — nothing is read before the clean-run gate
    /// (`CLEAN_RUN_THRESHOLD_SECS`, 300 s): a daemon stopped a second before
    /// it leaves root's tree as it was, with nothing read, opened or said. One
    /// that runs to the gate records there, and not before.
    #[tokio::test(start_paused = true)]
    async fn a_stop_before_the_clean_run_gate_records_nothing() {
        let gate = Duration::from_secs(crate::config::CLEAN_RUN_THRESHOLD_SECS);
        assert_eq!(gate, Duration::from_secs(300));
        let mut mac = converted_earlier().await;
        let before = mac.files();
        let lock = lock_of(&mut mac);
        mac.reads.set(0);
        let stopped =
            tokio::time::timeout(gate - Duration::from_secs(1), start(&mut mac, &lock, ON)).await;
        assert!(stopped.is_err(), "the stop comes first");
        assert_eq!(mac.files(), before);
        assert_eq!(mac.reads.get(), 0, "nothing read");
        assert_eq!(lock.opens(), 0);
        assert!(mac.said.is_empty());
        let at = tokio::time::Instant::now();
        start(&mut mac, &lock, ON).await;
        assert_eq!(at.elapsed(), gate, "recorded at the gate");
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
    }

    /// FR-155 P4 (M85) — a `rekey.json` that is there, in any state or form,
    /// means the decision was made: the start leaves it byte for byte, writes
    /// nothing, opens no lock and says why. One that cannot be read is a
    /// doubt: nothing is recorded, and the line names the error. The control:
    /// with none there, the start records.
    #[tokio::test(start_paused = true)]
    async fn a_rekey_record_in_any_form_is_left_as_it_is() {
        let forms: Vec<Vec<u8>> = vec![
            rekey_json(&[("contoso", "pending")]),
            rekey_json(&[("contoso", "requested")]),
            rekey_json(&[("contoso", "done"), ("fabrikam", "moot")]),
            rekey_json(&[("contoso", "refused")]),
            rekey_json(&[]),
            br#"{ "v": 2, "entries": [] }"#.to_vec(),
            b"not json".to_vec(),
            Vec::new(),
        ];
        for bytes in forms {
            let mut mac = converted_earlier().await;
            mac.root.insert(RootFile::Rekey, bytes.clone());
            let lock = lock_of(&mut mac);
            start(&mut mac, &lock, ON).await;
            assert_eq!(mac.root[&RootFile::Rekey], bytes);
            assert!(mac.calls.is_empty(), "{:?}", mac.calls);
            assert_eq!(lock.opens(), 0);
            assert_eq!(mac.said, [decided_said()]);
        }
        let mut mac = converted_earlier().await;
        mac.fail_reads.push(RootFile::Rekey);
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert!(mac.calls.is_empty());
        assert_eq!(lock.opens(), 0);
        assert_eq!(
            mac.said,
            [nothing_said(
                "reading Rekey failed (the test said so); the next start looks again"
            )]
        );
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"], "the control");
    }

    /// FR-155 P4 (M86) — the first rule whose record is there decides, and a
    /// later rule is not read: `northwind`, which root's owner enrolled after
    /// the conversion, is not named while a person's kept config is there
    /// (rule 1), and is named by root's kept file alone (rule 2, as the spec
    /// words it). With the moved orgs gone from root's file (`org rm`), rule
    /// 1 still decides: nothing is recorded, and `northwind` is not named.
    #[tokio::test(start_paused = true)]
    async fn the_first_rule_whose_record_is_there_decides() {
        fn enrolled_later(mac: &mut Fake, keep: &[&str]) {
            let mut roots = mac.root_cfg();
            roots.orgs.retain(|o| keep.contains(&o.label.as_str()));
            roots
                .orgs
                .push(org("northwind", "t7", "root-7", &minted(0, "northwind-g0")));
            mac.root.insert(RootFile::Config, toml_of(&roots));
        }
        let all = ["third", "contoso", "fabrikam"];
        let mut mac = converted_earlier().await;
        enrolled_later(&mut mac, &all);
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"], "rule 1");
        let mut mac = converted_earlier_by_roots_kept_file().await;
        enrolled_later(&mut mac, &all);
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(
            rekey_labels(&mac),
            ["contoso", "fabrikam", "northwind"],
            "rule 2"
        );
        let mut mac = converted_earlier().await;
        enrolled_later(&mut mac, &["third"]);
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert_eq!(lock.opens(), 0);
        assert_eq!(
            mac.said,
            [nothing_said(
                "root's records name none of root's `[[orgs]]` entries as moved"
            )]
        );
    }

    /// FR-155 P4 (M87) — a converted Mac whose records hold neither root's
    /// kept file nor a person's kept config (`root.json` and the uid folders
    /// alone): root's records do not tell which `[[orgs]]` entries a
    /// conversion moved, so nothing is recorded, no lock is opened, and one
    /// line says why.
    #[tokio::test(start_paused = true)]
    async fn with_neither_kept_file_a_start_records_nothing_and_says_why() {
        let mut mac = converted_earlier_by_roots_kept_file().await;
        mac.root.remove(&RootFile::Kept);
        assert!(mac.root.contains_key(&RootFile::RootRecord));
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert!(mac.calls.is_empty());
        assert_eq!(lock.opens(), 0);
        assert_eq!(
            mac.said,
            [nothing_said(
                "neither root's kept file (/etc/roomler/config.toml.pre-one-row) nor a person's \
                 kept config (/etc/roomler/one-row/<uid>/config.toml) is there, so root's \
                 records do not tell which enrollments a conversion moved"
            )]
        );
    }

    /// FR-155 P4 (M88) — what a start cannot read is a doubt, and on a doubt
    /// it records nothing, opens no lock, and says one line that names the
    /// file and ends with the next start looking again: root's kept file,
    /// root's file and a person's kept config, each unreadable or not
    /// parsing, and the listing of root's uid folders.
    #[tokio::test(start_paused = true)]
    async fn a_record_a_start_cannot_read_records_nothing_and_says_which() {
        let unparsable = b"orgs = [".to_vec();
        let casey = RootFile::Person {
            uid: 501,
            part: Part::Config,
        };
        let dana = RootFile::Person {
            uid: 503,
            part: Part::Config,
        };
        type Make = Box<dyn Fn(&mut Fake)>;
        let cases: Vec<(Make, &str)> = vec![
            (
                Box::new(|m: &mut Fake| m.fail_reads.push(RootFile::Kept)),
                "reading Kept failed (the test said so)",
            ),
            (
                Box::new(move |m: &mut Fake| m.fail_reads.push(dana)),
                "reading Person { uid: 503, part: Config } failed (the test said so)",
            ),
            (
                Box::new(|m: &mut Fake| m.uids_fail = true),
                "listing /etc/roomler/one-row failed (the test said so)",
            ),
            (
                Box::new({
                    let bytes = unparsable.clone();
                    move |m: &mut Fake| {
                        m.root.insert(RootFile::Kept, bytes.clone());
                    }
                }),
                "parsing config at /etc/roomler/config.toml.pre-one-row: TOML parse error",
            ),
            (
                Box::new({
                    let bytes = unparsable.clone();
                    move |m: &mut Fake| {
                        m.root.insert(RootFile::Config, bytes.clone());
                    }
                }),
                "parsing config at /etc/roomler/config.toml: TOML parse error",
            ),
            (
                Box::new({
                    let bytes = unparsable.clone();
                    move |m: &mut Fake| {
                        m.root.insert(casey, bytes.clone());
                    }
                }),
                "parsing config at /etc/roomler/one-row/501/config.toml: TOML parse error",
            ),
        ];
        for (make, says) in cases {
            let mut mac = converted_earlier().await;
            make(&mut mac);
            let lock = lock_of(&mut mac);
            start(&mut mac, &lock, ON).await;
            assert!(!mac.root.contains_key(&RootFile::Rekey), "{says}");
            assert!(mac.calls.is_empty(), "{says}: {:?}", mac.calls);
            assert_eq!(lock.opens(), 0, "{says}");
            assert_eq!(mac.said.len(), 1, "{says}: {:#?}", mac.said);
            assert!(
                mac.said[0].starts_with(&nothing_said(says))
                    && mac.said[0].ends_with("; the next start looks again"),
                "{says}: {}",
                mac.said[0]
            );
        }
    }

    /// FR-155 P4 (M89) — the record is written under the one-row lock, and
    /// root's tree is read again once the lock is taken. Held by another run,
    /// the start says so once, tries again every 5 s (300, 305 and 310 s),
    /// takes it at 315 s once it is free, writes, and lets go; a stop while it
    /// is held leaves root's tree as it was. A lock file that cannot be used
    /// records nothing, with a line. Another run that wrote `rekey.json` while
    /// it held the lock, or a `--revert` that finished meanwhile, leaves
    /// nothing to record. A write that fails records nothing, with a line, and
    /// a later start records.
    #[tokio::test(start_paused = true)]
    async fn the_record_is_written_under_the_one_row_lock_and_decided_again_once_taken() {
        let waits = "root's daemon's start waits to record new credentials: \
                     /etc/roomler/one-row.lock is held by a `roomlerd one-row` run or its \
                     `--revert`, by a root `roomlerd` verb, or by another write of root's \
                     daemon; it tries again every 5 s";
        // Held, then free.
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        lock.hold_elsewhere(true);
        let at = tokio::time::Instant::now();
        let freed = async {
            tokio::time::sleep(Duration::from_secs(312)).await;
            lock.hold_elsewhere(false);
        };
        tokio::join!(start(&mut mac, &lock, ON), freed);
        assert_eq!(at.elapsed(), Duration::from_secs(315));
        assert_eq!(
            lock.events(),
            ["held", "held", "held", "take", "write Rekey", "let go"]
        );
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
        assert_eq!(mac.said[0], waits);
        assert_eq!(
            mac.said.iter().filter(|l| *l == waits).count(),
            1,
            "said once"
        );
        // A stop while it is held.
        let mut mac = converted_earlier().await;
        let before = mac.files();
        let lock = lock_of(&mut mac);
        lock.hold_elsewhere(true);
        let stopped =
            tokio::time::timeout(Duration::from_secs(400), start(&mut mac, &lock, ON)).await;
        assert!(stopped.is_err());
        assert_eq!(mac.files(), before);
        let events = lock.events();
        assert!(
            events.len() >= 2 && events.iter().all(|e| e == "held"),
            "{events:?}"
        );
        assert_eq!(mac.said, [waits]);
        // A lock file that cannot be used.
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        *lock.unusable.lock().unwrap() =
            Some("making /etc/roomler/one-row.lock: refused (the test said so)".to_string());
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert_eq!(lock.events(), ["unusable"]);
        assert_eq!(
            mac.said,
            [nothing_said(
                "/etc/roomler/one-row.lock cannot be used (making /etc/roomler/one-row.lock: \
                 refused (the test said so)); the next start looks again"
            )]
        );
        // Another run wrote `rekey.json` while it held the lock.
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        lock.hold_elsewhere(true);
        let theirs = rekey_json(&[("contoso", "pending")]);
        let elsewhere = mac.elsewhere.clone();
        let other_run = async {
            tokio::time::sleep(Duration::from_secs(302)).await;
            elsewhere
                .lock()
                .unwrap()
                .insert(RootFile::Rekey, Some(theirs.clone()));
            lock.hold_elsewhere(false);
        };
        tokio::join!(start(&mut mac, &lock, ON), other_run);
        assert_eq!(
            mac.read_root(RootFile::Rekey).unwrap(),
            Some(theirs.clone())
        );
        assert!(mac.calls.is_empty(), "{:?}", mac.calls);
        assert_eq!(lock.events(), ["held", "take", "let go"]);
        assert_eq!(mac.said, [waits.to_string(), decided_said()]);
        // A `--revert` that finished while it held the lock.
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        lock.hold_elsewhere(true);
        let mut reverted: Vec<(RootFile, Option<Vec<u8>>)> = mac
            .root
            .keys()
            .filter(|f| **f != RootFile::Config)
            .map(|f| (*f, None))
            .collect();
        reverted.push((RootFile::Config, Some(mac.root[&RootFile::Kept].clone())));
        let elsewhere = mac.elsewhere.clone();
        let revert = async {
            tokio::time::sleep(Duration::from_secs(302)).await;
            elsewhere.lock().unwrap().extend(reverted);
            lock.hold_elsewhere(false);
        };
        tokio::join!(start(&mut mac, &lock, ON), revert);
        assert!(mac.read_root(RootFile::Rekey).unwrap().is_none());
        assert!(mac.calls.is_empty(), "{:?}", mac.calls);
        assert_eq!(lock.events(), ["held", "take", "let go"]);
        assert_eq!(mac.said, [waits]);
        // A write that fails, then a later start.
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        mac.fail_writes_of = Some(RootFile::Rekey);
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert_eq!(lock.events(), ["take", "let go"]);
        assert_eq!(
            mac.said,
            [nothing_said(
                "writing Rekey failed (the test said so); the next start looks again"
            )]
        );
        mac.fail_writes_of = None;
        mac.said.clear();
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
    }

    /// FR-155 P4 (M90) — what the start recorded is what root's daemon
    /// carries: P3-2's own look before `contoso`'s next connect, with no live
    /// work and a server that answers, asks once with the token root's file
    /// holds, saves the next generation's and writes `done`; `fabrikam`'s
    /// entry stays `pending`.
    #[tokio::test(start_paused = true)]
    async fn root_daemons_look_finishes_what_the_start_recorded() {
        use crate::credential_rotation::{self as cr, testing};
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        let held = mac
            .root_cfg()
            .find_org("contoso")
            .cloned()
            .expect("root's file holds contoso");
        let named = cr::Named {
            label: held.label.clone(),
            server_url: held.server_url.clone(),
            tenant_id: held.tenant_id.clone(),
            agent_id: held.agent_id.clone(),
        };
        let log = testing::Log::default();
        let tokens = testing::Tokens::holding(vec![(named, held.agent_token.clone())], log.clone());
        let server = testing::Server::new(testing::fresh(Some(1), "contoso-g1"), Vec::new(), log);
        let slot = crate::token_slot::TokenSlot::new(held.agent_token.clone());
        let mut carry = cr::Carry::new(cr::StatusCell::default());
        let env = cr::Env {
            records: &mut mac,
            tokens: &tokens,
            server: &server,
            busy: crate::busy::Busy::IDLE,
            now_unix: testing::NOW,
            horizon: None,
            settings: cr::Settings::default(),
        };
        cr::before_connect(&mut carry, "contoso", &slot, env).await;
        let asked: Vec<String> = server.asked().into_iter().map(|(t, _)| t).collect();
        assert_eq!(
            asked,
            std::slice::from_ref(&held.agent_token),
            "one request, with root's file's token"
        );
        assert_eq!(rekey_states(&mac), ["done", "pending"]);
        assert_eq!(
            tokens
                .token_of("contoso")
                .map(|t| testing::name_of(&t))
                .as_deref(),
            Some("contoso-g1")
        );
        assert_eq!(carry.status.get(), Some(Credentials::Current));
    }

    /// FR-155 P4 (M91) — as a conversion records (M57), a moved label whose
    /// token in root's file carries no generation this release reads gets no
    /// entry, and a line says why; the other is recorded.
    #[tokio::test(start_paused = true)]
    async fn a_token_whose_generation_does_not_read_gets_no_entry_at_start() {
        let mut mac = converted_earlier().await;
        let mut roots = mac.root_cfg();
        roots
            .orgs
            .iter_mut()
            .find(|o| o.label == "fabrikam")
            .expect("root's file holds fabrikam")
            .agent_token = "dana-token-5".to_string();
        mac.root.insert(RootFile::Config, toml_of(&roots));
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso"]);
        assert_eq!(
            mac.said,
            [
                left_out_said(
                    "fabrikam",
                    "its token carries no generation this release reads"
                ),
                recorded_said("contoso", "/etc/roomler/one-row/501/config.toml holds it"),
            ]
        );
    }

    /// FR-155 P4 (M92) — with `ROOMLERD_CREDENTIAL_ROTATION=0` root's daemon
    /// asks for no new credentials, so a start records none, as a conversion
    /// writes no `rekey.json` then (M39): it opens no lock and says why. The
    /// first start with it on records them.
    #[tokio::test(start_paused = true)]
    async fn with_the_rotation_switch_off_a_start_records_nothing() {
        let mut mac = converted_earlier().await;
        let lock = lock_of(&mut mac);
        let rotation_off = existing::Switches {
            existing: true,
            rotation: false,
        };
        start(&mut mac, &lock, rotation_off).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert!(mac.calls.is_empty());
        assert_eq!(lock.opens(), 0);
        assert_eq!(
            mac.said,
            [nothing_said(
                "ROOMLERD_CREDENTIAL_ROTATION is 0, so root's daemon asks for none; the first \
                 start with it on records them"
            )]
        );
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
    }

    /// FR-155 P4 (M93) — never an entry for root's primary enrollment, nor
    /// for one root's kept file held before the conversion, whichever rule
    /// names it: casey's `third` that is root's own row (the same agent id),
    /// and a `contoso` that root's primary is too. Each is left out with a
    /// line; the other moved label is recorded.
    #[tokio::test(start_paused = true)]
    async fn never_an_entry_of_roots_primary_or_one_its_kept_file_held() {
        let mut mac = converted_earlier().await;
        let file = RootFile::Person {
            uid: 501,
            part: Part::Config,
        };
        let mut theirs =
            crate::config::parse_text(std::str::from_utf8(&mac.root[&file]).unwrap(), "casey")
                .unwrap();
        theirs
            .orgs
            .iter_mut()
            .find(|o| o.label == "third")
            .expect("casey's kept config holds third")
            .agent_id = "root-3".to_string();
        mac.root.insert(file, toml_of(&theirs));
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
        assert_eq!(
            mac.said[0],
            left_out_said("third", "root's kept file held it before the conversion")
        );
        let mut mac = converted_earlier().await;
        let mut roots = mac.root_cfg();
        let contoso = roots.find_org("contoso").cloned().unwrap();
        roots.server_url = contoso.server_url.clone();
        roots.tenant_id = contoso.tenant_id.clone();
        roots.agent_id = contoso.agent_id.clone();
        roots.agent_token = contoso.agent_token.clone();
        mac.root.insert(RootFile::Config, toml_of(&roots));
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["fabrikam"]);
        assert_eq!(
            mac.said[0],
            left_out_said("contoso", "its enrollment is root's primary enrollment")
        );
    }

    /// FR-155 P4 (M94) — a `next.json` in a person's folder shows that a
    /// `--revert` has begun (its step 2 writes it first and removes it last):
    /// a start records nothing for a conversion being undone, opens no lock,
    /// and says how the revert is finished.
    #[tokio::test(start_paused = true)]
    async fn a_revert_begun_records_nothing() {
        let mut mac = converted_earlier().await;
        mac.root.insert(RootFile::Next { uid: 503 }, b"{}".to_vec());
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert!(mac.calls.is_empty());
        assert_eq!(lock.opens(), 0);
        assert_eq!(
            mac.said,
            [nothing_said(
                "/etc/roomler/one-row/503/next.json is there: a `roomlerd one-row --revert` has \
                 begun, and `sudo roomlerd one-row --revert` finishes it"
            )]
        );
    }

    /// FR-155 P4 — the undo's line where the run wrote `rekey.json`, as the
    /// undo says it: where root's file goes back nothing asks for new
    /// credentials, and where the Mac stays one row root's daemon records them
    /// again once it has run the clean-run gate's seconds, read from the
    /// constant P4's gate waits ([`existing::gate`]).
    fn rekey_gone() -> String {
        format!(
            "/etc/roomler/one-row/rekey.json is gone: where /etc/roomler/config.toml goes back, \
             root's daemon asks no new credentials for what this run moved; where the Mac stays \
             one row, it records them again {} s after it starts on the one-row file",
            crate::config::CLEAN_RUN_THRESHOLD_SECS
        )
    }

    /// The line `mac`'s undo said about `rekey.json`, exactly as it said it.
    fn undo_said_rekey_gone(mac: &Fake) -> String {
        mac.said
            .iter()
            .find(|l| l.starts_with("/etc/roomler/one-row/rekey.json is gone"))
            .cloned()
            .unwrap_or_else(|| panic!("the undo says rekey.json is gone: {}", mac.said()))
    }

    /// FR-155 P4 (M95) — an undo whose root's file did not go back after the
    /// restart (#4097) leaves the Mac one row, with every record but
    /// `rekey.json`, and its line says root's daemon records them again: at
    /// the gate, a start records each moved enrollment by a person's kept
    /// config (rule 1), `pending`, from the generation root's file holds.
    #[tokio::test(start_paused = true)]
    async fn an_undo_that_leaves_the_mac_one_row_is_recorded_again_at_the_gate() {
        let mut mac = rekey_mac();
        mac.daemon = no_grant_daemon;
        mac.fail_writes_of = Some(RootFile::Config);
        let undone = convert_locked(&mut mac).await;
        assert!(undone.is_err(), "the verify fails: {undone:?}");
        assert_eq!(undo_said_rekey_gone(&mac), rekey_gone(), "the undo's line");
        assert!(
            mac.said()
                .contains("did not go back after the restart, so the Mac stays converted"),
            "{}",
            mac.said()
        );
        assert!(
            mac.root_cfg().macos_one_row,
            "root's file is the converted one"
        );
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        mac.calls.clear();
        mac.said.clear();
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        let entries: Vec<(String, u32, RekeyState, bool)> = rekey_record_of(&mac)
            .entries
            .into_iter()
            .map(|e| (e.label, e.from_gen, e.state, e.rotation_key.is_none()))
            .collect();
        assert_eq!(
            entries,
            [
                ("contoso".to_string(), 0, RekeyState::Pending, true),
                ("fabrikam".to_string(), 2, RekeyState::Pending, true),
            ]
        );
        assert_eq!(
            mac.said,
            [
                recorded_said("contoso", "/etc/roomler/one-row/501/config.toml holds it"),
                recorded_said("fabrikam", "/etc/roomler/one-row/503/config.toml holds it"),
            ]
        );
    }

    /// FR-155 P4 (M96) — an undo that puts root's file back while a person's
    /// files do not go back (#4097: dana's records stay, and root's kept file
    /// with them) says the same line, and nothing asks for new credentials for
    /// what the run moved: root's file holds root's own enrollments again, so
    /// at the gate root's records name none of its `[[orgs]]` entries as
    /// moved, nothing is recorded, and no lock is opened.
    #[tokio::test(start_paused = true)]
    async fn an_undo_that_puts_roots_file_back_leaves_nothing_to_record_at_the_gate() {
        let mut mac = rekey_mac();
        mac.daemon = no_grant_daemon;
        mac.scripts.insert((503, "put-back"), Script::Exit(4));
        let undone = convert_locked(&mut mac).await;
        assert!(undone.is_err(), "the verify fails: {undone:?}");
        assert_eq!(undo_said_rekey_gone(&mac), rekey_gone(), "the undo's line");
        assert_eq!(
            mac.root[&RootFile::Config],
            mac.root[&RootFile::Kept],
            "root's file is back"
        );
        assert!(
            mac.root.contains_key(&RootFile::Person {
                uid: 503,
                part: Part::Config,
            }),
            "dana's records stay"
        );
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        mac.calls.clear();
        mac.said.clear();
        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert!(!mac.root.contains_key(&RootFile::Rekey));
        assert!(mac.calls.is_empty(), "{:?}", mac.calls);
        assert_eq!(lock.opens(), 0);
        assert_eq!(
            mac.said,
            [nothing_said(
                "root's records name none of root's `[[orgs]]` entries as moved"
            )]
        );
    }

    /// #4876 — the record root's daemon's start writes past its gate for a
    /// Mac an earlier release converted, while the loops are connected (F8):
    /// `Status` reads `rekey_pending` for each label it records at once,
    /// from the record. `contoso`'s loop looked before it, found nothing
    /// recorded and read `current`, and has not looked since; `fabrikam`'s
    /// last look read `current` too.
    #[tokio::test(start_paused = true)]
    async fn status_reads_the_starts_record_at_once() {
        use crate::credential_rotation::{self as cr, testing};
        let mut mac = converted_earlier().await;
        let held = mac
            .root_cfg()
            .find_org("contoso")
            .cloned()
            .expect("root's file holds contoso");
        let named = cr::Named {
            label: held.label.clone(),
            server_url: held.server_url.clone(),
            tenant_id: held.tenant_id.clone(),
            agent_id: held.agent_id.clone(),
        };
        let log = testing::Log::default();
        let tokens = testing::Tokens::holding(vec![(named, held.agent_token.clone())], log.clone());
        let server = testing::Server::new(testing::fresh(Some(1), "contoso-g1"), Vec::new(), log);
        let slot = crate::token_slot::TokenSlot::new(held.agent_token.clone());
        let mut contoso = cr::Carry::new(testing::carried(None));
        let env = cr::Env {
            records: &mut mac,
            tokens: &tokens,
            server: &server,
            busy: crate::busy::Busy::IDLE,
            now_unix: testing::NOW,
            horizon: None,
            settings: cr::Settings::default(),
        };
        cr::before_connect(&mut contoso, "contoso", &slot, env).await;
        assert!(server.asked().is_empty(), "nothing recorded, nothing asked");
        let fabrikam = testing::carried(Some(Credentials::Current));
        let cells = [("contoso", &contoso.status), ("fabrikam", &fabrikam)];
        for (label, cell) in cells {
            assert_eq!(cell.get(), Some(Credentials::Current), "{label}: its look");
            assert_eq!(
                testing::word(cell, label, cr::Records::read(&mac)),
                Some(Credentials::Current),
                "{label}: nothing recorded"
            );
        }

        let lock = lock_of(&mut mac);
        start(&mut mac, &lock, ON).await;
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
        for (label, cell) in cells {
            assert_eq!(
                cell.get(),
                Some(Credentials::Current),
                "{label}: no look since"
            );
            assert_eq!(
                testing::word(cell, label, cr::Records::read(&mac)),
                Some(Credentials::RekeyPending),
                "{label}: recorded while connected, at once"
            );
        }
    }

    /// #4876 — the record a conversion writes: `Status` reads
    /// `rekey_pending` for each label it records at once, from the record,
    /// whatever the label's loop last read: nothing yet, before root's
    /// daemon's loop of it first looks, or `current`.
    #[tokio::test]
    async fn status_reads_the_conversions_record_at_once() {
        use crate::credential_rotation::{self as cr, testing};
        let mut mac = rekey_mac();
        convert_locked(&mut mac).await.unwrap();
        assert_eq!(rekey_labels(&mac), ["contoso", "fabrikam"]);
        for label in ["contoso", "fabrikam"] {
            for last in [None, Some(Credentials::Current)] {
                assert_eq!(
                    testing::word(&testing::carried(last), label, cr::Records::read(&mac)),
                    Some(Credentials::RekeyPending),
                    "{label} after {last:?}"
                );
            }
        }
    }
}
