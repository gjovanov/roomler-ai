// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P3-2 — root's daemon carries the re-key: each enrollment a one-row
//! conversion moved gets new credentials from its own server, in that
//! enrollment's own signalling loop.
//!
//! The record is root's `rekey.json` ([`crate::one_row::RekeyRecord`]), and
//! the one-row lock ([`crate::one_row::ONE_ROW_LOCK`]) orders every write of
//! it. Each loop looks at its own entry:
//!
//! | When | What |
//! |---|---|
//! | before each connect attempt that dials ([`before_connect`]) | an entry `pending` whose look is due, or `requested`: asked for, under the lock |
//! | while connected, on a poll ([`reconnect_due`]) | the same entry, once its look is due and the lock is free: the loop ends its connection, and the look runs before the next one |
//!
//! Neither runs while the device serves live work as FR-156 counts it
//! ([`crate::busy`]), with the remote-control sessions raised to what the
//! loop's own session table holds, as FR-155 P3-3's key orders read it
//! ([`crate::key_order::with_table_sessions`]), except that a `requested`
//! entry whose token the server refused is asked again. Kill switch:
//! `ROOMLERD_CREDENTIAL_ROTATION=0` makes no first request; a `requested`
//! entry is still asked with its key.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use tokio::time::Instant;
use tracing::{debug, info, warn};
use tunnel_core::localapi::Credentials;

use crate::busy::Busy;
use crate::one_row::{
    RECORD_FORMAT, RekeyEntry, RekeyRecord, RekeyState, RotationKey, WritePermit,
};
use crate::token_renewal::Due;
use crate::token_slot::TokenSlot;

/// The kill switch's name after the `ROOMLERD_` prefix.
pub const SWITCH: &str = "CREDENTIAL_ROTATION";

/// Step 2's poll while the loop's entry is `pending` or `requested`.
const POLL_WAITING: Duration = Duration::from_secs(10);
/// Step 2's poll otherwise: a conversion or a revert can write `rekey.json`
/// while the daemon runs.
const POLL_IDLE: Duration = Duration::from_secs(60);
/// A `pending` entry whose token is due for renewal (R0) is looked at again
/// this far away.
const RENEWAL_RECHECK: Duration = Duration::from_secs(60);
/// The rotate request's limit, connect to body: the renewal's. A look holds
/// the one-row lock across the request, so this limit is what bounds that
/// hold, and it stays well inside the 60 s a conversion or a revert waits for
/// the lock ([`crate::one_row::LOCK_WITHIN`]): a change to it is a change to
/// that hold.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The re-key's knobs. Production reads them once with [`Settings::from_env`];
/// a test passes its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settings {
    /// Off = no first request; a `requested` entry is still asked with its
    /// key. Off also runs every key order at once (FR-155 P3-3,
    /// [`crate::key_order::KeyOrders::for_orgs_entry`]).
    pub enabled: bool,
    /// After an answer that does not finish the re-key, the next planned look
    /// is this far away: the renewal's retry period. A 404 to a first request
    /// waits [`Settings::interval`] instead.
    pub retry: Duration,
    /// FR-155 P3-4 — after a 404 to a first request, the next planned look
    /// is this far away: the renewal's interval, after which the renewal
    /// looks again once its own route answered 404
    /// ([`crate::token_renewal::Reply::Unsupported`]).
    pub interval: Duration,
}

impl Default for Settings {
    fn default() -> Self {
        let renewal = crate::token_renewal::Settings::default();
        Self {
            enabled: true,
            retry: renewal.retry,
            interval: renewal.interval,
        }
    }
}

impl Settings {
    /// `ROOMLERD_CREDENTIAL_ROTATION` (default on), read once at start.
    pub fn from_env() -> Self {
        Self {
            enabled: tunnel_core::env::flag(SWITCH, true),
            ..Self::default()
        }
    }
}

/// Root's records as a look reads and writes them: `rekey.json` and the
/// one-row lock.
pub trait Records: Send {
    /// `rekey.json`'s bytes; `None` when it is not there.
    fn read(&self) -> anyhow::Result<Option<Vec<u8>>>;
    /// The one-row lock, tried once without waiting (`LOCK_NB`) through an
    /// open of its own: `Ok(Some(permit))` once taken, `Ok(None)` while it is
    /// held elsewhere, in this process or another, and `Err` when the lock
    /// cannot be read. Dropping the permit lets go of the lock.
    fn try_lock(&mut self) -> anyhow::Result<Option<WritePermit>>;
    /// `rekey.json` written over, under the one-row lock (`permit`): a
    /// temporary file of mode 600, `fsync`, `rename`, then the folder's
    /// `fsync`.
    fn replace(&mut self, permit: &WritePermit, bytes: &[u8]) -> anyhow::Result<()>;
}

/// The enrollment an entry names, as root's file is searched for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Named {
    pub label: String,
    pub server_url: String,
    pub tenant_id: String,
    pub agent_id: String,
}

/// What a save of new credentials did.
#[derive(PartialEq, Eq)]
pub enum Saved {
    /// The new token is in root's file.
    Saved,
    /// Root's file already held a token of this generation or a later one,
    /// and keeps it: this one.
    Kept(String),
    /// Root's file no longer holds the enrollment.
    NotHeld,
}

/// Hand-written so that logging a save can never print a token.
impl std::fmt::Debug for Saved {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Saved => f.write_str("Saved"),
            Self::Kept(_) => f.write_str("Kept(<redacted>)"),
            Self::NotHeld => f.write_str("NotHeld"),
        }
    }
}

/// Root's file, as a look reads and writes the tokens it holds.
#[async_trait]
pub trait Tokens: Send + Sync {
    /// The token root's file holds for `named`: its label and identity.
    /// `Ok(None)`: root's file does not hold it. `Err`: the file could not be
    /// read.
    async fn held(&self, named: &Named) -> anyhow::Result<Option<String>>;
    /// `token` saved for `named`, comparing generations, never bytes, under
    /// the one-row lock (`permit`).
    async fn save(&self, permit: &WritePermit, named: &Named, token: &str)
    -> anyhow::Result<Saved>;
}

/// What the server said to one rotate request.
#[derive(Clone, PartialEq, Eq)]
pub enum Answer {
    /// The status, and for a 2xx the token its body carried; `None` when the
    /// body did not parse or carried none.
    Http { status: u16, token: Option<String> },
    /// No answer: a timeout, a reset, a connection refused.
    None,
}

/// Hand-written so that logging an answer can never print a token.
impl std::fmt::Debug for Answer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http { status, token } => f
                .debug_struct("Http")
                .field("status", status)
                .field("token", &token.as_ref().map(|_| "<redacted>"))
                .finish(),
            Self::None => f.write_str("None"),
        }
    }
}

/// The server's `POST /api/agent/self/rotate`.
#[async_trait]
pub trait Server: Send + Sync {
    async fn rotate(&self, server_url: &str, token: &str, rotation_key: &str) -> Answer;
}

/// One enrollment's `credentials` as `Status` reports it: shared by its loop,
/// which writes what each look read, and its LocalAPI row, which reads it.
/// A handle that carries the re-key gives its cell root's record too, and
/// `Status` takes the word from that record when it is asked
/// ([`StatusCell::word`], #4876). `None` = not reported.
#[derive(Debug, Clone, Default)]
pub struct StatusCell {
    /// What the loop's last look read.
    last: Arc<AtomicU8>,
    /// Root's `rekey.json` as `Status` reads it: `None` on an inert handle's
    /// cell, whose loop carries no re-key.
    record: Option<RecordReader>,
}

impl StatusCell {
    /// The cell of a loop that carries the re-key on the record `record`
    /// reads.
    pub fn reading(record: RecordReader) -> Self {
        Self {
            last: Arc::default(),
            record: Some(record),
        }
    }

    /// What the loop's last look read: `None` before its first look, and
    /// while the record it read did not read. Step 2's poll follows it
    /// ([`Rekey::poll_every`]).
    pub fn get(&self) -> Option<Credentials> {
        match self.last.load(Ordering::Relaxed) {
            1 => Some(Credentials::Current),
            2 => Some(Credentials::RekeyPending),
            3 => Some(Credentials::RekeyRefused),
            _ => None,
        }
    }

    pub fn set(&self, value: Option<Credentials>) {
        let code = match value {
            Some(Credentials::Current) => 1,
            Some(Credentials::RekeyPending) => 2,
            Some(Credentials::RekeyRefused) => 3,
            Some(Credentials::Unknown) | None => 0,
        };
        self.last.store(code, Ordering::Relaxed);
    }

    /// Root's record as `Status` reads it, where the loop carries the
    /// re-key.
    pub fn reader(&self) -> Option<RecordReader> {
        self.record.clone()
    }

    /// The word `Status` reports for the enrollment of `label`, with root's
    /// record as this call read it (`read`), whatever the loop's last look
    /// read: the entry of the label gives its state's word, as a look would
    /// ([`word_of`]); a record that does not read gives none, never
    /// `current`; with nothing recorded for the label, `current` once the
    /// loop has looked, and none before. A loop that carries no re-key, or a
    /// call that read nothing: what the loop's last look read, as before.
    pub fn word(&self, label: &str, read: &Snapshot) -> Option<Credentials> {
        let last = self.get();
        let (Some(_), Some(parsed)) = (&self.record, &read.0) else {
            return last;
        };
        match parsed {
            Parsed::Record(record) => match record.entries.iter().find(|e| e.label == label) {
                Some(entry) => Some(word_of(entry.state)),
                None => last.map(|_| Credentials::Current),
            },
            Parsed::Absent => last.map(|_| Credentials::Current),
            Parsed::Unreadable(_) => None,
        }
    }
}

/// Root's `rekey.json` as `Status` reads it: its bytes, `None` when it is
/// not there. One read of a small file through an open of its own: it takes
/// no lock and waits for no look.
#[derive(Clone)]
pub struct RecordReader(Arc<dyn Fn() -> anyhow::Result<Option<Vec<u8>>> + Send + Sync>);

impl RecordReader {
    pub fn new(read: impl Fn() -> anyhow::Result<Option<Vec<u8>>> + Send + Sync + 'static) -> Self {
        Self(Arc::new(read))
    }
}

/// Hand-written: a reader shows nothing it reads.
impl std::fmt::Debug for RecordReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RecordReader")
    }
}

/// Root's `rekey.json` as one `Status` call read it (#4876): once, for every
/// row whose loop carries the re-key. Every such loop of a daemon reads the
/// same record, root's.
pub struct Snapshot(Option<Parsed>);

impl Snapshot {
    /// One read through `reader`; nothing is read without one.
    pub fn read(reader: Option<&RecordReader>) -> Self {
        Self(reader.map(|reader| parse((reader.0)())))
    }

    /// The read `read` as it came back: a reader's answer.
    pub fn of(read: anyhow::Result<Option<Vec<u8>>>) -> Self {
        Self(Some(parse(read)))
    }
}

/// One enrollment's re-key, carried from one look to the next.
#[derive(Debug)]
pub struct Carry {
    pub status: StatusCell,
    /// When step 2 may plan the next look, on tokio's clock; `None` = now.
    /// A `pending` entry's first request waits for it too.
    next_look: Option<Instant>,
    /// Step 2 ended the connection for the look that comes next.
    planned: bool,
    /// The one-row lock as step 2 took it, handed to the look that comes
    /// next.
    holding: Option<WritePermit>,
    /// The last warning, said once until a look gets further.
    said: Option<String>,
}

