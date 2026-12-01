// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P4 — a Mac converted by an earlier release gets its `rekey.json`
//! at root's daemon's start. Once the daemon has run
//! [`crate::config::CLEAN_RUN_THRESHOLD_SECS`], a converted Mac
//! ([`super::converted_root`]) with no `rekey.json` gets one `pending` entry
//! for each moved enrollment that root's own records name, by the first rule
//! whose record is there (`docs/fr/FR-155-one-row-new-credentials.md`, "Macs
//! converted by an earlier release (P4)"). From there root's daemon's looks
//! carry each entry as they carry a conversion's
//! ([`crate::credential_rotation`]).
//!
//! | Root's tree | What a start records |
//! |---|---|
//! | no record of a conversion | nothing, and it says nothing |
//! | `rekey.json`, in any state or form | nothing: what each moved enrollment gets was decided |
//! | a person's kept config (`/etc/roomler/one-row/<uid>/config.toml`) | rule 1: each of root's `[[orgs]]` entries whose enrollment one of them holds ([`super::same_enrollment`]) |
//! | root's kept file, and no person's kept config | rule 2: each of root's `[[orgs]]` entries that root's kept file does not hold |
//! | neither | nothing: root's records do not tell which entries a conversion moved |
//!
//! Never an entry for root's primary enrollment, nor for one root's kept file
//! held before the conversion, and, as a conversion records, none for a token
//! whose generation does not read. A file it cannot read, a `--revert` begun,
//! the re-key's switch at `0`, or a lock file it cannot use: nothing is
//! recorded, one line says why, and the next start looks again. The record is
//! written once, under the one-row lock, after root's tree is read again with
//! the lock held, and never over a name that is there
//! ([`super::Host::write_root`]).

use std::time::Duration;

use super::{
    Host, ONE_ROW_LOCK, Part, PlannedRekey, RECORD_FORMAT, RECORDS, REKEY_NAME, RekeyEntry,
    RekeyRecord, RekeyState, RootFile, WritePermit, write,
};
use crate::config::{AgentConfig, OrgEntry};

/// The kill switch's name after the `ROOMLERD_` prefix, read once at root's
/// daemon's start: at `0` a start reads and records nothing.
pub const SWITCH: &str = "ONE_ROW_REKEY_EXISTING";

/// What a start reads once, at root's daemon's start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Switches {
    /// [`SWITCH`]: on unless it is `0`, `false`, `no` or `off`.
    pub existing: bool,
    /// `ROOMLERD_CREDENTIAL_ROTATION`, as root's daemon's loops read it
    /// ([`crate::credential_rotation::Settings::from_env`]): at `0` they ask
    /// for none, so a start records none, as a conversion writes no
    /// `rekey.json` then.
    pub rotation: bool,
}

/// The clean-run gate, from now: root's daemon has run this long before a
/// start reads anything, so a daemon that keeps failing never gets there.
pub fn gate() -> tokio::time::Instant {
    tokio::time::Instant::now() + Duration::from_secs(crate::config::CLEAN_RUN_THRESHOLD_SECS)
}

/// The start's look. With `on.existing` off it returns at once: nothing is
/// read, opened, said or waited for. Otherwise, once `gate` is reached, root's
/// tree is read without the lock; where there is something to record, the
/// one-row lock is taken (tried every [`write::RETRY_EVERY`] while another run
/// holds it), root's tree is read again under it, and `rekey.json` is written.
/// A stop of the daemon drops this at any point and leaves root's tree as it
/// was: the write is the last step, and one write.
pub async fn at_start<H: Host>(
    host: &mut H,
    lock: &dyn write::Lock,
    on: Switches,
    gate: tokio::time::Instant,
) {
    if !on.existing {
        return;
    }
    tokio::time::sleep_until(gate).await;
    match look(host, on.rotation) {
        Look::NotConverted => return,
        Look::Nothing(lines) => {
            say_all(host, &lines);
            return;
        }
        Look::Record { .. } => {}
    }
    let Some(permit) = take(host, lock).await else {
        return;
    };
    // Again with the lock held: a run that held it may have changed root's
    // tree, by a conversion's `rekey.json` or by a revert's end.
    match look(host, on.rotation) {
        Look::NotConverted => {}
        Look::Nothing(lines) => say_all(host, &lines),
        Look::Record { entries, skipped } => record(host, &permit, &entries, &skipped),
    }
    drop(permit);
}

