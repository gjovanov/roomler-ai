// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-155 P3b (D2) — what a start of root's daemon writes to root's file
//! while another run (a conversion or its `--revert`, which restart the daemon
//! inside their hold, or a root `roomlerd` verb) may hold the one-row lock.
//!
//! | Write | Lock held by another run |
//! |---|---|
//! | the restore of a file that does not load (W1) | not made: the run uses the copy's values, nothing written |
//! | the migration, the keys, the ports (W2-W5) | each kept, and written by the settle once the lock is free |
//! | the SSH host key (W6) | not saved, so it serves nothing this run (`ssh_mint`'s rule) |
//! | the crash bookkeeping (W7) | the start rule: the previous run reads as ended by its host, no crash is counted, no rollback runs; the run marks wait for the settle |
//!
//! The settle tries every [`RETRY_EVERY`] beside the daemon's stop. It saves
//! the start's copy where the file is as the start loaded it, and otherwise
//! each kept change again on the file as it is: a key or a port only where
//! the file has none.

use std::path::PathBuf;

use crate::config::{self, AgentConfig, OrgEntry, PreviousRun, StartupWrites, WriteLock};
use crate::one_row::{ONE_ROW_LOCK, WritePermit};

use super::{Gate, RETRY_EVERY};

/// A start save kept while another run holds the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// `config::migrate` changed the start's copy (W2).
    Migration,
    /// The primary's WireGuard key, minted (W3).
    WgKey,
    /// The `[[orgs]]` entries' keys, minted (W4).
    OrgKeys,
    /// The netstack entries' SOCKS ports, picked (W5).
    NetstackPorts,
    /// This run's marks: starting, on this boot (W7).
    RunMarks,
}

/// The start's saves, each taking the one-row lock without waiting.
pub struct StartSaves {
    gate: Gate,
    waiting: Vec<Change>,
    /// The crash bookkeeping's permit, kept to the rollback's last mark.
    run_permit: Option<WritePermit>,
}

impl StartSaves {
    pub fn new(gate: &Gate) -> Self {
        Self {
            gate: gate.clone(),
            waiting: Vec::new(),
            run_permit: None,
        }
    }

    /// One start save: `None` when another run holds the lock (the change is
    /// kept for the settle), else what `save` came to.
    pub fn save(
        &mut self,
        change: Change,
        save: impl FnOnce() -> anyhow::Result<()>,
    ) -> Option<anyhow::Result<()>> {
        if self.run_permit.is_some() {
            return Some(self.written(save()));
        }
        let taken = self.gate.try_take();
        match taken {
            Ok(_permit) => Some(self.written(save())),
            Err(_) => {
                if !self.waiting.contains(&change) {
                    self.waiting.push(change);
                }
                tracing::info!(
                    ?change,
                    lock = ONE_ROW_LOCK,
                    "FR-155 P3b: another run holds the one-row lock; this start save is kept \
                     and written once the lock is free"
                );
                None
            }
        }
    }

    /// W6 — a save that is made now or not at all: with the lock held, an
    /// error that says so, and nothing kept (the SSH host key then serves
    /// nothing this run, `ssh_mint`'s rule for a key that is not saved).
    pub fn save_or_fail(
        &mut self,
        save: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if self.run_permit.is_some() {
            return self.written(save());
        }
        let taken = self.gate.try_take();
        match taken {
            Ok(_permit) => self.written(save()),
            Err(_) => Err(anyhow::anyhow!(
                "{ONE_ROW_LOCK} is held by a `roomlerd one-row` run or its `--revert`, or by a \
                 root `roomlerd` verb: not saved"
            )),
        }
    }

    /// Each save writes the start's whole copy, so one that lands writes
    /// every change kept before it too.
    fn written(&mut self, saved: anyhow::Result<()>) -> anyhow::Result<()> {
        if saved.is_ok() {
            self.waiting.clear();
        }
        saved
    }

    /// W7 — the crash bookkeeping's take, kept to the rollback's last mark:
    /// `true` when another run holds the lock.
    pub fn take_for_run(&mut self) -> bool {
        match self.gate.try_take() {
            Ok(permit) => {
                self.run_permit = Some(permit);
                false
            }
            Err(_) => true,
        }
    }