impl Carry {
    pub fn new(status: StatusCell) -> Self {
        Self {
            status,
            next_look: None,
            planned: false,
            holding: None,
            said: None,
        }
    }

    fn look_due(&self) -> bool {
        self.next_look.is_none_or(|at| at <= Instant::now())
    }

    fn look_after(&mut self, wait: Duration) {
        self.next_look = Some(Instant::now() + wait);
    }

    /// `line` warned once: a look that would say it again says nothing.
    fn say(&mut self, label: &str, line: String) {
        if self.said.as_deref() != Some(line.as_str()) {
            warn!(org = %label, "credential rotation: {line}");
            self.said = Some(line);
        }
    }

    /// The status the entry reads as; a record that does not read, said.
    fn show(&mut self, label: &str, found: &Found) {
        self.status.set(status_of(found));
        if let Found::Unreadable(why) = found {
            self.say(
                label,
                format!("{why}; nothing is asked or written while it reads so"),
            );
        }
    }
}

/// What one look works with.
pub struct Env<'a> {
    pub records: &'a mut dyn Records,
    pub tokens: &'a dyn Tokens,
    pub server: &'a dyn Server,
    /// The live work FR-156 counts, read now.
    pub busy: Busy,
    pub now_unix: i64,
    /// The renewal's horizon ([`crate::token_renewal::Settings::horizon`]).
    pub horizon: Option<Duration>,
    pub settings: Settings,
}

/// What one look works with besides the records: [`Env`], with the loop's
/// label and slot.
struct Look<'a> {
    label: &'a str,
    slot: &'a TokenSlot,
    tokens: &'a dyn Tokens,
    server: &'a dyn Server,
    busy: Busy,
    now_unix: i64,
    horizon: Option<Duration>,
    settings: Settings,
}

/// Root's records as a look works with them, and the one-row lock once the
/// look holds it: the permit drops with this on every road out of the look,
/// a look dropped midway included, and the lock is let go.
struct Locked<'a> {
    records: &'a mut dyn Records,
    permit: Option<WritePermit>,
}

/// The loop's own entry in `rekey.json`: the first of its label.
enum Found {
    /// No `rekey.json`, or no entry of this label in it.
    Nothing,
    /// The record, and where the loop's entry is in it.
    Entry(RekeyRecord, usize),
    /// `rekey.json` could not be read, or is not this release's format.
    Unreadable(String),
}

/// `rekey.json` as a look and `Status` read it.
enum Parsed {
    /// It is not there.
    Absent,
    /// It reads, in this release's format.
    Record(RekeyRecord),
    /// It could not be read, or is not this release's format.
    Unreadable(String),
}

fn parse(read: anyhow::Result<Option<Vec<u8>>>) -> Parsed {
    let bytes = match read {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Parsed::Absent,
        Err(e) => return Parsed::Unreadable(format!("reading rekey.json: {e:#}")),
    };
    // serde's own message is not repeated: it can quote what the file holds.
    match serde_json::from_slice::<RekeyRecord>(&bytes) {
        Ok(record) if record.v == RECORD_FORMAT => Parsed::Record(record),
        Ok(record) => Parsed::Unreadable(format!(
            "rekey.json is of format {}, and this release reads {RECORD_FORMAT}",
            record.v
        )),
        Err(e) => Parsed::Unreadable(format!(
            "rekey.json does not parse ({:?} at line {}, column {})",
            e.classify(),
            e.line(),
            e.column()
        )),
    }
}

fn find(records: &dyn Records, label: &str) -> Found {
    match parse(records.read()) {
        Parsed::Absent => Found::Nothing,
        Parsed::Record(record) => match record.entries.iter().position(|e| e.label == label) {
            Some(index) => Found::Entry(record, index),
            None => Found::Nothing,
        },
        Parsed::Unreadable(why) => Found::Unreadable(why),
    }
}

/// What `Status` reports for the entry: not reported while the record does
/// not read.
fn status_of(found: &Found) -> Option<Credentials> {
    match found {
        Found::Nothing => Some(Credentials::Current),
        Found::Entry(record, index) => Some(word_of(record.entries[*index].state)),
        Found::Unreadable(_) => None,
    }
}

/// The word an entry of `state` reads as.
fn word_of(state: RekeyState) -> Credentials {
    match state {
        RekeyState::Pending | RekeyState::Requested => Credentials::RekeyPending,
        RekeyState::Refused => Credentials::RekeyRefused,
        RekeyState::Done | RekeyState::Moot => Credentials::Current,
    }
}

/// Q1 and the switch: may a look ask for `entry` now? A `pending` entry's
/// first request needs the switch on, its look due and no live work. A
/// `requested` entry sends its key again before every connect attempt with
/// no live work, and with live work once the server refused the token in
/// use.
fn may_ask(carry: &Carry, entry: &RekeyEntry, at: &Look<'_>) -> bool {
    match entry.state {
        RekeyState::Pending => at.settings.enabled && carry.look_due() && !at.busy.cuttable(),
        RekeyState::Requested => !at.busy.cuttable() || at.slot.is_refused(),
        RekeyState::Done | RekeyState::Refused | RekeyState::Moot => false,
    }
}

fn named_of(entry: &RekeyEntry) -> Named {
    Named {
        label: entry.label.clone(),
        server_url: entry.server_url.clone(),
        tenant_id: entry.tenant_id.clone(),
        agent_id: entry.agent_id.clone(),
    }
}

/// A new rotation key: the standard base64 of 32 random bytes.
fn mint() -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(rand::random::<[u8; 32]>())
}

/// A period as a log line names it: in hours where it is whole hours, else
/// in seconds.
fn span(period: Duration) -> String {
    let secs = period.as_secs();
    if secs >= 3600 && secs.is_multiple_of(3600) {
        format!("{} h", secs / 3600)
    } else {
        format!("{secs} s")
    }
}

/// The loop's entry moved to `state`, with `key` (only `requested` carries
/// one), stamped with this release and the time: one replace of
/// `rekey.json` under the one-row lock (`permit`), which leaves every other
/// entry as it is.
fn write(
    records: &mut dyn Records,
    permit: &WritePermit,
    record: &RekeyRecord,
    index: usize,
    state: RekeyState,
    key: Option<RotationKey>,
) -> anyhow::Result<()> {
    let mut record = record.clone();
    let (release, at) = crate::one_row::written_by();
    let entry = &mut record.entries[index];
    entry.state = state;
    entry.rotation_key = key;
    entry.release = release;
    entry.at = at;
    let bytes = serde_json::to_vec_pretty(&record)?;
    records.replace(permit, &bytes)
}

/// Step 1 of the re-key, before each connect attempt that dials, of the loop
/// of `label`, whose live token is `slot`. An attempt that starts on a
/// hand-over's socket (FR-22 P5b) takes no look, so that it starts at once and
/// on the token its upgrade carried: a look that asks can take up to
/// `REQUEST_TIMEOUT` (20 s), and an answered one puts a later generation's
/// token in `slot`.
pub async fn before_connect(carry: &mut Carry, label: &str, slot: &TokenSlot, env: Env<'_>) {
    let planned = std::mem::take(&mut carry.planned);
    let handed = carry.holding.take();
    let Env {
        records,
        tokens,
        server,
        busy,
        now_unix,
        horizon,
        settings,
    } = env;
    let mut lock = Locked {
        records,
        permit: handed,
    };
    let at = Look {
        label,
        slot,
        tokens,
        server,
        busy,
        now_unix,
        horizon,
        settings,
    };
    let asked = look(carry, &mut lock, &at).await;
    if planned && !asked {
        // Step 2 ended a connection for a look that asked nothing (live work
        // began meanwhile, or a write failed): it plans none again before
        // the retry period.
        carry.look_after(settings.retry);
    }
    carry.show(label, &find(&*lock.records, label));
}