/// What one read of root's tree finds.
enum Look {
    /// No record of a conversion: nothing to say.
    NotConverted,
    /// Nothing to record; the lines say why.
    Nothing(Vec<String>),
    /// The entries to record, each with what names it moved, and a line for
    /// each entry a rule named and a check left out.
    Record {
        entries: Vec<(PlannedRekey, String)>,
        skipped: Vec<String>,
    },
}

/// Root's tree, read without writing anything: [`super::converted_root`],
/// then `rekey.json`, the re-key's switch, a revert begun, the kept files,
/// the rules and the checks, in that order.
fn look<H: Host>(host: &H, rotation: bool) -> Look {
    let root = match super::converted_root(host) {
        Ok(None) => return Look::NotConverted,
        Ok(Some(root)) => root,
        Err(e) => return nothing(&doubt(&e)),
    };
    match host.read_root(RootFile::Rekey) {
        Ok(None) => {}
        Ok(Some(_)) => {
            return nothing(&format!(
                "{RECORDS}/{REKEY_NAME} is there, so what each moved enrollment gets was decided \
                 before"
            ));
        }
        Err(e) => return nothing(&doubt(&e)),
    }
    if !rotation {
        return nothing(
            "ROOMLERD_CREDENTIAL_ROTATION is 0, so root's daemon asks for none; the first start \
             with it on records them",
        );
    }
    let kept = match read_kept(host) {
        Ok(kept) => kept,
        Err(why) => return nothing(&why),
    };
    let Some(named) = named_moved(&root, &kept) else {
        return nothing(&format!(
            "neither root's kept file ({}) nor a person's kept config ({RECORDS}/<uid>/config.toml) \
             is there, so root's records do not tell which enrollments a conversion moved",
            shown(RootFile::Kept)
        ));
    };
    if named.is_empty() {
        return nothing("root's records name none of root's `[[orgs]]` entries as moved");
    }
    let mut entries = Vec::new();
    let mut skipped = Vec::new();
    for (o, why) in named {
        let left_out = |reason: &str| {
            format!(
                "`{}`: not recorded for new credentials at root's daemon's start: {reason}",
                o.label
            )
        };
        if is_roots_primary(&root, o) {
            skipped.push(left_out("its enrollment is root's primary enrollment"));
        } else if kept.root.as_ref().is_some_and(|k| kept_holds(k, o)) {
            skipped.push(left_out("root's kept file held it before the conversion"));
        } else if let Some(from_gen) = crate::jwt_introspect::generation(&o.agent_token) {
            entries.push((
                PlannedRekey {
                    label: o.label.clone(),
                    server_url: o.server_url.clone(),
                    tenant_id: o.tenant_id.clone(),
                    agent_id: o.agent_id.clone(),
                    from_gen,
                },
                why,
            ));
        } else {
            skipped.push(left_out(
                "its token carries no generation this release reads",
            ));
        }
    }
    if entries.is_empty() {
        skipped.push(nothing_line(
            "none of the `[[orgs]]` entries root's records name is one to record",
        ));
        return Look::Nothing(skipped);
    }
    Look::Record { entries, skipped }
}

/// Root's records the rules read.
struct Kept {
    /// Root's kept file, where it is there.
    root: Option<AgentConfig>,
    /// Each person's kept config that is there, with its file, in uid order.
    people: Vec<(RootFile, AgentConfig)>,
}