    /// After the rollback's last mark: the crash bookkeeping's permit is let
    /// go.
    pub fn end_of_run_marks(&mut self) {
        self.run_permit = None;
    }

    /// The changes kept for the settle.
    pub fn waiting(&self) -> &[Change] {
        &self.waiting
    }

    /// The settle of the kept changes, when any is kept: `start` is the
    /// start's copy as its last save would have written it.
    pub fn settle(
        self,
        start: AgentConfig,
        writes: StartupWrites,
        path: PathBuf,
    ) -> Option<Settle> {
        if self.waiting.is_empty() {
            return None;
        }
        Some(Settle {
            gate: self.gate,
            waiting: self.waiting,
            start,
            writes,
            path,
        })
    }
}

/// W7, the start rule: the previous run as this start reads it. With the
/// lock held by another run, a run that is still marked ended by its host:
/// every process that holds the lock across a daemon start restarts it
/// (the conversion, `--revert`) or runs for seconds (a root verb).
pub fn previous_run_at_start(
    cfg: &AgentConfig,
    boot_now: Option<&str>,
    prior_end: bool,
    held: bool,
) -> PreviousRun {
    config::previous_run(cfg, boot_now, prior_end || held)
}

/// Whether this start may roll the binary back: never while another run
/// holds the lock, since its count is not this binary's to judge.
pub fn may_roll_back(cfg: &AgentConfig, current_version: &str, now_unix: u64, held: bool) -> bool {
    !held && config::should_rollback(cfg, current_version, now_unix)
}

/// The kept changes, written once the lock is free.
pub struct Settle {
    gate: Gate,
    waiting: Vec<Change>,
    start: AgentConfig,
    writes: StartupWrites,
    path: PathBuf,
}

/// What the settle came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Settled {
    /// The start's copy, written: the file was as the start loaded it.
    Written,
    /// Each kept change again on the file as it is now.
    WrittenAgain,
    /// The write failed, and why.
    Failed(String),
    /// The daemon stopped first: nothing written.
    Stopped,
}

impl Settle {
    /// Tries every [`RETRY_EVERY`] until the kept changes are written, or the
    /// daemon stops.
    pub async fn run(
        self,
        write_lock: WriteLock,
        shutdown: tokio::sync::watch::Receiver<bool>,
    ) -> Settled {
        let mut shutdown = shutdown;
        loop {
            if *shutdown.borrow() {
                return self.said(Settled::Stopped);
            }
            let taken = self.gate.try_take();
            if let Ok(_permit) = taken {
                let _guard = write_lock.lock().await;
                // A stop, or a deliberate end, that came first marks the run
                // itself (#4292): the start's marks are not written over it.
                if *shutdown.borrow() || crate::run_end::ending() {
                    return self.said(Settled::Stopped);
                }
                return self.write();
            }
            tokio::select! {
                _ = tokio::time::sleep(RETRY_EVERY) => {}
                changed = shutdown.changed() => {
                    // No daemon left to say so is a stop too.
                    if changed.is_err() {
                        return self.said(Settled::Stopped);
                    }
                }
            }
        }
    }

    /// Under both locks: the start's copy where the file is as the start
    /// loaded it, else each kept change again on the file as it is now.
    fn write(mut self) -> Settled {
        let settled = match self.writes.save(&self.start) {
            Ok(()) => Settled::Written,
            Err(changed) => {
                tracing::info!(
                    error = %format!("{changed:#}"),
                    "FR-155 P3b: the start's copy is not written over the file; its kept \
                     changes are made again on the file as it is now"
                );
                match write_again(&self.path, &self.waiting, &self.start) {
                    Ok(()) => Settled::WrittenAgain,
                    Err(e) => Settled::Failed(format!("{e:#}")),
                }
            }
        };
        self.said(settled)
    }

    /// The one line the settle leaves.
    fn said(&self, settled: Settled) -> Settled {
        match &settled {
            Settled::Written | Settled::WrittenAgain => tracing::info!(
                ?settled,
                kept = ?self.waiting,
                "FR-155 P3b: the start saves that waited for the one-row lock are written"
            ),
            Settled::Failed(error) => tracing::warn!(
                %error,
                kept = ?self.waiting,
                "FR-155 P3b: the start saves that waited for the one-row lock could not be \
                 written; the next start makes them again"
            ),
            Settled::Stopped => tracing::info!(
                kept = ?self.waiting,
                "FR-155 P3b: the daemon stopped before the one-row lock was free; the start \
                 saves it kept are not written"
            ),
        }
        settled
    }
}