/// The look itself: `true` once a request was sent.
async fn look(carry: &mut Carry, lock: &mut Locked<'_>, at: &Look<'_>) -> bool {
    // The one-row lock: as step 2 handed it over, else taken now, once the
    // entry may ask.
    let permit: &WritePermit = match lock.permit {
        Some(ref permit) => permit,
        None => {
            let found = find(&*lock.records, at.label);
            carry.show(at.label, &found);
            let Found::Entry(record, index) = &found else {
                return false;
            };
            if !may_ask(carry, &record.entries[*index], at) {
                return false;
            }
            match lock.records.try_lock() {
                Ok(Some(permit)) => lock.permit.insert(permit),
                Ok(None) => {
                    debug!(
                        org = %at.label,
                        "credential rotation: the one-row lock is taken; this attempt connects with the current token"
                    );
                    return false;
                }
                Err(e) => {
                    carry.say(at.label, format!("the one-row lock: {e:#}"));
                    return false;
                }
            }
        }
    };
    let records = &mut *lock.records;
    // Under the lock: the entry again, then root's file.
    let found = find(&*records, at.label);
    carry.show(at.label, &found);
    let Found::Entry(record, index) = found else {
        return false;
    };
    let entry = record.entries[index].clone();
    if !may_ask(carry, &entry, at) {
        return false;
    }
    let named = named_of(&entry);
    // 1.1 — root's file holds the entry: its label and its identity.
    let file_token = match at.tokens.held(&named).await {
        Ok(Some(token)) => token,
        Ok(None) => {
            match write(records, permit, &record, index, RekeyState::Moot, None) {
                Ok(()) => info!(
                    org = %at.label,
                    "credential rotation: root's config no longer has this enrollment; its entry is moot"
                ),
                Err(e) => carry.say(at.label, format!("writing rekey.json: {e:#}")),
            }
            return false;
        }
        Err(e) => {
            carry.say(at.label, format!("reading root's config: {e:#}"));
            return false;
        }
    };
    crate::exec::register_secret(&file_token);
    // 1.2 — generations, never bytes.
    let Some(file_gen) = crate::jwt_introspect::generation(&file_token) else {
        carry.say(
            at.label,
            "the token in root's config carries no generation this release reads; nothing is asked"
                .into(),
        );
        return false;
    };
    if file_gen > entry.from_gen {
        match write(records, permit, &record, index, RekeyState::Done, None) {
            Ok(()) => info!(
                org = %at.label,
                generation = file_gen,
                "credential rotation: root's config has the new credentials; done"
            ),
            Err(e) => carry.say(at.label, format!("writing rekey.json: {e:#}")),
        }
        at.slot.set(file_token);
        return false;
    }
    let (key, minted) = match entry.state {
        RekeyState::Pending => {
            // R0 — a first request only on a token that is not due for
            // renewal: the renewal goes first.
            if !matches!(
                crate::token_renewal::due(&file_token, at.now_unix, at.horizon),
                Due::Later { .. }
            ) {
                debug!(
                    org = %at.label,
                    "credential rotation: the token is due for renewal; the first request waits for it"
                );
                carry.look_after(RENEWAL_RECHECK);
                return false;
            }
            // 1.3 — the key is on disk before it is sent.
            let key = mint();
            crate::exec::register_secret(&key);
            let kept = Some(RotationKey::new(key.clone()));
            if let Err(e) = write(records, permit, &record, index, RekeyState::Requested, kept) {
                carry.say(
                    at.label,
                    format!("writing rekey.json: {e:#}; nothing is asked"),
                );
                return false;
            }
            (key, true)
        }
        RekeyState::Requested => {
            let Some(key) = entry.rotation_key.as_ref() else {
                carry.say(
                    at.label,
                    "rekey.json's requested entry carries no rotation key; nothing is asked".into(),
                );
                return false;
            };
            crate::exec::register_secret(key.as_str());
            (key.as_str().to_string(), false)
        }
        RekeyState::Done | RekeyState::Refused | RekeyState::Moot => return false,
    };
    // 1.4 — root's file's token, of `from_gen`, with the entry's key.
    carry.said = None;
    info!(
        org = %at.label,
        first = minted,
        "credential rotation: asking the server for new credentials"
    );
    let answer = at.server.rotate(&entry.server_url, &file_token, &key).await;
    // Until an answer finishes the re-key, the next planned look is a retry
    // period away; after a 404 to a first request, the renewal's interval
    // (below).
    carry.look_after(at.settings.retry);
    match answer {
        Answer::Http {
            status: 200..=299,
            token: Some(token),
        } if crate::jwt_introspect::generation(&token).is_some_and(|g| g > entry.from_gen) => {
            // 1.5 — saved (generations), then `done`, then the slot.
            crate::exec::register_secret(&token);
            match at.tokens.save(permit, &named, &token).await {
                Ok(Saved::Saved) => finish(
                    carry,
                    records,
                    permit,
                    at,
                    (&record, index),
                    RekeyState::Done,
                    token,
                ),
                Ok(Saved::Kept(stored)) => {
                    crate::exec::register_secret(&stored);
                    finish(
                        carry,
                        records,
                        permit,
                        at,
                        (&record, index),
                        RekeyState::Done,
                        stored,
                    );
                }
                Ok(Saved::NotHeld) => finish(
                    carry,
                    records,
                    permit,
                    at,
                    (&record, index),
                    RekeyState::Moot,
                    token,
                ),
                Err(e) => {
                    carry.say(
                        at.label,
                        format!(
                            "new credentials, not saved: {e:#}; this enrollment uses them, \
                             and the next look sends the same key"
                        ),
                    );
                    at.slot.set(token);
                }
            }
        }
        Answer::Http { status: 401, .. } => {
            // 1.6 — the route's own refusal. It never answers 403 itself, so
            // a 403 is no answer (the last arm), and the key stays.
            match write(records, permit, &record, index, RekeyState::Refused, None) {
                Ok(()) => {
                    carry.next_look = None;
                    warn!(
                        org = %at.label,
                        status = 401,
                        "credential rotation: the server refused it; this enrollment goes on with its current token"
                    );
                }
                Err(e) => carry.say(
                    at.label,
                    format!("refused (401); writing rekey.json: {e:#}"),
                ),
            }
        }
        Answer::Http {
            status: status @ (400 | 404 | 429),
            ..
        } => {
            // 1.7, Decision A: a key minted in this look goes; a key an
            // earlier look sent stays.
            if minted
                && let Err(e) = write(records, permit, &record, index, RekeyState::Pending, None)
            {
                carry.say(at.label, format!("writing rekey.json: {e:#}"));
            }
            // FR-155 P3-4 — a 404 to a first request is read as the renewal
            // reads its own 404, "unsupported", and the next look waits the
            // renewal's interval. A 429, a 400 and a 404 to a replay keep the
            // retry period.
            let (period, wait) = if minted && status == 404 {
                ("the renewal's interval", at.settings.interval)
            } else {
                ("the retry period", at.settings.retry)
            };
            carry.look_after(wait);
            info!(
                org = %at.label,
                status,
                "credential rotation: the server rotates nothing now; the next look is after {period}, {}",
                span(wait)
            );
        }
        // No answer, a 5xx, a 403, a 2xx that carries no later generation:
        // the server may have committed, and the key stays (Decision A).
        answer => {
            if let Answer::Http {
                token: Some(token), ..
            } = &answer
            {
                crate::exec::register_secret(token);
            }
            warn!(
                org = %at.label,
                ?answer,
                "credential rotation: no answer finishes it; the next look sends the same key"
            );
        }
    }
    true
}

/// 1.5 — root's file holds `token`, or no longer has the enrollment: `state`
/// written with the key dropped, under the one-row lock (`permit`), and then
/// the slot.
fn finish(
    carry: &mut Carry,
    records: &mut dyn Records,
    permit: &WritePermit,
    at: &Look<'_>,
    (record, index): (&RekeyRecord, usize),
    state: RekeyState,
    token: String,
) {
    match write(records, permit, record, index, state, None) {
        Ok(()) => {
            carry.next_look = None;
            info!(org = %at.label, ?state, "credential rotation: new credentials in use");
        }
        Err(e) => carry.say(
            at.label,
            format!("writing rekey.json: {e:#}; the next look reads root's config"),
        ),
    }
    at.slot.set(token);
}

/// Step 2 of the re-key, while the loop of `label` is connected: `true` once
/// the loop is to end its connection, so that the look before the next one
/// asks. It then holds the one-row lock, and hands its permit to that look.
pub async fn reconnect_due(carry: &mut Carry, label: &str, slot: &TokenSlot, env: Env<'_>) -> bool {
    if carry.holding.is_some() {
        return true;
    }
    let Env {
        records,
        tokens,
        server,
        busy,
        now_unix,
        horizon,
        settings,
    } = env;
    let at = Look {
        label,
        slot,
        tokens,
        server,
        busy,
        now_unix,
        horizon,
        settings,
    };
    let found = find(&*records, label);
    carry.show(label, &found);
    let Found::Entry(record, index) = found else {
        return false;
    };
    let entry = &record.entries[index];
    if !carry.look_due() || !may_ask(carry, entry, &at) {
        return false;
    }
    // R0, before a connection ends for it: a first request waits for the
    // renewal.
    if entry.state == RekeyState::Pending
        && let Ok(Some(token)) = tokens.held(&named_of(entry)).await
        && crate::jwt_introspect::generation(&token).is_some_and(|g| g <= entry.from_gen)
        && !matches!(
            crate::token_renewal::due(&token, now_unix, horizon),
            Due::Later { .. }
        )
    {
        carry.look_after(RENEWAL_RECHECK);
        return false;
    }
    match records.try_lock() {
        Ok(Some(permit)) => {
            carry.holding = Some(permit);
            carry.planned = true;
            true
        }
        Ok(None) => false,
        Err(e) => {
            carry.say(label, format!("the one-row lock: {e:#}"));
            false
        }
    }
}

/// The daemon's config file as root's file: [`Tokens`] for
/// [`crate::remote_config::RemoteConfigServices`].
#[async_trait]
impl Tokens for crate::remote_config::RemoteConfigServices {
    async fn held(&self, named: &Named) -> anyhow::Result<Option<String>> {
        self.held_agent_token(
            &named.label,
            &named.server_url,
            &named.tenant_id,
            &named.agent_id,
        )
        .await
        .map_err(anyhow::Error::msg)
    }

    async fn save(
        &self,
        permit: &WritePermit,
        named: &Named,
        token: &str,
    ) -> anyhow::Result<Saved> {
        self.persist_rotated_token(
            permit,
            &named.server_url,
            &named.tenant_id,
            &named.agent_id,
            token.to_string(),
        )
        .await
        .map_err(anyhow::Error::msg)
    }
}

/// The server's `POST /api/agent/self/rotate`. A redirect is not followed:
/// the key and the token go to the enrollment's server only.
pub struct Http;

#[derive(serde::Deserialize)]
struct RotateBody {
    agent_token: String,
}

#[async_trait]
impl Server for Http {
    async fn rotate(&self, server_url: &str, token: &str, rotation_key: &str) -> Answer {
        let base = server_url.trim().trim_end_matches('/');
        let url = format!("{base}/api/agent/self/rotate");
        let client = match reqwest::Client::builder()
            .user_agent(concat!(
                "roomlerd-credential-rotation/",
                env!("CARGO_PKG_VERSION")
            ))
            .timeout(REQUEST_TIMEOUT)
            .redirect(reqwest::redirect::Policy::none())
            .build()
        {
            Ok(client) => client,
            Err(e) => {
                warn!(error = %e, "credential rotation: building the client");
                return Answer::None;
            }
        };
        let response = match client
            .post(&url)
            .bearer_auth(token)
            .json(&serde_json::json!({ "rotation_key": rotation_key }))
            .send()
            .await
        {
            Ok(response) => response,
            Err(e) => {
                warn!(error = %e, "credential rotation: no answer from the server");
                return Answer::None;
            }
        };
        let status = response.status();
        let token = if status.is_success() {
            response
                .json::<RotateBody>()
                .await
                .ok()
                .map(|body| body.agent_token)
                .filter(|token| !token.is_empty())
        } else {
            None
        };
        Answer::Http {
            status: status.as_u16(),
            token,
        }
    }
}

/// One enrollment loop's re-key, as [`crate::signaling::OrgCtx`] carries it:
/// inert, or active where root's daemon on a Mac carries one (`run_cmd`
/// decides). Every clone is the same loop's.
#[derive(Clone, Default)]
pub struct Rekey(Option<Arc<Active>>);

struct Active {
    settings: Settings,
    status: StatusCell,
    /// The loop's carry, and its own handle on root's records, whose every
    /// take of the one-row lock is an open of its own, so that two loops
    /// exclude each other.
    look: tokio::sync::Mutex<(Carry, Box<dyn Records>)>,
    bound: std::sync::Mutex<Option<Bound>>,
}