/// The uid folders, each `next.json`, root's kept file and each person's
/// kept config. `Err`: why nothing is recorded.
fn read_kept<H: Host>(host: &H) -> Result<Kept, String> {
    let uids = host.record_uids().map_err(|e| doubt(&e))?;
    for &uid in &uids {
        let next = RootFile::Next { uid };
        if host.read_root(next).map_err(|e| doubt(&e))?.is_some() {
            return Err(format!(
                "{} is there: a `roomlerd one-row --revert` has begun, and `sudo roomlerd one-row \
                 --revert` finishes it",
                shown(next)
            ));
        }
    }
    let root = parsed(host, RootFile::Kept).map_err(|e| doubt(&e))?;
    let mut people = Vec::new();
    for uid in uids {
        let file = RootFile::Person {
            uid,
            part: Part::Config,
        };
        if let Some(cfg) = parsed(host, file).map_err(|e| doubt(&e))? {
            people.push((file, cfg));
        }
    }
    Ok(Kept { root, people })
}

/// The entries of root's `[[orgs]]` that the first rule whose record is
/// there names, in root's order, each with what names it; `None` where
/// neither rule's record is there. Rule 2 also names an entry root's owner
/// enrolled after the conversion: root's records do not tell it from a moved
/// one, and its re-key is one rotation more.
fn named_moved<'a>(root: &'a AgentConfig, kept: &Kept) -> Option<Vec<(&'a OrgEntry, String)>> {
    if !kept.people.is_empty() {
        // Rule 1: the enrollments a person's kept config holds.
        let named = root
            .orgs
            .iter()
            .filter_map(|o| {
                kept.people
                    .iter()
                    .find(|(_, person)| holds(person, o))
                    .map(|(file, _)| (o, format!("{} holds it", shown(*file))))
            })
            .collect();
        return Some(named);
    }
    // Rule 2: what root's kept file does not hold.
    let held = kept.root.as_ref()?;
    let why = format!(
        "root's kept file {} does not hold it",
        shown(RootFile::Kept)
    );
    Some(
        root.orgs
            .iter()
            .filter(|o| !kept_holds(held, o))
            .map(|o| (o, why.clone()))
            .collect(),
    )
}

/// Whether `cfg` holds `o`'s enrollment ([`super::same_enrollment`]): as its
/// primary, where it holds one, or in its `[[orgs]]`.
fn holds(cfg: &AgentConfig, o: &OrgEntry) -> bool {
    let id = (
        o.server_url.as_str(),
        o.tenant_id.as_str(),
        o.agent_id.as_str(),
    );
    (cfg.has_primary_enrollment()
        && super::same_enrollment((&cfg.server_url, &cfg.tenant_id, &cfg.agent_id), id))
        || cfg
            .orgs
            .iter()
            .any(|k| super::same_enrollment((&k.server_url, &k.tenant_id, &k.agent_id), id))
}

/// Whether root's kept file held `o` before the conversion: its server and
/// tenant, as the conversion tells an enrollment root holds
/// ([`super::held_by`]), or the same enrollment.
fn kept_holds(kept: &AgentConfig, o: &OrgEntry) -> bool {
    super::held_by(kept, &o.server_url, &o.tenant_id).is_some() || holds(kept, o)
}

/// Whether `o` is root's primary enrollment: its server and tenant
/// ([`AgentConfig::is_primary_identity`]), or the same enrollment. A re-key of
/// it would retire the token root's primary holds for the same row.
fn is_roots_primary(root: &AgentConfig, o: &OrgEntry) -> bool {
    root.has_primary_enrollment()
        && (root.is_primary_identity(&o.server_url, &o.tenant_id)
            || super::same_enrollment(
                (&root.server_url, &root.tenant_id, &root.agent_id),
                (&o.server_url, &o.tenant_id, &o.agent_id),
            ))
}