/// Each kept change again on the file at `path` as it is now. A file that
/// is gone or does not parse is not written: the settle never puts back one
/// that an uninstall, an unenroll or another writer took away.
fn write_again(path: &PathBuf, waiting: &[Change], start: &AgentConfig) -> anyhow::Result<()> {
    let mut now = config::load_without_restore(path)?;
    apply_again(waiting, start, &mut now);
    config::save(path, &now)
}

/// The same org in two copies: its label, its server and its tenant.
fn same_org(a: &OrgEntry, b: &OrgEntry) -> bool {
    a.label == b.label && a.server_url == b.server_url && a.tenant_id == b.tenant_id
}

/// The kept changes, made on `now` from the start's copy: a key or a port
/// only where `now` has none (and for the identity the start minted it for),
/// the newer file's values kept everywhere else.
fn apply_again(waiting: &[Change], start: &AgentConfig, now: &mut AgentConfig) {
    for change in waiting {
        match change {
            Change::Migration => {
                config::migrate(now);
            }
            Change::WgKey => {
                let same_primary = now.server_url == start.server_url
                    && now.tenant_id == start.tenant_id
                    && now.agent_id == start.agent_id;
                if same_primary && now.overlay_wg_secret_key.is_none() {
                    now.overlay_wg_secret_key = start.overlay_wg_secret_key.clone();
                }
            }
            Change::OrgKeys => {
                for org in now
                    .orgs
                    .iter_mut()
                    .filter(|org| org.overlay_wg_secret_key.is_none())
                {
                    if let Some(minted) = start.orgs.iter().find(|s| same_org(s, org)) {
                        org.overlay_wg_secret_key = minted.overlay_wg_secret_key.clone();
                    }
                }
            }
            Change::NetstackPorts => {
                for i in 0..now.orgs.len() {
                    if now.orgs[i].netstack_socks_port.is_some() {
                        continue;
                    }
                    let Some(port) = start
                        .orgs
                        .iter()
                        .find(|s| same_org(s, &now.orgs[i]))
                        .and_then(|s| s.netstack_socks_port)
                    else {
                        continue;
                    };
                    let claimed = now
                        .orgs
                        .iter()
                        .enumerate()
                        .any(|(j, o)| j != i && o.netstack_socks_port == Some(port));
                    if !claimed {
                        now.orgs[i].netstack_socks_port = Some(port);
                    }
                }
            }
            Change::RunMarks => {
                now.last_run_unhealthy = start.last_run_unhealthy;
                now.last_run_boot = start.last_run_boot.clone();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::*;
    use crate::one_row::write::testing::{FakeLock, gate};

    fn write_lock() -> WriteLock {
        Arc::new(tokio::sync::Mutex::new(()))
    }

    /// M64 — a start that finds the lock held writes nothing while it is
    /// held; once it is free its saves land: the start's copy whole where the
    /// file is as it loaded it, and otherwise the run marks again and a key
    /// only where the file still has none, the newer file's values kept.
    #[tokio::test(start_paused = true)]
    async fn a_start_with_the_lock_held_writes_once_it_is_free() {
        for changed_meanwhile in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("config.toml");
            let mut on_disk = config::test_fixture();
            on_disk.overlay_wg_secret_key = None;
            on_disk.last_run_unhealthy = false;
            config::save(&path, &on_disk).unwrap();

            // The start, as `run_cmd` makes it.
            let mut cfg = config::load(&path).unwrap();
            let mut writes = StartupWrites::after_load(&path);
            let lock = FakeLock::new();
            let gate = gate(&lock);
            lock.hold_elsewhere(true);
            let mut saves = StartSaves::new(&gate);
            cfg.overlay_wg_secret_key = Some("MINTED".into());
            let key = saves.save(Change::WgKey, || writes.save(&cfg));
            assert!(
                key.is_none(),
                "changed={changed_meanwhile}: the key's save waits"
            );
            assert!(saves.take_for_run(), "the start finds the lock held");
            config::mark_run_starting(&mut cfg);
            cfg.last_run_boot = Some("boot-1".into());
            assert!(saves.save(Change::RunMarks, || writes.save(&cfg)).is_none());
            saves.end_of_run_marks();
            assert_eq!(saves.waiting(), [Change::WgKey, Change::RunMarks]);

            if changed_meanwhile {
                let mut theirs = config::load(&path).unwrap();
                theirs.overlay_wg_secret_key = Some("THEIRS".into());
                theirs.machine_name = "renamed".into();
                config::save(&path, &theirs).unwrap();
            }
            let before = std::fs::read(&path).unwrap();
            let settle = saves
                .settle(cfg.clone(), writes, path.clone())
                .expect("the kept changes have a settle");
            let (_stop, stopping) = tokio::sync::watch::channel(false);
            let task = tokio::spawn(settle.run(write_lock(), stopping));
            tokio::time::sleep(RETRY_EVERY * 3).await;
            assert_eq!(
                std::fs::read(&path).unwrap(),
                before,
                "nothing written while held"
            );

            lock.hold_elsewhere(false);
            let settled = task.await.unwrap();
            let back = config::load(&path).unwrap();
            assert!(back.last_run_unhealthy, "the run marks");
            assert_eq!(back.last_run_boot.as_deref(), Some("boot-1"));
            if changed_meanwhile {
                assert_eq!(settled, Settled::WrittenAgain);
                assert_eq!(
                    back.overlay_wg_secret_key.as_deref(),
                    Some("THEIRS"),
                    "a key only where the file has none"
                );
                assert_eq!(back.machine_name, "renamed", "the newer file's values");
            } else {
                assert_eq!(settled, Settled::Written);
                assert_eq!(back.overlay_wg_secret_key.as_deref(), Some("MINTED"));
            }
            assert_eq!(lock.alive.load(Ordering::SeqCst), 0, "let go");
        }
    }

    /// M65 — a start that finds the lock held reads a run still marked as
    /// ended by its host: no crash is counted and no rollback runs. With the
    /// lock free, as before P3b.
    #[test]
    fn a_start_that_finds_the_lock_held_counts_no_crash() {
        const NOW: u64 = 1_800_000_000;
        let mut cfg = config::test_fixture();
        config::mark_run_starting(&mut cfg);
        cfg.last_run_boot = Some("boot-7".into());
        cfg.crash_count = config::ROLLBACK_THRESHOLD_CRASHES;
        cfg.last_crash_unix = NOW - 10;
        cfg.last_known_good_version = Some("0.4.1".into());
        cfg.rollback_attempted = false;

        assert_eq!(
            previous_run_at_start(&cfg, Some("boot-7"), false, true),
            PreviousRun::EndedByItsHost,
            "held: ended by its host"
        );
        assert!(
            !may_roll_back(&cfg, "0.4.2", NOW, true),
            "held: no rollback"
        );
        assert_eq!(
            previous_run_at_start(&cfg, Some("boot-7"), false, false),
            PreviousRun::Crashed,
            "free: as before"
        );
        assert!(may_roll_back(&cfg, "0.4.2", NOW, false), "free: as before");
    }

    /// M69, the settle's part — the start's wait for the lock ends when the
    /// daemon stops, with nothing written.
    #[tokio::test(start_paused = true)]
    async fn the_starts_wait_ends_with_the_daemon() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        config::save(&path, &config::test_fixture()).unwrap();
        let mut cfg = config::load(&path).unwrap();
        let mut writes = StartupWrites::after_load(&path);
        let lock = FakeLock::new();
        let gate = gate(&lock);
        lock.hold_elsewhere(true);
        let mut saves = StartSaves::new(&gate);
        assert!(saves.take_for_run(), "held");
        config::mark_run_starting(&mut cfg);
        assert!(saves.save(Change::RunMarks, || writes.save(&cfg)).is_none());
        saves.end_of_run_marks();
        let before = std::fs::read(&path).unwrap();
        let settle = saves.settle(cfg, writes, path.clone()).expect("a settle");
        let (stop, stopping) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(settle.run(write_lock(), stopping));
        tokio::time::sleep(RETRY_EVERY * 2).await;
        stop.send(true).unwrap();
        assert_eq!(task.await.unwrap(), Settled::Stopped);
        assert_eq!(std::fs::read(&path).unwrap(), before, "nothing written");
    }
}