impl Active {
    fn bound(&self) -> Option<Bound> {
        self.bound.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// What a loop lends its re-key when it starts ([`Rekey::bind`]).
#[derive(Clone)]
pub struct Bound {
    /// The loop's label: its entry is the first of that label.
    pub label: String,
    /// The loop's live token.
    pub slot: TokenSlot,
    /// Root's config, as the loop's renewal reads and writes it.
    pub tokens: crate::remote_config::RemoteConfigServices,
    /// The daemon's sessions, for the live work FR-156 counts.
    pub rc_sessions: crate::rc_sessions::RcSessionRegistry,
    /// The renewal's horizon ([`crate::token_renewal::Settings::horizon`]).
    pub horizon: Option<Duration>,
}

/// Root's records on a Mac: `rekey.json` and the one-row lock, as a look
/// works with them, and `rekey.json` as `Status` reads it (#4876).
#[cfg(target_os = "macos")]
fn root_records() -> Option<(Box<dyn Records>, RecordReader)> {
    Some((
        Box::new(crate::one_row::DaemonRecords),
        RecordReader::new(|| crate::one_row::DaemonRecords.read()),
    ))
}

/// No other system carries the re-key.
#[cfg(not(target_os = "macos"))]
fn root_records() -> Option<(Box<dyn Records>, RecordReader)> {
    None
}

impl Rekey {
    pub fn inert() -> Self {
        Self(None)
    }

    /// A loop's re-key on `records`, whose `rekey.json` `record` reads for
    /// `Status`.
    pub fn new(settings: Settings, records: Box<dyn Records>, record: RecordReader) -> Self {
        let status = StatusCell::reading(record);
        Self(Some(Arc::new(Active {
            settings,
            status: status.clone(),
            look: tokio::sync::Mutex::new((Carry::new(status), records)),
            bound: std::sync::Mutex::new(None),
        })))
    }

    /// Root's daemon's re-key on a Mac; inert on every other system.
    pub fn for_root_daemon(settings: Settings) -> Self {
        match root_records() {
            Some((records, record)) => Self::new(settings, records, record),
            None => Self::inert(),
        }
    }

    pub fn active(&self) -> bool {
        self.0.is_some()
    }

    /// The loop's `credentials`, which its LocalAPI row reads, with root's
    /// record where the loop carries the re-key ([`StatusCell::word`]). An
    /// inert handle's reads as not reported.
    pub fn status(&self) -> StatusCell {
        self.0
            .as_ref()
            .map(|active| active.status.clone())
            .unwrap_or_default()
    }

    /// The loop lends what its looks read; a loop started again lends it
    /// again.
    pub fn bind(&self, bound: Bound) {
        if let Some(active) = &self.0 {
            *active.bound.lock().unwrap_or_else(|e| e.into_inner()) = Some(bound);
        }
    }

    /// Step 1 ([`before_connect`]), before a connect attempt that dials.
    /// `table_sessions`: the sessions the loop's own table holds
    /// (`SessionTable::len`).
    pub async fn before_connect(&self, table_sessions: usize) {
        self.before_connect_on(&Http, crate::busy::now, table_sessions)
            .await;
    }

    /// Step 2 ([`reconnect_due`]), on a poll while connected, with the same
    /// count.
    pub async fn reconnect_due(&self, table_sessions: usize) -> bool {
        self.reconnect_due_on(&Http, crate::busy::now, table_sessions)
            .await
    }

    /// Step 1 asking `server`, with FR-156's counts read by `counts`
    /// ([`crate::busy::now`] in production) and the remote-control sessions
    /// raised to `table_sessions` (FR-155 P3-3's reading,
    /// [`crate::key_order::with_table_sessions`]): on a one-row Mac the GUI
    /// worker's sessions are in the loop's table, and in no registry of this
    /// process.
    async fn before_connect_on(
        &self,
        server: &dyn Server,
        counts: fn(&crate::rc_sessions::RcSessionRegistry) -> Busy,
        table_sessions: usize,
    ) {
        let Some(active) = &self.0 else { return };
        let Some(bound) = active.bound() else { return };
        let mut look = active.look.lock().await;
        let (carry, records) = &mut *look;
        let env = Env {
            records: records.as_mut(),
            tokens: &bound.tokens,
            server,
            busy: crate::key_order::with_table_sessions(counts(&bound.rc_sessions), table_sessions),
            now_unix: chrono::Utc::now().timestamp(),
            horizon: bound.horizon,
            settings: active.settings,
        };
        before_connect(carry, &bound.label, &bound.slot, env).await;
    }

    /// Step 2 on the same seams and the same reading as
    /// [`Self::before_connect_on`].
    async fn reconnect_due_on(
        &self,
        server: &dyn Server,
        counts: fn(&crate::rc_sessions::RcSessionRegistry) -> Busy,
        table_sessions: usize,
    ) -> bool {
        let Some(active) = &self.0 else { return false };
        let Some(bound) = active.bound() else {
            return false;
        };
        let mut look = active.look.lock().await;
        let (carry, records) = &mut *look;
        let env = Env {
            records: records.as_mut(),
            tokens: &bound.tokens,
            server,
            busy: crate::key_order::with_table_sessions(counts(&bound.rc_sessions), table_sessions),
            now_unix: chrono::Utc::now().timestamp(),
            horizon: bound.horizon,
            settings: active.settings,
        };
        reconnect_due(carry, &bound.label, &bound.slot, env).await
    }

    /// How long until step 2's next poll: from what the loop's own last look
    /// read, never from `Status`'s word, which can read an entry this loop
    /// has not looked at yet (#4876). That entry's first look is this poll.
    pub fn poll_every(&self) -> Duration {
        match self.status().get() {
            Some(Credentials::RekeyPending) => POLL_WAITING,
            _ => POLL_IDLE,
        }
    }
}

/// Stand-ins for the cells: root's records and lock, root's file, the
/// server, and one log of what each did, in order.
#[cfg(test)]
pub(crate) mod testing {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::Mutex;
    use std::sync::atomic::AtomicBool;

    /// Now, for every token's life (unix seconds).
    pub(crate) const NOW: i64 = 1_790_000_000;
    pub(crate) const DAY: i64 = 86_400;

    /// A token as the server mints one, unsigned: the claims a look reads
    /// (`gen`, `iat`, `exp`), and a `jti` that names it in the log.
    pub(crate) fn token(gen_claim: Option<u32>, iat: i64, exp: i64, name: &str) -> String {
        use base64::Engine;
        let part = |v: serde_json::Value| {
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(v.to_string())
        };
        let mut claims =
            serde_json::json!({ "sub": "user-2", "iat": iat, "exp": exp, "jti": name });
        if let Some(g) = gen_claim {
            claims["gen"] = g.into();
        }
        format!(
            "{}.{}.c2ln",
            part(serde_json::json!({ "alg": "HS256", "typ": "JWT" })),
            part(claims)
        )
    }

    /// A token far from its renewal point: 355 days left of 365.
    pub(crate) fn fresh(gen_claim: Option<u32>, name: &str) -> String {
        token(gen_claim, NOW - 10 * DAY, NOW + 355 * DAY, name)
    }

    /// The name [`token`] gave it, or `?`.
    pub(crate) fn name_of(token: &str) -> String {
        crate::jwt_introspect::parse_unverified(token)
            .ok()
            .and_then(|v| v.jti)
            .unwrap_or_else(|| "?".into())
    }

    /// The live work FR-156 counts, each kind alone: M18's cells, P3-2's and
    /// P3-3's, read the same five.
    pub(crate) fn each_kind_of_live_work() -> [Busy; 5] {
        [
            Busy {
                rc_sessions: 1,
                ..Busy::IDLE
            },
            Busy {
                ssh_connections: 1,
                ..Busy::IDLE
            },
            Busy {
                tunnel_flows: 1,
                ..Busy::IDLE
            },
            Busy {
                exec_runs: 1,
                ..Busy::IDLE
            },
            Busy {
                work: 1,
                ..Busy::IDLE
            },
        ]
    }

    /// What the fault does to the effect it falls on, as `one_row`'s fake
    /// has it (`Fake::fault_at`).
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(crate) enum Fault {
        /// That effect fails and changes nothing, and the look goes on as it
        /// does after that error.
        Fail,
        /// The look stops there, as at a kill or a power loss: that effect
        /// and every one after it change nothing.
        Stop,
    }

    #[derive(Default)]
    struct Book {
        events: Vec<String>,
        effects: usize,
        fault: Option<(usize, Fault)>,
        stopped: bool,
    }

    /// One log for every stand-in, with the fault knob: the n-th effect that
    /// may change something (a write of `rekey.json`, the request, a save)
    /// from [`Log::fault_at`] on fails, or the look stops there.
    #[derive(Clone, Default)]
    pub(crate) struct Log(Arc<Mutex<Book>>);

    impl Log {
        pub(crate) fn push(&self, event: String) {
            self.book().events.push(event);
        }

        pub(crate) fn events(&self) -> Vec<String> {
            self.book().events.clone()
        }

        pub(crate) fn fault_at(&self, n: usize, how: Fault) {
            let mut b = self.book();
            b.effects = 0;
            b.fault = Some((n, how));
            b.stopped = false;
        }

        pub(crate) fn clear_fault(&self) {
            let mut b = self.book();
            b.fault = None;
            b.stopped = false;
        }

        /// One effect that may change something: `Err`, with nothing
        /// changed, when the fault falls on it or the look has stopped.
        pub(crate) fn effect(&self, what: &str) -> anyhow::Result<()> {
            let mut b = self.book();
            if b.stopped {
                anyhow::bail!("the look has stopped (the test said so)");
            }
            b.effects += 1;
            if let Some((n, how)) = b.fault
                && n == b.effects
            {
                b.stopped = how == Fault::Stop;
                anyhow::bail!("{what} failed (the test said so)");
            }
            Ok(())
        }

        fn book(&self) -> std::sync::MutexGuard<'_, Book> {
            self.0.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    /// The token `slot` holds, by name, for a log line.
    fn slot_note(slot: &Option<TokenSlot>) -> String {
        slot.as_ref()
            .map(|s| format!(" slot={}", name_of(&s.get())))
            .unwrap_or_default()
    }

    /// Each entry of a `rekey.json`, for a log line: its label, its state and
    /// whether it carries a key.
    fn entries_of(bytes: &[u8]) -> String {
        match serde_json::from_slice::<crate::one_row::RekeyRecord>(bytes) {
            Ok(record) => record
                .entries
                .iter()
                .map(|e| {
                    format!(
                        "{} {:?}{}",
                        e.label,
                        e.state,
                        if e.rotation_key.is_some() { " key" } else { "" }
                    )
                })
                .collect::<Vec<_>>()
                .join(", "),
            Err(_) => "(does not parse)".into(),
        }
    }

    /// The one-row lock as one open of it holds it: held while a permit it
    /// gave is alive, and let go as that permit drops.
    #[derive(Clone, Default)]
    pub(crate) struct LockFlag(Arc<AtomicBool>);

    impl LockFlag {
        /// The lock, tried once: a permit, or `None` while one it gave is
        /// alive.
        pub(crate) fn take(&self) -> Option<WritePermit> {
            if self.0.swap(true, Ordering::SeqCst) {
                return None;
            }
            Some(WritePermit::for_test(LetGo(self.0.clone())))
        }

        /// A permit it gave is alive.
        pub(crate) fn held(&self) -> bool {
            self.0.load(Ordering::SeqCst)
        }
    }

    /// What a stand-in's permit holds: the flag it clears as it drops.
    struct LetGo(Arc<AtomicBool>);

    impl Drop for LetGo {
        fn drop(&mut self) {
            self.0.store(false, Ordering::SeqCst);
        }
    }

    /// Root's `rekey.json` and the one-row lock.
    pub(crate) struct Records {
        /// `rekey.json`: what a look reads and writes, what another writer
        /// writes ([`Records::put`]) and what `Status` reads
        /// ([`Records::reader`]).
        file: Arc<Mutex<Option<Vec<u8>>>>,
        /// Another process holds the one-row lock.
        pub(crate) elsewhere: bool,
        /// This look's own open of it.
        pub(crate) lock: LockFlag,
        pub(crate) log: Log,
        /// The live slot, read at each write for the log.
        pub(crate) slot: Option<TokenSlot>,
    }

    impl Records {
        pub(crate) fn new(bytes: Vec<u8>, log: Log) -> Self {
            Self {
                file: Arc::new(Mutex::new(Some(bytes))),
                elsewhere: false,
                lock: LockFlag::default(),
                log,
                slot: None,
            }
        }

        /// `rekey.json` as it is now; `None` when it is not there.
        pub(crate) fn bytes(&self) -> Option<Vec<u8>> {
            self.file.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        /// Another writer's write of `rekey.json`, or its removal (`None`).
        pub(crate) fn put(&self, bytes: Option<Vec<u8>>) {
            *self.file.lock().unwrap_or_else(|e| e.into_inner()) = bytes;
        }

        /// `rekey.json` as `Status` reads it: the same file.
        pub(crate) fn reader(&self) -> super::RecordReader {
            let file = self.file.clone();
            super::RecordReader::new(move || {
                Ok(file.lock().unwrap_or_else(|e| e.into_inner()).clone())
            })
        }
    }

    /// The cell of a loop that carries the re-key, whose last look read
    /// `last`. Its reader reads nothing: a test hands [`word`] the read.
    pub(crate) fn carried(last: Option<Credentials>) -> StatusCell {
        let cell = StatusCell::reading(super::RecordReader::new(|| Ok(None)));
        cell.set(last);
        cell
    }

    /// The word `Status` gives `label`'s row of `cell` with `rekey.json` as
    /// `read` came back.
    pub(crate) fn word(
        cell: &StatusCell,
        label: &str,
        read: anyhow::Result<Option<Vec<u8>>>,
    ) -> Option<Credentials> {
        cell.word(label, &Snapshot::of(read))
    }

    impl super::Records for Records {
        fn read(&self) -> anyhow::Result<Option<Vec<u8>>> {
            Ok(self.bytes())
        }

        fn try_lock(&mut self) -> anyhow::Result<Option<WritePermit>> {
            if self.elsewhere {
                return Ok(None);
            }
            Ok(self.lock.take())
        }

        fn replace(&mut self, _permit: &WritePermit, bytes: &[u8]) -> anyhow::Result<()> {
            assert!(
                self.lock.held(),
                "rekey.json is written only under the one-row lock"
            );
            self.log.effect("write")?;
            self.put(Some(bytes.to_vec()));
            self.log.push(format!(
                "write {}{}",
                entries_of(bytes),
                slot_note(&self.slot)
            ));
            Ok(())
        }
    }

    /// Root's file: the enrollments it holds, each with its token.
    pub(crate) struct Tokens {
        file: Mutex<Vec<(Named, String)>>,
        pub(crate) log: Log,
        /// The live slot, read at each save for the log.
        pub(crate) slot: Option<TokenSlot>,
    }

    impl Tokens {
        pub(crate) fn holding(file: Vec<(Named, String)>, log: Log) -> Self {
            Self {
                file: Mutex::new(file),
                log,
                slot: None,
            }
        }

        /// The token root's file holds for `label`.
        pub(crate) fn token_of(&self, label: &str) -> Option<String> {
            self.file()
                .iter()
                .find(|(n, _)| n.label == label)
                .map(|(_, t)| t.clone())
        }

        /// Root's file holds `token` for `label` now (a renewal saved it).
        pub(crate) fn put(&self, label: &str, token: String) {
            if let Some((_, t)) = self.file().iter_mut().find(|(n, _)| n.label == label) {
                *t = token;
            }
        }

        fn file(&self) -> std::sync::MutexGuard<'_, Vec<(Named, String)>> {
            self.file.lock().unwrap_or_else(|e| e.into_inner())
        }
    }

    #[async_trait]
    impl super::Tokens for Tokens {
        async fn held(&self, named: &Named) -> anyhow::Result<Option<String>> {
            Ok(self
                .file()
                .iter()
                .find(|(n, _)| n == named)
                .map(|(_, t)| t.clone()))
        }

        async fn save(
            &self,
            _permit: &WritePermit,
            named: &Named,
            token: &str,
        ) -> anyhow::Result<Saved> {
            self.log.effect("save")?;
            let note = slot_note(&self.slot);
            let mut file = self.file();
            let Some((_, held)) = file.iter_mut().find(|(n, _)| n == named) else {
                return Ok(Saved::NotHeld);
            };
            *held = token.to_string();
            drop(file);
            self.log.push(format!("save {}{note}", name_of(token)));
            Ok(Saved::Saved)
        }
    }

    /// What the stand-in server does with the next request.
    pub(crate) enum Step {
        Answer(Answer),
        /// As the route does: the first request commits with its key and
        /// answers the next generation's token; one with the same key again
        /// is a replay, answered the same; one with another key is refused.
        /// `lose`: the answer never reaches the device.
        Commit {
            lose: bool,
        },
    }

    /// The server's rotate route.
    pub(crate) struct Server {
        steps: Mutex<VecDeque<Step>>,
        /// The key the rotation it made was committed with.
        committed: Mutex<Option<String>>,
        /// The next generation's token, as a commit answers it.
        rotated: String,
        /// Each request: the token and the key it carried.
        asked: Mutex<Vec<(String, String)>>,
        log: Log,
    }

    impl Server {
        /// Answers `steps` in turn, then commits ([`Step::Commit`]).
        pub(crate) fn new(rotated: String, steps: Vec<Step>, log: Log) -> Self {
            Self {
                steps: Mutex::new(steps.into()),
                committed: Mutex::new(None),
                rotated,
                asked: Mutex::new(Vec::new()),
                log,
            }
        }

        pub(crate) fn asked(&self) -> Vec<(String, String)> {
            self.asked.lock().unwrap_or_else(|e| e.into_inner()).clone()
        }

        /// How many rotations it made: one per generation at most.
        pub(crate) fn commits(&self) -> usize {
            usize::from(
                self.committed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .is_some(),
            )
        }
    }

    #[async_trait]
    impl super::Server for Server {
        async fn rotate(&self, _server_url: &str, token: &str, rotation_key: &str) -> Answer {
            if self.log.effect("request").is_err() {
                // The request never left.
                return Answer::None;
            }
            self.asked
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push((token.to_string(), rotation_key.to_string()));
            self.log.push(format!("request {}", name_of(token)));
            let step = self
                .steps
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .pop_front()
                .unwrap_or(Step::Commit { lose: false });
            match step {
                Step::Answer(answer) => answer,
                Step::Commit { lose } => {
                    let mut committed = self.committed.lock().unwrap_or_else(|e| e.into_inner());
                    if committed.is_none() {
                        *committed = Some(rotation_key.to_string());
                    } else if committed.as_deref() != Some(rotation_key) {
                        return Answer::Http {
                            status: 401,
                            token: None,
                        };
                    }
                    if lose {
                        Answer::None
                    } else {
                        Answer::Http {
                            status: 200,
                            token: Some(self.rotated.clone()),
                        }
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::{
        DAY, Fault, Log, NOW, Step, carried, each_kind_of_live_work, fresh, name_of, token,
    };
    use super::*;
    use crate::one_row::{RECORD_FORMAT, RekeyEntry, RekeyRecord, RekeyState, RotationKey};

    const SERVER: &str = "https://roomler.test";
    const LABEL: &str = "contoso";
    /// A rotation key an earlier look left: the base64 of 32 bytes.
    const KEY: &str = "S2V5LWJ5dGVzLW9mLWEtcm90YXRpb24taW4tdGVzdHM=";

    fn named() -> Named {
        Named {
            label: LABEL.into(),
            server_url: SERVER.into(),
            tenant_id: "t2".into(),
            agent_id: "user-2".into(),
        }
    }

    /// A token past its renewal point: 65 days left of 365.
    fn due(gen_claim: Option<u32>, name: &str) -> String {
        token(gen_claim, NOW - 300 * DAY, NOW + 65 * DAY, name)
    }

    /// `rekey.json` with `contoso`'s entry, moved at generation 0.
    fn record(state: RekeyState, key: Option<&str>) -> Vec<u8> {
        serde_json::to_vec_pretty(&RekeyRecord {
            v: RECORD_FORMAT,
            entries: vec![RekeyEntry {
                label: LABEL.into(),
                server_url: SERVER.into(),
                tenant_id: "t2".into(),
                agent_id: "user-2".into(),
                from_gen: 0,
                state,
                rotation_key: key.map(|k| RotationKey::new(k.into())),
                release: "test".into(),
                at: "2026-11-29T00:00:00Z".into(),
            }],
        })
        .unwrap()
    }

    /// One moved enrollment's loop: root's file holds `contoso` at
    /// generation 0 (`g0`) and the slot holds that token; the server answers
    /// as `steps` say, then commits with `g1`.
    struct Rig {
        records: testing::Records,
        tokens: testing::Tokens,
        server: testing::Server,
        slot: TokenSlot,
        carry: Carry,
        busy: Busy,
        settings: Settings,
        log: Log,
    }

    impl Rig {
        fn new(state: RekeyState, key: Option<&str>, steps: Vec<Step>) -> Self {
            Self::with_token(state, key, steps, fresh(Some(0), "g0"))
        }

        fn with_token(
            state: RekeyState,
            key: Option<&str>,
            steps: Vec<Step>,
            held: String,
        ) -> Self {
            let log = Log::default();
            let slot = TokenSlot::new(held.clone());
            let mut records = testing::Records::new(record(state, key), log.clone());
            records.slot = Some(slot.clone());
            let mut tokens = testing::Tokens::holding(vec![(named(), held)], log.clone());
            tokens.slot = Some(slot.clone());
            let carry = Carry::new(StatusCell::reading(records.reader()));
            Self {
                records,
                tokens,
                server: testing::Server::new(fresh(Some(1), "g1"), steps, log.clone()),
                slot,
                carry,
                busy: Busy::IDLE,
                settings: Settings::default(),
                log,
            }
        }

        /// `contoso`'s `credentials` as `Status` reports them now: one read
        /// of root's record through the loop's cell (#4876).
        fn word(&self) -> Option<Credentials> {
            let read = Snapshot::read(self.carry.status.reader().as_ref());
            self.carry.status.word(LABEL, &read)
        }

        /// Step 1: the look before a connect attempt.
        async fn look(&mut self) {
            let env = Env {
                records: &mut self.records,
                tokens: &self.tokens,
                server: &self.server,
                busy: self.busy,
                now_unix: NOW,
                horizon: None,
                settings: self.settings,
            };
            before_connect(&mut self.carry, LABEL, &self.slot, env).await;
        }

        /// Step 2: does the connected loop end its connection now?
        async fn due(&mut self) -> bool {
            let env = Env {
                records: &mut self.records,
                tokens: &self.tokens,
                server: &self.server,
                busy: self.busy,
                now_unix: NOW,
                horizon: None,
                settings: self.settings,
            };
            reconnect_due(&mut self.carry, LABEL, &self.slot, env).await
        }

        /// The entry, as `rekey.json` holds it now; it parses.
        fn entry(&self) -> RekeyEntry {
            let bytes = self.records.bytes().expect("rekey.json is there");
            let record: RekeyRecord = serde_json::from_slice(&bytes).expect("rekey.json parses");
            assert_eq!(record.v, RECORD_FORMAT);
            record
                .entries
                .into_iter()
                .find(|e| e.label == LABEL)
                .expect("the entry is there")
        }

        fn key(&self) -> Option<String> {
            self.entry().rotation_key.map(|k| k.as_str().to_string())
        }

        fn asked(&self) -> Vec<(String, String)> {
            self.server.asked()
        }

        /// The token root's file holds for the entry.
        fn file_token(&self) -> String {
            self.tokens.token_of(LABEL).expect("root's file holds it")
        }

        /// The daemon starts again: its slot is what root's file holds, and
        /// nothing is carried over.
        fn restart(&mut self) {
            self.log.clear_fault();
            self.slot.set(self.file_token());
            self.carry = Carry::new(StatusCell::reading(self.records.reader()));
        }
    }

    fn is_rotation_key(key: &str) -> bool {
        use base64::Engine;
        base64::engine::general_purpose::STANDARD
            .decode(key)
            .is_ok_and(|bytes| bytes.len() == 32)
    }

    /// FR-155 P3-2 (M9) — the re-key takes the one-row lock without waiting:
    /// while another process holds it, no request, and no planned reconnect;
    /// once it is free, one request, and the lock is let go after it.
    #[tokio::test(start_paused = true)]
    async fn the_rekey_waits_for_the_one_row_lock() {
        let mut r = Rig::new(RekeyState::Pending, None, vec![]);
        r.records.elsewhere = true;
        r.look().await;
        assert!(r.asked().is_empty(), "the lock held: {:?}", r.log.events());
        assert_eq!(r.entry().state, RekeyState::Pending);
        assert!(!r.due().await, "the lock held: a reconnect was planned");

        r.records.elsewhere = false;
        r.look().await;
        assert_eq!(r.asked().len(), 1, "the lock free: one request");
        assert!(!r.records.lock.held(), "the lock is let go after the look");
    }

    /// FR-155 P3-2 (M10) — `requested` with its key is written before the
    /// request, then the save, then `done` with the key dropped, then the
    /// slot. A stop, or an error, at each of those effects leaves a
    /// `rekey.json` that parses, and the looks after it finish the re-key
    /// with one rotation.
    #[tokio::test(start_paused = true)]
    async fn the_rotation_key_is_kept_before_the_request() {
        let mut r = Rig::new(RekeyState::Pending, None, vec![]);
        r.look().await;
        assert_eq!(
            r.log.events(),
            [
                "write contoso Requested key slot=g0",
                "request g0",
                "save g1 slot=g0",
                "write contoso Done slot=g0",
            ],
            "the order of the look's effects"
        );
        let asked = r.asked();
        assert!(
            is_rotation_key(&asked[0].1),
            "the key is the base64 of 32 bytes"
        );
        assert_eq!(r.entry().state, RekeyState::Done);
        assert_eq!(r.key(), None, "the key is dropped at done");
        assert_eq!(name_of(&r.slot.get()), "g1", "the slot, last");
        assert_eq!(r.carry.status.get(), Some(Credentials::Current));

        for how in [Fault::Stop, Fault::Fail] {
            for n in 1..=4 {
                let mut r = Rig::new(RekeyState::Pending, None, vec![]);
                r.log.fault_at(n, how);
                r.look().await;
                let left = r.entry();
                if how == Fault::Stop {
                    r.restart();
                } else {
                    r.log.clear_fault();
                }
                for _ in 0..2 {
                    if r.entry().state != RekeyState::Done {
                        r.look().await;
                    }
                }
                assert_eq!(
                    r.entry().state,
                    RekeyState::Done,
                    "{how:?} at effect {n}, which left {:?}: {:?}",
                    left.state,
                    r.log.events()
                );
                assert_eq!(r.key(), None, "{how:?} at effect {n}");
                assert_eq!(name_of(&r.file_token()), "g1", "{how:?} at effect {n}");
                assert_eq!(name_of(&r.slot.get()), "g1", "{how:?} at effect {n}");
                assert_eq!(r.server.commits(), 1, "{how:?} at effect {n}: one rotation");
                let keys: std::collections::HashSet<String> =
                    r.asked().into_iter().map(|(_, k)| k).collect();
                assert_eq!(
                    keys.len(),
                    1,
                    "{how:?} at effect {n}: every request, one key"
                );
            }
        }
    }

    /// FR-155 P3-2 (M11) — the first request reaches the server, which
    /// commits, and its answer is lost: the next look sends the same key,
    /// gets the next generation, and saves it.
    #[tokio::test(start_paused = true)]
    async fn a_lost_answer_is_asked_again_with_the_same_key() {
        let mut r = Rig::new(RekeyState::Pending, None, vec![Step::Commit { lose: true }]);
        r.look().await;
        assert_eq!(
            r.entry().state,
            RekeyState::Requested,
            "{:?}",
            r.log.events()
        );
        let key = r.key().expect("the key is kept");
        assert_eq!(
            name_of(&r.slot.get()),
            "g0",
            "the row goes on with its token"
        );

        r.look().await;
        let asked = r.asked();
        assert_eq!(asked.len(), 2, "{:?}", r.log.events());
        assert_eq!(asked[1].1, key, "the same key");
        assert_eq!(r.entry().state, RekeyState::Done);
        assert_eq!(name_of(&r.file_token()), "g1", "saved");
        assert_eq!(name_of(&r.slot.get()), "g1");
        assert_eq!(r.server.commits(), 1);
    }

    /// FR-155 P3-2 (M12) — a 401: `refused`, the key dropped, `Status` reads
    /// `rekey_refused`, and the loop goes on with its token, asking nothing
    /// more.
    #[tokio::test(start_paused = true)]
    async fn a_refused_rotation_is_recorded_and_the_enrollment_keeps_running() {
        let mut r = Rig::new(
            RekeyState::Pending,
            None,
            vec![Step::Answer(Answer::Http {
                status: 401,
                token: None,
            })],
        );
        r.look().await;
        assert_eq!(r.asked().len(), 1, "{:?}", r.log.events());
        assert_eq!(r.entry().state, RekeyState::Refused);
        assert_eq!(r.key(), None);
        assert_eq!(r.carry.status.get(), Some(Credentials::RekeyRefused));
        assert_eq!(name_of(&r.slot.get()), "g0", "the loop goes on");
        assert!(!r.slot.is_refused());
        r.look().await;
        assert!(!r.due().await);
        assert_eq!(r.asked().len(), 1, "nothing more is asked");
    }

    /// FR-155 P3-2 (M13, Decision A) — a 429 or a 400 to the first request
    /// with a new key: `pending` again, the key dropped, `Status` reads
    /// `rekey_pending`, and neither a reconnect nor a request is made before
    /// the retry period; after it, the reconnect is planned. FR-155 P3-4: a
    /// 404 is M58's, and this is its control, the retry period standing for
    /// these two.
    #[tokio::test(start_paused = true)]
    async fn a_server_that_does_not_rotate_now_leaves_the_rekey_pending() {
        for status in [429, 400] {
            let mut r = Rig::new(
                RekeyState::Pending,
                None,
                vec![Step::Answer(Answer::Http {
                    status,
                    token: None,
                })],
            );
            r.look().await;
            assert_eq!(r.asked().len(), 1, "{status}: {:?}", r.log.events());
            assert_eq!(r.entry().state, RekeyState::Pending, "{status}");
            assert_eq!(r.key(), None, "{status}: the key is dropped");
            assert_eq!(
                r.carry.status.get(),
                Some(Credentials::RekeyPending),
                "{status}"
            );
            assert!(!r.due().await, "{status}: a reconnect at once");
            r.look().await;
            assert_eq!(
                r.asked().len(),
                1,
                "{status}: a reconnect asks before the period"
            );
            tokio::time::advance(r.settings.retry - Duration::from_secs(1)).await;
            assert!(!r.due().await, "{status}: a reconnect before the period");
            tokio::time::advance(Duration::from_secs(2)).await;
            assert!(r.due().await, "{status}: after the period, the reconnect");
        }
    }

    /// FR-155 P3-4 (M58) — a 404 to the first request with a new key: the
    /// entry is `pending` again, the key dropped, and `Status` reads
    /// `rekey_pending`. Its next look is the renewal's interval away, as the
    /// renewal looks again after its own 404: no reconnect is planned at the
    /// retry period's end, nor up to 1 s before the interval's end, and a
    /// look on a reconnect meanwhile asks nothing. After the interval, the
    /// reconnect is planned, and the look before the next connect asks.
    #[tokio::test(start_paused = true)]
    async fn a_404_to_a_first_request_looks_again_after_the_renewals_interval() {
        let interval = crate::token_renewal::Settings::default().interval;
        let mut r = Rig::new(
            RekeyState::Pending,
            None,
            vec![Step::Answer(Answer::Http {
                status: 404,
                token: None,
            })],
        );
        assert!(
            interval > r.settings.retry,
            "the renewal's interval is the longer period"
        );
        r.look().await;
        assert_eq!(r.asked().len(), 1, "{:?}", r.log.events());
        assert_eq!(r.entry().state, RekeyState::Pending);
        assert_eq!(r.key(), None, "the key is dropped");
        assert_eq!(r.carry.status.get(), Some(Credentials::RekeyPending));
        assert!(!r.due().await, "a reconnect at once");
        r.look().await;
        assert_eq!(r.asked().len(), 1, "a reconnect at once asks");

        tokio::time::advance(r.settings.retry).await;
        assert!(
            !r.due().await,
            "a reconnect planned at the retry period's end"
        );
        r.look().await;
        assert_eq!(
            r.asked().len(),
            1,
            "a reconnect at the retry period's end asks"
        );

        tokio::time::advance(interval - r.settings.retry - Duration::from_secs(1)).await;
        assert!(
            !r.due().await,
            "a reconnect planned 1 s before the interval's end"
        );
        r.look().await;
        assert_eq!(
            r.asked().len(),
            1,
            "a reconnect 1 s before the interval's end asks"
        );

        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(r.due().await, "after the interval, the reconnect");
        r.look().await;
        assert_eq!(
            r.asked().len(),
            2,
            "after the interval, the look asks: {:?}",
            r.log.events()
        );
    }

    /// FR-155 P3-4 (M59, Decision A) — a 404 to a replay, a `requested`
    /// entry's key sent again: the entry stays `requested` with the same key,
    /// and step 2 plans its reconnect after the retry period, as before. The
    /// control for M58: a 404 to a key an earlier look sent keeps the retry
    /// period.
    #[tokio::test(start_paused = true)]
    async fn a_404_to_a_replay_keeps_the_key_and_the_retry_period() {
        let mut r = Rig::new(
            RekeyState::Requested,
            Some(KEY),
            vec![Step::Answer(Answer::Http {
                status: 404,
                token: None,
            })],
        );
        r.look().await;
        let asked = r.asked();
        assert_eq!(asked.len(), 1, "{:?}", r.log.events());
        assert_eq!(asked[0].1, KEY, "the replay sends the entry's key");
        assert_eq!(r.entry().state, RekeyState::Requested);
        assert_eq!(r.key().as_deref(), Some(KEY), "the same key");
        assert_eq!(r.carry.status.get(), Some(Credentials::RekeyPending));
        assert!(!r.due().await, "a reconnect at once");
        tokio::time::advance(r.settings.retry - Duration::from_secs(1)).await;
        assert!(!r.due().await, "a reconnect before the retry period");
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(r.due().await, "after the retry period, the reconnect");
    }

    /// FR-155 P3-2 (M17) — generations, never bytes: root's file holding a
    /// renewed token of `from_gen` is no reason for `done`, and the look asks
    /// with that token; a token above `from_gen` is `done` with no request; a
    /// renewal saved between the request and the save does not keep the new
    /// generation's token out of root's file.
    #[tokio::test(start_paused = true)]
    async fn a_renewed_token_of_the_same_generation_leaves_the_rekey_pending() {
        let mut r = Rig::with_token(
            RekeyState::Pending,
            None,
            vec![Step::Answer(Answer::Http {
                status: 404,
                token: None,
            })],
            fresh(Some(0), "g0-renewed"),
        );
        r.look().await;
        let asked = r.asked();
        assert_eq!(asked.len(), 1, "{:?}", r.log.events());
        assert_eq!(name_of(&asked[0].0), "g0-renewed");
        assert_eq!(r.entry().state, RekeyState::Pending);
        assert!(
            !r.log.events().iter().any(|e| e.contains("Done")),
            "{:?}",
            r.log.events()
        );

        let mut r = Rig::with_token(RekeyState::Pending, None, vec![], fresh(Some(1), "g1-file"));
        r.look().await;
        assert!(r.asked().is_empty(), "{:?}", r.log.events());
        assert_eq!(r.entry().state, RekeyState::Done);
        assert_eq!(name_of(&r.slot.get()), "g1-file");

        renewal_between_the_request_and_the_save().await;
    }

    /// M17's third part, on a real config file and the daemon's own save.
    async fn renewal_between_the_request_and_the_save() {
        struct Renews {
            remote_cfg: crate::remote_config::RemoteConfigServices,
            asked: std::sync::Mutex<usize>,
        }
        #[async_trait]
        impl super::Server for Renews {
            async fn rotate(&self, _url: &str, token: &str, _key: &str) -> Answer {
                *self.asked.lock().unwrap() += 1;
                // FR-155 P3b — a renewal saved while the look's request is out,
                // as with the one-row write lock's switch at 0: a permit of
                // no lock.
                let unlocked = crate::one_row::write::Gate::off()
                    .try_take()
                    .expect("a gate that is off is never held");
                let renewed = self
                    .remote_cfg
                    .persist_agent_token(
                        &unlocked,
                        SERVER,
                        "t2",
                        "user-2",
                        token,
                        fresh(Some(0), "g0-renewed"),
                    )
                    .await;
                assert_eq!(
                    renewed,
                    Ok(crate::remote_config::TokenWrite::Saved),
                    "the renewal saved"
                );
                Answer::Http {
                    status: 200,
                    token: Some(fresh(Some(1), "g1")),
                }
            }
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.orgs.push(crate::config::OrgEntry {
            label: LABEL.into(),
            server_url: SERVER.into(),
            ws_url: None,
            agent_token: fresh(Some(0), "g0"),
            agent_id: "user-2".into(),
            tenant_id: "t2".into(),
            enabled: true,
            overlay_mode: crate::config::OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        });
        crate::config::save(&path, &cfg).unwrap();
        let remote_cfg = crate::remote_config::RemoteConfigServices::new(
            path.clone(),
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            false,
        );
        let server = Renews {
            remote_cfg: remote_cfg.clone(),
            asked: std::sync::Mutex::new(0),
        };
        let log = Log::default();
        let mut records = testing::Records::new(record(RekeyState::Pending, None), log);
        let slot = TokenSlot::new(fresh(Some(0), "g0"));
        let mut carry = Carry::new(StatusCell::default());
        let env = Env {
            records: &mut records,
            tokens: &remote_cfg,
            server: &server,
            busy: Busy::IDLE,
            now_unix: NOW,
            horizon: None,
            settings: Settings::default(),
        };
        before_connect(&mut carry, LABEL, &slot, env).await;
        assert_eq!(*server.asked.lock().unwrap(), 1, "one request");
        let stored = remote_cfg
            .stored_agent_token(SERVER, "t2", "user-2")
            .await
            .unwrap_or_default();
        assert_eq!(
            name_of(&stored),
            "g1",
            "the next generation's token is in root's file"
        );
        assert_eq!(name_of(&slot.get()), "g1");
    }

    /// FR-155 P3-2 (M18, Q1, Decision B) — live work as FR-156 counts it: no
    /// planned reconnect and no request, and the loop connects with its
    /// current token; with none, the re-key runs. A `requested` entry with
    /// live work asks again only once its token is refused.
    #[tokio::test(start_paused = true)]
    async fn a_rekey_waits_while_the_entry_holds_a_session() {
        for busy in each_kind_of_live_work() {
            let mut r = Rig::new(RekeyState::Pending, None, vec![]);
            r.busy = busy;
            assert!(!r.due().await, "{busy}: a reconnect was planned");
            r.look().await;
            assert!(r.asked().is_empty(), "{busy}: {:?}", r.log.events());
            assert_eq!(name_of(&r.slot.get()), "g0", "{busy}: the current token");
            r.busy = Busy::IDLE;
            assert!(r.due().await, "{busy}: the work ended, the reconnect");
            r.look().await;
            assert_eq!(r.asked().len(), 1, "{busy}: the work ended, the re-key");
            assert_eq!(r.entry().state, RekeyState::Done, "{busy}");
        }

        for busy in each_kind_of_live_work() {
            let mut r = Rig::new(RekeyState::Requested, Some(KEY), vec![]);
            r.busy = busy;
            r.look().await;
            assert!(r.asked().is_empty(), "{busy}: {:?}", r.log.events());
            assert!(r.slot.mark_refused(&r.slot.get()));
            r.look().await;
            let asked = r.asked();
            assert_eq!(asked.len(), 1, "{busy}: the token refused, asked again");
            assert_eq!(asked[0].1, KEY, "{busy}: with its key");
        }
    }

    /// FR-155 P3-2 (M49, R1) — live work counts the sessions the loop's own
    /// table holds, which root's registry does not hold on a one-row Mac (the
    /// GUI worker's): with one there, no planned reconnect and no first
    /// request; with it gone, the re-key runs. Through the handle a loop
    /// holds, on a config in a temp folder; and the loop hands both steps
    /// that count.
    #[tokio::test(start_paused = true)]
    async fn live_work_counts_the_sessions_the_loops_table_holds() {
        // FR-156's counts as root's registry gives them, and nothing else the
        // process serves.
        fn registry_only(rc_sessions: &crate::rc_sessions::RcSessionRegistry) -> Busy {
            Busy {
                rc_sessions: rc_sessions.list().len(),
                ..Busy::IDLE
            }
        }

        // The handle reads the wall clock, so the token's life is set
        // around it: 355 days left of 365.
        let now = chrono::Utc::now().timestamp();
        let g0 = token(Some(0), now - 10 * DAY, now + 355 * DAY, "g0");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut cfg = crate::config::test_fixture();
        cfg.orgs.push(crate::config::OrgEntry {
            label: LABEL.into(),
            server_url: SERVER.into(),
            ws_url: None,
            agent_token: g0.clone(),
            agent_id: "user-2".into(),
            tenant_id: "t2".into(),
            enabled: true,
            overlay_mode: crate::config::OrgOverlayMode::Off,
            overlay_wg_secret_key: None,
            overlay_wg_key_epoch: 0,
            overlay_advertised_routes: Vec::new(),
            overlay_exit_node_enabled: false,
            advertise_routes: Vec::new(),
            netstack_socks_port: None,
        });
        crate::config::save(&path, &cfg).unwrap();
        let tokens = crate::remote_config::RemoteConfigServices::new(
            path,
            Arc::new(tokio::sync::Mutex::new(())),
            false,
            false,
        );
        let log = Log::default();
        let server = testing::Server::new(fresh(Some(1), "g1"), vec![], log.clone());
        let slot = TokenSlot::new(g0);
        let records = testing::Records::new(record(RekeyState::Pending, None), log.clone());
        let reader = records.reader();
        let rekey = Rekey::new(Settings::default(), Box::new(records), reader);
        rekey.bind(Bound {
            label: LABEL.into(),
            slot: slot.clone(),
            tokens: tokens.clone(),
            rc_sessions: crate::rc_sessions::RcSessionRegistry::new(),
            horizon: None,
        });

        // One session in the loop's table, none in root's registry.
        assert!(
            !rekey.reconnect_due_on(&server, registry_only, 1).await,
            "a session in the loop's table: a reconnect was planned"
        );
        rekey.before_connect_on(&server, registry_only, 1).await;
        assert!(
            server.asked().is_empty(),
            "a session in the loop's table: {:?}",
            log.events()
        );
        assert_eq!(log.events(), Vec::<String>::new(), "nothing is written");
        assert_eq!(name_of(&slot.get()), "g0", "the current token");

        // The session gone: the re-key runs.
        assert!(
            rekey.reconnect_due_on(&server, registry_only, 0).await,
            "the session gone: the reconnect"
        );
        rekey.before_connect_on(&server, registry_only, 0).await;
        let asked = server.asked();
        assert_eq!(asked.len(), 1, "the session gone: one request");
        assert_eq!(name_of(&asked[0].0), "g0", "with the current token");
        assert_eq!(name_of(&slot.get()), "g1");
        let stored = tokens
            .stored_agent_token(SERVER, "t2", "user-2")
            .await
            .unwrap_or_default();
        assert_eq!(name_of(&stored), "g1", "in root's file");
        assert_eq!(rekey.status().get(), Some(Credentials::Current));

        // The loop hands both steps the count of its own table.
        let signaling: String = include_str!("signaling.rs")
            .split("\nmod tests {")
            .next()
            .unwrap()
            .split_whitespace()
            .collect();
        for read in [
            "ctx.rekey.before_connect(table.len())",
            "ctx.rekey.reconnect_due(peers.len())",
        ] {
            assert_eq!(signaling.matches(read).count(), 1, "{read}");
        }
    }

    /// FR-155 P3-2 (M36, R0) — a `pending` entry whose token is due for
    /// renewal makes no request while it is due; once the renewal has put a
    /// renewed token in root's file, the look asks with it and a new key. A
    /// `requested` entry whose token is past its renewal point asks again
    /// with its own key, and no new key is minted.
    #[tokio::test(start_paused = true)]
    async fn a_first_request_waits_for_the_renewal_and_a_replay_does_not() {
        let mut r = Rig::with_token(
            RekeyState::Pending,
            None,
            vec![Step::Answer(Answer::None)],
            due(Some(0), "g0-due"),
        );
        r.look().await;
        assert!(r.asked().is_empty(), "due: {:?}", r.log.events());
        assert!(!r.due().await, "due: a reconnect was planned");
        let renewed = fresh(Some(0), "g0-renewed");
        r.tokens.put(LABEL, renewed.clone());
        r.slot.set(renewed);
        tokio::time::advance(Duration::from_secs(60)).await;
        r.look().await;
        let asked = r.asked();
        assert_eq!(asked.len(), 1, "renewed: {:?}", r.log.events());
        assert_eq!(name_of(&asked[0].0), "g0-renewed", "the renewed token");
        assert_eq!(r.key().as_deref(), Some(asked[0].1.as_str()), "a new key");
        assert!(is_rotation_key(&asked[0].1));

        let mut r = Rig::with_token(
            RekeyState::Requested,
            Some(KEY),
            vec![Step::Answer(Answer::None)],
            due(Some(0), "g0-due"),
        );
        r.look().await;
        let asked = r.asked();
        assert_eq!(asked.len(), 1, "a replay: {:?}", r.log.events());
        assert_eq!(asked[0].1, KEY, "its own key");
        assert_eq!(r.key().as_deref(), Some(KEY), "no new key");
    }

    /// FR-155 P3-2 (M37, Decision A) — an answer after which the server may
    /// have committed keeps the entry `requested` with its key: no answer, a
    /// 5xx, a 403 (the route never sends one itself), a proxy's 502 or 504, a
    /// 2xx whose body does not parse or whose token is not of a later
    /// generation. A 429 to a request after an unanswered one with the same
    /// key: `requested`, with that key. A connect attempt before the retry
    /// period asks again with that key.
    #[tokio::test(start_paused = true)]
    async fn an_answer_that_may_have_committed_keeps_the_entry_requested() {
        let answers = [
            Answer::None,
            Answer::Http {
                status: 500,
                token: None,
            },
            Answer::Http {
                status: 403,
                token: None,
            },
            Answer::Http {
                status: 502,
                token: None,
            },
            Answer::Http {
                status: 504,
                token: None,
            },
            Answer::Http {
                status: 200,
                token: None,
            },
            Answer::Http {
                status: 200,
                token: Some(fresh(Some(0), "g0-again")),
            },
        ];
        for answer in answers {
            let mut r = Rig::new(
                RekeyState::Pending,
                None,
                vec![Step::Answer(answer.clone())],
            );
            r.look().await;
            let asked = r.asked();
            assert_eq!(asked.len(), 1, "{answer:?}");
            assert_eq!(r.entry().state, RekeyState::Requested, "{answer:?}");
            assert_eq!(r.key().as_deref(), Some(asked[0].1.as_str()), "{answer:?}");
            assert_eq!(
                r.carry.status.get(),
                Some(Credentials::RekeyPending),
                "{answer:?}"
            );
            assert_eq!(name_of(&r.file_token()), "g0", "{answer:?}: nothing saved");
        }

        let mut r = Rig::new(
            RekeyState::Pending,
            None,
            vec![
                Step::Answer(Answer::None),
                Step::Answer(Answer::Http {
                    status: 429,
                    token: None,
                }),
            ],
        );
        r.look().await;
        let key = r.key().expect("requested, with its key");
        r.look().await;
        let asked = r.asked();
        assert_eq!(
            asked.len(),
            2,
            "a connect attempt asks again: {:?}",
            r.log.events()
        );
        assert_eq!(asked[1].1, key, "with the same key");
        assert_eq!(
            r.entry().state,
            RekeyState::Requested,
            "a 429 after no answer"
        );
        assert_eq!(r.key(), Some(key), "with that key");
    }

    /// FR-155 P3-2 (the switch) — `ROOMLERD_CREDENTIAL_ROTATION=0`: a
    /// `pending` entry makes no request and plans no reconnect, and stays
    /// recorded; a `requested` one is asked again with its key.
    #[tokio::test(start_paused = true)]
    async fn with_the_switch_off_no_first_request_is_made_and_a_requested_entry_is_asked() {
        let off = Settings {
            enabled: false,
            ..Settings::default()
        };
        let mut r = Rig::new(RekeyState::Pending, None, vec![]);
        r.settings = off;
        r.look().await;
        assert!(!r.due().await);
        assert!(r.asked().is_empty(), "{:?}", r.log.events());
        assert_eq!(r.entry().state, RekeyState::Pending);
        assert_eq!(r.carry.status.get(), Some(Credentials::RekeyPending));

        let mut r = Rig::new(RekeyState::Requested, Some(KEY), vec![]);
        r.settings = off;
        r.look().await;
        let asked = r.asked();
        assert_eq!(asked.len(), 1, "{:?}", r.log.events());
        assert_eq!(asked[0].1, KEY);
        assert_eq!(r.entry().state, RekeyState::Done);
    }

    /// `rekey.json` with one entry for each `(label, state)`, a `requested`
    /// one with its key.
    fn record_of(entries: &[(&str, RekeyState)]) -> Vec<u8> {
        serde_json::to_vec_pretty(&RekeyRecord {
            v: RECORD_FORMAT,
            entries: entries
                .iter()
                .map(|(label, state)| RekeyEntry {
                    label: (*label).into(),
                    server_url: SERVER.into(),
                    tenant_id: format!("t-{label}"),
                    agent_id: format!("a-{label}"),
                    from_gen: 0,
                    state: *state,
                    rotation_key: (*state == RekeyState::Requested)
                        .then(|| RotationKey::new(KEY.into())),
                    release: "test".into(),
                    at: "2026-12-05T00:00:00Z".into(),
                })
                .collect(),
        })
        .unwrap()
    }

    /// Every word a loop's last look can leave in its cell.
    const LAST_LOOKS: [Option<Credentials>; 4] = [
        None,
        Some(Credentials::Current),
        Some(Credentials::RekeyPending),
        Some(Credentials::RekeyRefused),
    ];

    /// #4876 — an entry another writer records while the loop is connected,
    /// between two of its polls (root's daemon's start past its gate, as F8
    /// read it): `Status` reads `rekey_pending` for it at once, from the
    /// record. The loop's own last look still reads `current`, so its next
    /// poll is the idle one, and that poll is the entry's first look: the
    /// re-key's own timing is as before. Once the look has finished it,
    /// `current`.
    #[tokio::test(start_paused = true)]
    async fn an_entry_recorded_while_the_loop_is_connected_reads_rekey_pending_at_once() {
        let mut r = Rig::new(RekeyState::Pending, None, vec![]);
        r.records.put(None);
        r.look().await;
        assert_eq!(r.carry.status.get(), Some(Credentials::Current));
        assert_eq!(r.word(), Some(Credentials::Current), "nothing recorded");

        r.records.put(Some(record(RekeyState::Pending, None)));
        assert_eq!(
            r.word(),
            Some(Credentials::RekeyPending),
            "recorded while connected: at once"
        );
        assert_eq!(
            r.carry.status.get(),
            Some(Credentials::Current),
            "the loop's own last look, which its poll period follows, is as it was"
        );
        assert!(r.asked().is_empty(), "{:?}", r.log.events());

        assert!(r.due().await, "the next poll is the entry's first look");
        assert_eq!(r.word(), Some(Credentials::RekeyPending));
        r.look().await;
        assert_eq!(r.asked().len(), 1, "{:?}", r.log.events());
        assert_eq!(r.entry().state, RekeyState::Done);
        assert_eq!(r.word(), Some(Credentials::Current), "done");
    }

    /// #4876 — a record `Status` cannot read never reads `current`: it is not
    /// reported, whatever the loop's last look read. Bytes that do not parse,
    /// a later format and a field this release does not know, through the
    /// loop's own reader after a look that read `current`; and a read that
    /// fails.
    #[tokio::test(start_paused = true)]
    async fn a_record_that_does_not_read_is_never_current() {
        for (what, bytes) in [
            ("bytes that do not parse", b"{".to_vec()),
            ("a later format", br#"{"v":2,"entries":[]}"#.to_vec()),
            (
                "a field this release does not know",
                br#"{"v":1,"entries":[],"more":1}"#.to_vec(),
            ),
        ] {
            let mut r = Rig::new(RekeyState::Pending, None, vec![]);
            r.records.put(None);
            r.look().await;
            assert_eq!(r.carry.status.get(), Some(Credentials::Current), "{what}");
            r.records.put(Some(bytes));
            assert_eq!(r.word(), None, "{what}");
        }
        for last in LAST_LOOKS {
            let read = Snapshot::of(Err(anyhow::anyhow!("permission denied")));
            assert_eq!(carried(last).word(LABEL, &read), None, "{last:?}");
        }
    }

    /// #4876 — an entry's state gives the word, whatever the loop's last look
    /// read: `pending` and `requested` read `rekey_pending`, `refused`
    /// `rekey_refused`, and `done` and `moot` `current`. The first entry of
    /// the label decides, as it does for the loop's look.
    #[test]
    fn an_entrys_state_gives_the_word_whatever_the_last_look_read() {
        for (state, word) in [
            (RekeyState::Pending, Credentials::RekeyPending),
            (RekeyState::Requested, Credentials::RekeyPending),
            (RekeyState::Refused, Credentials::RekeyRefused),
            (RekeyState::Done, Credentials::Current),
            (RekeyState::Moot, Credentials::Current),
        ] {
            let read = Snapshot::of(Ok(Some(record_of(&[
                ("other", RekeyState::Refused),
                (LABEL, state),
                (LABEL, RekeyState::Pending),
            ]))));
            for last in LAST_LOOKS {
                assert_eq!(
                    carried(last).word(LABEL, &read),
                    Some(word),
                    "{state:?} after {last:?}"
                );
            }
        }
    }

    /// #4876 — with nothing recorded for the enrollment, no `rekey.json` or
    /// no entry of its label, the word is as before: not reported before the
    /// loop's first look, `current` once it has looked. An inert handle's
    /// cell reads no record and reports none, and a call that read nothing
    /// reports what the loop's last look read.
    #[tokio::test(start_paused = true)]
    async fn with_nothing_recorded_the_word_is_as_before() {
        let mut r = Rig::new(RekeyState::Pending, None, vec![]);
        r.records.put(None);
        assert_eq!(r.word(), None, "before the loop's first look");
        r.look().await;
        assert_eq!(r.word(), Some(Credentials::Current), "after it");
        r.records
            .put(Some(record_of(&[("other", RekeyState::Pending)])));
        assert_eq!(
            r.word(),
            Some(Credentials::Current),
            "another label's entry"
        );
        assert_eq!(carried(None).word(LABEL, &Snapshot::of(Ok(None))), None);

        let inert = Rekey::inert().status();
        assert!(inert.reader().is_none(), "an inert cell reads no record");
        let pending = Snapshot::of(Ok(Some(record(RekeyState::Pending, None))));
        assert_eq!(inert.word(LABEL, &pending), None);
        for last in LAST_LOOKS {
            assert_eq!(carried(last).word(LABEL, &Snapshot::read(None)), last);
        }
    }

    /// #4876 — an entry that is gone from the record, as a `--revert` removes
    /// `rekey.json` last, reads `current` at once, never the `rekey_pending`
    /// or `rekey_refused` the loop's last look read before it went.
    #[tokio::test(start_paused = true)]
    async fn an_entry_gone_from_the_record_reads_current_at_once() {
        for state in [RekeyState::Pending, RekeyState::Refused] {
            let mut r = Rig::new(state, None, vec![]);
            r.settings.enabled = false;
            r.look().await;
            assert_eq!(r.carry.status.get(), Some(word_of(state)), "{state:?}");
            r.records.put(None);
            assert_eq!(r.word(), Some(Credentials::Current), "{state:?}");
        }
    }

    /// #4876 — the re-key's own timing is as before: step 2's poll follows
    /// what the loop's own last look read, never `Status`'s word.
    #[test]
    fn the_poll_follows_the_loops_own_look_not_the_record() {
        let records = testing::Records::new(record(RekeyState::Pending, None), Log::default());
        let reader = records.reader();
        let rekey = Rekey::new(Settings::default(), Box::new(records), reader);
        let cell = rekey.status();
        // The loop's last look, before the entry was recorded.
        cell.set(Some(Credentials::Current));
        let read = Snapshot::read(cell.reader().as_ref());
        assert_eq!(cell.word(LABEL, &read), Some(Credentials::RekeyPending));
        assert_eq!(rekey.poll_every(), POLL_IDLE);
        cell.set(Some(Credentials::RekeyPending));
        assert_eq!(rekey.poll_every(), POLL_WAITING);
    }

    /// #4876 — root's daemon's handle reads root's record for `Status` on a
    /// Mac, and is inert on every other system.
    #[test]
    fn root_daemons_handle_reads_the_record_on_a_mac_only() {
        let rekey = Rekey::for_root_daemon(Settings::default());
        assert_eq!(rekey.active(), cfg!(target_os = "macos"));
        assert_eq!(rekey.status().reader().is_some(), cfg!(target_os = "macos"));
    }
}