/// One of root's files, parsed as root's own file is
/// ([`crate::config::parse_text`], which writes nothing); `None` where it is
/// not there.
fn parsed<H: Host>(host: &H, file: RootFile) -> anyhow::Result<Option<AgentConfig>> {
    let Some(bytes) = host.read_root(file)? else {
        return Ok(None);
    };
    let path = shown(file);
    let text = String::from_utf8(bytes).map_err(|_| anyhow::anyhow!("{path} is not UTF-8"))?;
    crate::config::parse_text(&text, &path).map(Some)
}

/// The one-row lock, tried every [`write::RETRY_EVERY`] while another run
/// holds it, which is said once. `None`, with a line, where the lock file
/// cannot be used: root's daemon's looks, which take the same lock, stop on
/// it too, and the next start looks again.
async fn take<H: Host>(host: &mut H, lock: &dyn write::Lock) -> Option<WritePermit> {
    let mut said = false;
    loop {
        match lock.try_once() {
            write::Tried::Taken(held) => return Some(WritePermit { _held: held }),
            write::Tried::Held => {
                if !said {
                    said = true;
                    host.say(&format!(
                        "root's daemon's start waits to record new credentials: {ONE_ROW_LOCK} is \
                         held by a `roomlerd one-row` run or its `--revert`, by a root `roomlerd` \
                         verb, or by another write of root's daemon; it tries again every {} s",
                        write::RETRY_EVERY.as_secs()
                    ));
                }
                tokio::time::sleep(write::RETRY_EVERY).await;
            }
            write::Tried::Unusable(why) => {
                host.say(&nothing_line(&format!(
                    "{ONE_ROW_LOCK} cannot be used ({why}); the next start looks again"
                )));
                return None;
            }
        }
    }
}

/// `rekey.json` written once, under the one-row lock (`_permit`), never over
/// a name that is there ([`Host::write_root`]): every entry `pending`, with
/// no rotation key, stamped with this release and the time, in root's
/// `[[orgs]]` order. The lines of the entries left out come first, then one
/// for each entry recorded; a write that fails is one line instead, and the
/// next start looks again.
fn record<H: Host>(
    host: &mut H,
    _permit: &WritePermit,
    entries: &[(PlannedRekey, String)],
    skipped: &[String],
) {
    say_all(host, skipped);
    let (release, at) = super::written_by();
    let record = RekeyRecord {
        v: RECORD_FORMAT,
        entries: entries
            .iter()
            .map(|(r, _)| RekeyEntry {
                label: r.label.clone(),
                server_url: r.server_url.clone(),
                tenant_id: r.tenant_id.clone(),
                agent_id: r.agent_id.clone(),
                from_gen: r.from_gen,
                state: RekeyState::Pending,
                rotation_key: None,
                release: release.clone(),
                at: at.clone(),
            })
            .collect(),
    };
    match super::json(&record).and_then(|bytes| host.write_root(RootFile::Rekey, &bytes)) {
        Ok(()) => {
            for (r, why) in entries {
                host.say(&format!(
                    "`{}`: new credentials pending, recorded in {RECORDS}/{REKEY_NAME} at root's \
                     daemon's start, as root's records name it moved: {why}",
                    r.label
                ));
            }
        }
        Err(e) => host.say(&nothing_line(&doubt(&e))),
    }
}

/// A read or a write that failed, as a line says it.
fn doubt(e: &anyhow::Error) -> String {
    format!("{e:#}; the next start looks again")
}

/// The line a start says when it records nothing.
fn nothing_line(why: &str) -> String {
    format!("root's daemon's start recorded no new credentials: {why}")
}

/// Nothing to record, for `why`.
fn nothing(why: &str) -> Look {
    Look::Nothing(vec![nothing_line(why)])
}

/// Each of `lines`, in order.
fn say_all<H: Host>(host: &mut H, lines: &[String]) {
    for line in lines {
        host.say(line);
    }
}

/// One of root's files as a line names it, with `/` on every platform.
fn shown(file: RootFile) -> String {
    super::root_path(file).to_string_lossy().replace('\\', "/")
}
