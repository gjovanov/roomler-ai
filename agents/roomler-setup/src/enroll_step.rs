// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #2338 — the wizard's enroll step, on every platform: the fresh enrollment
//! is **folded into** the config already at its path, exactly as
//! `roomlerd enroll` does, instead of replacing it.
//!
//! Before this the wizard built a fresh `AgentConfig` from the enroll
//! response and saved it, so a reinstall wiped everything operator-owned:
//! `overlay_enabled` (the node dropped out of the mesh), the WireGuard key
//! (a rotation), `tunnel_routes`, forward ACLs, the SSH policy, the consent
//! and lock settings, secondary orgs. rc.204's fix lived in the CLI
//! (`enrollment::preserve_operator_config`, reached through
//! `apply_enrollment`), which the old installer shelled out to and the
//! unified wizard, enrolling in-process, bypassed.
//!
//! Three rules, each a test below:
//!
//! 1. The existing config is read first and its `machine_id` reused, so the
//!    server recognises the machine; the fresh identity is folded in through
//!    [`roomlerd::enrollment::apply_enrollment`] — a refresh of the same org
//!    keeps every operator-owned key, another org is appended, no config is
//!    written fresh.
//! 2. A fresh install's defaults (FR-99's `lock_on_end = auto` for a Windows
//!    service install; the role's overlay default) apply to a **fresh**
//!    config only. A value the device already has is never overridden by a
//!    default (the FR-99 P3c note on #2338).
//! 3. The Advanced options the person **touched** apply to a fresh and to a
//!    refreshed config alike — the box they ticked is what lands; the ones
//!    they never touched are written only on a fresh config. On an appended
//!    or refreshed *secondary* org nothing is applied: those keys are the
//!    primary's.
//!
//! The Linux **system** scope cannot read the root daemon's config to merge
//! it here (it is root's, 0600); its merge runs inside the privileged
//! `install.sh` half through `roomlerd adopt-enrollment`, which applies the
//! same rules with the same function — [`crate::orchestrator_unix`].
//!
//! Two more rules, shared with `adopt-enrollment` through the agent's core:
//!
//! 4. A config that is there and does not load is never read as "absent"
//!    ([`read_existing`]): its last good copy (`.prev`) is folded into when
//!    that one loads, the damaged file is kept aside as `.unreadable`, and the
//!    person is told which happened (F4).
//! 5. A refresh of the same org that the server answered with ANOTHER device
//!    row does not keep the WireGuard key the previous row still claims
//!    ([`Enrolled::previous_row`], F3).
//! 6. A config this process may not read at all is closed to it, not
//!    damaged: the fold stops there, before the enroll spends the token
//!    ([`read_existing`]'s `Err`, #3116).

use std::path::Path;
use std::time::Duration;

use roomlerd::config::{AgentConfig, MergeBase};
use roomlerd::enrollment::{
    EnrollInputs, EnrollOutcome, EnrollingProgram, EnrollingProgramName, InstallInfo, PreviousRow,
};
use wizard_shared::http::Bound;

use crate::orchestrator_agent::AdvancedOptions;

/// #4815 — the bound of every enroll the wizard sends, to either door: the
/// daemon's here, the tunnel client's (`orchestrator_tunnel`). 60 seconds
/// for the whole request, and 30 for its connect phase, so a request that
/// could not even be sent ends sooner, and its words say nothing of the token
/// (`failure.rs`). Before it the enroll had no bound at all: a network that
/// accepted the connection and never answered left the step waiting, with no
/// words and no Retry.
///
/// Chosen from a measurement, with room for a slow corporate proxy. When it
/// was, the slowest successful enroll step the wizard's opt-in diagnostics had
/// recorded took 5.7 s (on Windows, where the step also holds the wait for a
/// reinstalled daemon), a refused one was answered in about 1.5 s, none had
/// ended without an answer, and the server's own log held no enroll answer
/// that took a second or more. A small sample, and Windows only: the bound is
/// ten times its slowest.
pub const ENROLL: Bound = Bound::new(Duration::from_secs(60), Duration::from_secs(30));

/// A folded enrollment: the config to save, and what the fold did.
pub struct Enrolled {
    pub cfg: AgentConfig,
    pub outcome: EnrollOutcome,
    /// The server answered with another device row than the config held
    /// (its WireGuard key was retired from `cfg`); the caller tells the
    /// person ([`roomlerd::enrollment::describe_previous_row`]).
    pub previous_row: Option<PreviousRow>,
}

/// Why [`read_existing`] gives the fold nothing to go on with: the caller
/// stops before the enroll spends the token. Each holds the text for the
/// person, which says what was found.
#[derive(Debug)]
pub enum NotRead {
    /// #3116 — this process may not read the path at all: the file is closed
    /// to it, not damaged. The caller adds what to do, which is per platform.
    Denied(String),
    /// A file in the machine folder that was not the machine's as found could
    /// not be kept aside (`MergeBase::Stopped`). The text names the file and
    /// what to do.
    Stopped(String),
}

impl std::fmt::Display for NotRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotRead::Denied(said) | NotRead::Stopped(said) => f.write_str(said),
        }
    }
}

/// What a fold found at the config path.
pub struct Existing {
    /// The config to fold into: the one at the path, or its last good copy.
    pub cfg: Option<AgentConfig>,
    /// For the person, when the file at the path did not load.
    pub warning: Option<String>,
}

/// F4 — read the config at `path` for a fold: a file there that does not
/// load is recovered from its last good copy when that one loads, kept aside
/// either way, and said — never silently "absent", which would write a fresh
/// config over the device's settings ([`roomlerd::config::read_merge_base`]).
///
/// #3116 — `Err` when this process may not read the path at all: the file is
/// closed to it, not damaged, so it is neither recovered nor kept aside, and
/// the caller stops before the enroll spends the token on a config it could
/// not write either. The text says what was found; the caller adds what to do,
/// which is per platform.
///
/// #3609 — at the machine-global location a config that is not private to the
/// computer's administrators, once the machine tree is repaired, is not
/// carried over: `cfg` is `None`, so a fresh config is written in its place,
/// and the warning says so.
///
/// At the machine-global location on Windows, a file in the machine folder
/// that was not the machine's as found and could not be kept aside is
/// [`NotRead::Stopped`]: the caller stops before the enroll spends the token.
pub fn read_existing(path: &Path) -> Result<Existing, NotRead> {
    match roomlerd::config::read_merge_base(&path.to_path_buf()) {
        MergeBase::Absent => Ok(Existing {
            cfg: None,
            warning: None,
        }),
        MergeBase::Loaded(cfg) => Ok(Existing {
            cfg: Some(cfg),
            warning: None,
        }),
        MergeBase::Unreadable { reason, recovered } => {
            let kept = roomlerd::config::keep_unreadable(path).map_err(|e| e.to_string());
            let warning =
                roomlerd::config::describe_unreadable(path, &reason, recovered.is_some(), &kept);
            tracing::warn!(path = %path.display(), %reason, recovered = recovered.is_some(), "the existing config does not load");
            Ok(Existing {
                cfg: recovered,
                warning: Some(warning),
            })
        }
        MergeBase::Denied { reason } => {
            tracing::warn!(path = %path.display(), %reason, "the existing config may not be read by this process");
            Err(NotRead::Denied(roomlerd::config::describe_denied(
                path, &reason,
            )))
        }
        MergeBase::Stopped { reason } => {
            tracing::warn!(path = %path.display(), %reason, "the machine folder holds a file that was not the machine's as found, and it is not moved; the install stops");
            Err(NotRead::Stopped(format!("{reason}.")))
        }
        MergeBase::NotPrivate { reason } => {
            tracing::warn!(path = %path.display(), %reason, "the existing config is not private to this computer's administrators; it is not carried over");
            Ok(Existing {
                cfg: None,
                warning: Some(roomlerd::config::describe_not_private(path, &reason)),
            })
        }
    }
}

/// Enroll `device_name` against `server` with `token`, for the config at
/// `config_path`, and fold the answer into `existing` (the config read from
/// that path, if any). The machine id is the existing config's, else derived
/// from the path, as `roomlerd enroll` does. `bound` is [`ENROLL`] outside
/// tests.
pub async fn enroll_folded(
    config_path: &Path,
    existing: Option<AgentConfig>,
    server: &str,
    token: &str,
    device_name: &str,
    install: InstallInfo,
    bound: Bound,
) -> anyhow::Result<Enrolled> {
    let machine_id = match &existing {
        Some(cfg) => {
            tracing::info!(machine_id = %cfg.machine_id, "existing config found — reusing its machine fingerprint");
            cfg.machine_id.clone()
        }
        None => roomlerd::machine::derive_machine_id(config_path),
    };
    let fresh = roomlerd::enrollment::enroll_with(
        &client(bound)?,
        EnrollInputs {
            server_url: server,
            enrollment_token: token,
            machine_id: &machine_id,
            machine_name: device_name,
            install: Some(install),
            program: wizard_program(),
        },
    )
    .await?;
    // #4352 — a refused fold (an ephemeral answer for a second org) writes
    // nothing and removes the row the enrollment made.
    match fold(existing, fresh) {
        Err(e) => Err(roomlerd::enrollment::remove_refused_row(e).await),
        folded => folded,
    }
}

/// #3565 — every enroll of the wizard names the wizard, with the version it
/// was built as, which need not be the daemon's it installs. The server keeps
/// it as how the device was enrolled; the device's version is its daemon's
/// own, from its hello.
fn wizard_program() -> EnrollingProgram {
    EnrollingProgram::new(
        EnrollingProgramName::RoomlerSetup,
        env!("CARGO_PKG_VERSION"),
    )
}

/// #3432 — the wizard's client for an enroll: the one its other requests use
/// (`wizard_shared::http`), whose resolver fails with a type of its own, so a
/// name that does not resolve is told from a refused connection. No
/// User-Agent, as `reqwest::Client::new()` had before. #4815: and `bound`,
/// where that client had none.
fn client(bound: Bound) -> anyhow::Result<reqwest::Client> {
    use anyhow::Context as _;
    wizard_shared::http::builder(bound)
        .build()
        .context("building the enroll's HTTP client")
}

/// #3609 — the enroll alone, as the person at the screen: the server's answer
/// for `machine_id`, not yet a config. The fold is the writer's
/// (`machine_write::write`), in this process or in the administrator step that
/// writes a background-service install's machine config. `bound` is
/// [`ENROLL`] outside tests.
pub async fn enroll_issued(
    machine_id: &str,
    server: &str,
    token: &str,
    device_name: &str,
    install: InstallInfo,
    bound: Bound,
) -> anyhow::Result<roomlerd::enrollment::Issued> {
    roomlerd::enrollment::enroll_issued_with(
        &client(bound)?,
        EnrollInputs {
            server_url: server,
            enrollment_token: token,
            machine_id,
            machine_name: device_name,
            install: Some(install),
            program: wizard_program(),
        },
    )
    .await
}

/// FR-129 B2 — enroll `device_name` with a machine id the caller chose, into
/// no existing config: the macOS root half, whose id comes from the hardware
/// (`machine::root_half_machine_id`) because the person cannot read the one
/// root's config holds. The fold into that config happens as root, in the
/// privileged half (`roomlerd adopt-enrollment`), exactly as for a Linux
/// system scope. `bound` is [`ENROLL`] outside tests.
pub async fn enroll_fresh_as(
    server: &str,
    token: &str,
    device_name: &str,
    machine_id: &str,
    install: InstallInfo,
    bound: Bound,
) -> anyhow::Result<Enrolled> {
    tracing::info!(%machine_id, "enrolling with the machine fingerprint the caller chose");
    let fresh = roomlerd::enrollment::enroll_with(
        &client(bound)?,
        EnrollInputs {
            server_url: server,
            enrollment_token: token,
            machine_id,
            machine_name: device_name,
            install: Some(install),
            program: wizard_program(),
        },
    )
    .await?;
    fold(None, fresh)
}

/// The fold itself, without the network: `apply_enrollment`, then the
/// previous row's key retired when the server made another row (F3).
pub(crate) fn fold(existing: Option<AgentConfig>, fresh: AgentConfig) -> anyhow::Result<Enrolled> {
    let previous = existing.clone();
    let (mut cfg, outcome) = roomlerd::enrollment::apply_enrollment(existing, fresh, None, false)?;
    let previous_row =
        roomlerd::enrollment::retire_key_of_previous_row(previous.as_ref(), &mut cfg, &outcome);
    Ok(Enrolled {
        cfg,
        outcome,
        previous_row,
    })
}

/// Finish a folded config before it is saved: a fresh install's defaults on
/// a fresh config only, the touched Advanced options always, the untouched
/// ones on a fresh config only. Returns a note for the person when the
/// options were set aside (an added org).
pub fn finish(
    cfg: &mut AgentConfig,
    outcome: &EnrollOutcome,
    service_install_defaults: bool,
    advanced: &AdvancedOptions,
    overlay_default: Option<bool>,
) -> Result<Option<String>, String> {
    match outcome {
        EnrollOutcome::FreshPrimary => {
            if service_install_defaults {
                roomlerd::enrollment::apply_service_install_defaults(cfg);
            }
            advanced
                .clone()
                .with_overlay_default(overlay_default)
                .apply_to(cfg, false)?;
            Ok(None)
        }
        EnrollOutcome::RefreshedPrimary | EnrollOutcome::ReplacedPrimary => {
            // The device's own values stay; only what the person touched
            // lands on top.
            advanced.apply_to(cfg, true)?;
            Ok(None)
        }
        EnrollOutcome::AppendedOrg { label } => Ok(Some(format!(
            "this machine is already enrolled in another organization, so this one was added beside it as org \"{label}\" (`roomlerd org ls` lists them). The daemon serves it from its next start. Its private network is off until you join it (`roomlerd org overlay {label} netstack`). The Advanced options are the primary enrollment's and were not changed."
        ))),
        EnrollOutcome::RefreshedOrg { label } => Ok(Some(format!(
            "this machine already has this organization as org \"{label}\", beside its primary enrollment; that entry was refreshed (`roomlerd org ls` lists them). The daemon serves it from its next start. The Advanced options are the primary enrollment's and were not changed."
        ))),
    }
}

/// The keys the person touched, for a merge that runs elsewhere (the
/// privileged half's `--config-take`).
pub fn touched_keys(advanced: &AdvancedOptions) -> Vec<String> {
    advanced.touched_keys()
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_ai_remote_control::models::LockOnEnd;

    fn existing() -> AgentConfig {
        let mut cfg = roomlerd::config::test_fixture();
        cfg.overlay_enabled = true;
        cfg.auto_grant_session = false;
        cfg.lock_on_end = LockOnEnd::Always;
        cfg
    }

    fn touched(overlay: Option<bool>, touched: &[&str]) -> AdvancedOptions {
        AdvancedOptions {
            overlay_enabled: overlay,
            advertise_local_subnets: Some(true),
            auto_grant_session: Some(true),
            overlay_advertised_routes: None,
            advertise_routes: None,
            touched: touched.iter().map(|k| k.to_string()).collect(),
        }
    }

    /// A fresh config takes the role's overlay default and the service
    /// install's defaults; every box lands as the screen showed it.
    #[test]
    fn a_fresh_config_takes_the_defaults_and_every_box() {
        let mut cfg = roomlerd::config::test_fixture();
        cfg.overlay_enabled = false;
        cfg.auto_grant_session = false;
        let note = finish(
            &mut cfg,
            &EnrollOutcome::FreshPrimary,
            true,
            &touched(None, &[]),
            Some(true),
        )
        .unwrap();
        assert!(note.is_none());
        assert!(cfg.overlay_enabled, "the role default");
        assert!(
            cfg.auto_grant_session,
            "an untouched box still lands on a fresh config"
        );
        assert_eq!(
            cfg.lock_on_end,
            LockOnEnd::Auto,
            "the service install's default"
        );
    }

    /// #2338 — a refreshed config keeps its own values against an untouched
    /// box and against a fresh install's defaults.
    #[test]
    fn a_refreshed_config_keeps_what_the_device_had() {
        let mut cfg = existing();
        finish(
            &mut cfg,
            &EnrollOutcome::RefreshedPrimary,
            true,
            &touched(Some(false), &[]),
            Some(false),
        )
        .unwrap();
        assert!(
            cfg.overlay_enabled,
            "overlay_enabled survived an untouched box that showed off"
        );
        assert!(!cfg.auto_grant_session, "auto_grant_session survived");
        assert_eq!(
            cfg.lock_on_end,
            LockOnEnd::Always,
            "lock_on_end was not reset to auto"
        );
    }

    /// A box the person touched lands on a refreshed config too — and only
    /// that one.
    #[test]
    fn a_touched_box_lands_on_a_refreshed_config() {
        let mut cfg = existing();
        finish(
            &mut cfg,
            &EnrollOutcome::RefreshedPrimary,
            false,
            &touched(Some(false), &["overlay_enabled"]),
            None,
        )
        .unwrap();
        assert!(!cfg.overlay_enabled, "the touched box");
        assert!(!cfg.auto_grant_session, "the untouched one did not land");
    }

    /// An added org: the primary's options are left alone, and the person is
    /// told.
    #[test]
    fn an_added_org_changes_no_primary_option() {
        let mut cfg = existing();
        let note = finish(
            &mut cfg,
            &EnrollOutcome::AppendedOrg {
                label: "other".into(),
            },
            true,
            &touched(Some(false), &["overlay_enabled", "auto_grant_session"]),
            Some(false),
        )
        .unwrap();
        assert!(cfg.overlay_enabled);
        assert!(!cfg.auto_grant_session);
        assert_eq!(cfg.lock_on_end, LockOnEnd::Always);
        assert!(note.unwrap().contains("\"other\""));
    }

    /// F4 — the wizard's fold (Windows, Linux and macOS per-user) never reads
    /// a config that is there and does not load as "absent". Before the fix it
    /// took the probe's `None` and wrote a fresh config over the device's
    /// settings, unsaid; `save` does not even keep a file that does not parse.
    #[test]
    fn a_config_that_does_not_load_is_said_recovered_and_kept() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // Nothing there, and a config that loads: no word.
        let none = read_existing(&path).unwrap();
        assert!(none.cfg.is_none() && none.warning.is_none());
        roomlerd::config::save(&path, &existing()).unwrap();
        let fine = read_existing(&path).unwrap();
        assert!(fine.cfg.is_some() && fine.warning.is_none());

        // A second save keeps the first as `.prev`; then a hand edit breaks it.
        roomlerd::config::save(&path, &existing()).unwrap();
        std::fs::write(&path, "overlay_enabled = ture\n").unwrap();
        let broken = read_existing(&path).unwrap();
        let warning = broken.warning.expect("said");
        assert!(warning.contains("could not be read"), "{warning}");
        assert!(warning.contains("config.toml.prev"), "{warning}");
        assert!(warning.contains("config.toml.unreadable"), "{warning}");
        let cfg = broken.cfg.expect("its last good copy");
        assert!(cfg.overlay_enabled, "the device's settings carry over");
        assert_eq!(cfg.lock_on_end, LockOnEnd::Always);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("config.toml.unreadable")).unwrap(),
            "overlay_enabled = ture\n",
            "the damaged file is kept"
        );

        // No last good copy: said, kept, and nothing to fold into.
        std::fs::remove_file(dir.path().join("config.toml.prev")).unwrap();
        let lost = read_existing(&path).unwrap();
        assert!(lost.cfg.is_none());
        assert!(
            lost.warning.expect("said").contains("do not carry over"),
            "the person is told the settings are gone"
        );
    }

    /// F3 — the in-process fold retires the WireGuard key when the server
    /// answered with another device row of the same org, and keeps it on the
    /// same row (the ordinary reinstall).
    #[test]
    fn a_new_row_retires_the_key_in_the_wizards_fold() {
        let mut held = existing();
        held.overlay_wg_secret_key = Some("OLD".into());
        let mut same = roomlerd::config::test_fixture();
        same.agent_token = "NEW".into();
        let kept = fold(Some(held.clone()), same).unwrap();
        assert!(kept.previous_row.is_none());
        assert_eq!(kept.cfg.overlay_wg_secret_key.as_deref(), Some("OLD"));

        let mut other = roomlerd::config::test_fixture();
        other.agent_id = "aid-2".into();
        other.machine_id = "mid-2".into();
        let moved = fold(Some(held), other).unwrap();
        assert_eq!(moved.cfg.overlay_wg_secret_key, None);
        assert_eq!(moved.previous_row.expect("a new row").agent_id, "aid");
        assert!(moved.cfg.overlay_enabled, "everything else stays");
    }

    /// #4815 — a bound short enough for a test, shaped like [`ENROLL`]: the
    /// connect phase is half of the whole.
    const SHORT: Bound = Bound::new(Duration::from_secs(2), Duration::from_secs(1));

    /// How late past its bound a path may end on a loaded runner.
    const SLACK: Duration = Duration::from_secs(5);

    /// How long the test waits for a path before it calls it unbounded: past
    /// every bound it gives, slack included.
    const GIVE_UP: Duration = Duration::from_secs(20);

    /// A server that accepts every connection and never says a word: a
    /// TLS-inspecting middlebox, a proxy that keeps the connection and never
    /// answers, a path whose far end is gone. Its port, held until the test ends.
    async fn silent_server() -> u16 {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((tcp, _)) = listener.accept().await {
                held.push(tcp);
            }
        });
        port
    }

    fn install() -> InstallInfo {
        InstallInfo::new(
            roomlerd::enrollment::InstallMethod::Wizard,
            roomlerd::enrollment::InstallScope::Unknown,
        )
    }

    /// How one path ended: its error and how long it took, or why it did not
    /// end with an error.
    type Ended = Result<(anyhow::Error, Duration), String>;

    async fn timed<T>(enroll: impl std::future::Future<Output = anyhow::Result<T>>) -> Ended {
        let started = std::time::Instant::now();
        match tokio::time::timeout(GIVE_UP, enroll).await {
            Err(_) => Err(format!("still waiting after {GIVE_UP:?}")),
            Ok(Ok(_)) => Err("enrolled against a server that never answers".to_string()),
            Ok(Err(e)) => Ok((e, started.elapsed())),
        }
    }

    /// Every enroll the wizard sends, to `server` at once, with [`SHORT`]:
    /// the three daemon paths and the tunnel client's.
    async fn every_enroll(server: &str) -> Vec<(&'static str, Ended)> {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let tunnel = wizard_shared::tunnel_enroll::enroll(
            server, "t", "lap", "mid-3", None, "0.0.0", "test", SHORT,
        );
        let (folded, issued, fresh, tunnel) = tokio::join!(
            timed(enroll_folded(
                &config,
                None,
                server,
                "t",
                "lap",
                install(),
                SHORT
            )),
            timed(enroll_issued("mid", server, "t", "lap", install(), SHORT)),
            timed(enroll_fresh_as(
                server,
                "t",
                "lap-daemon",
                "mid-2",
                install(),
                SHORT
            )),
            timed(tunnel),
        );
        vec![
            ("enroll_folded", folded),
            ("enroll_issued", issued),
            ("enroll_fresh_as", fresh),
            ("tunnel_enroll", tunnel),
        ]
    }

    /// What is wrong with how each path ended. Each must fail `timed_out`,
    /// as `enroll_network` in the diagnostics, at `bound` after it began
    /// (`SLACK` at most past it), and its words must say the token may be
    /// spent exactly when the request was `sent`.
    fn wrong_in(ended: Vec<(&str, Ended)>, bound: Duration, sent: bool) -> Vec<String> {
        use crate::failure::{Failure, Kind, MAY_HAVE_SPENT_THE_TOKEN};
        use roomler_ai_remote_control::setup_diagnostics::ErrorCode;
        let mut wrong = Vec::new();
        for (path, ended) in ended {
            let (err, took) = match ended {
                Ok(ended) => ended,
                Err(why) => {
                    wrong.push(format!("{path}: {why}"));
                    continue;
                }
            };
            let code = crate::diagnostics::enroll_error_code(&err);
            let f = Failure::build(crate::steps::StepId::Enroll, code, false, &err);
            // What each path reads (shown with `--nocapture`).
            println!("{path} after {took:?}: {}: {}", f.kind.wire(), f.words);
            if f.kind != Kind::TimedOut || code != ErrorCode::EnrollNetwork {
                wrong.push(format!("{path}: {:?} ({code:?}): {:?}", f.kind, f.chain));
            }
            if took < bound || took >= bound + SLACK {
                wrong.push(format!(
                    "{path}: ended after {took:?}, at a bound of {bound:?}"
                ));
            }
            if f.words.contains(MAY_HAVE_SPENT_THE_TOKEN) != sent {
                wrong.push(format!(
                    "{path}: sent = {sent}, but the words read {:?}",
                    f.words
                ));
            }
        }
        wrong
    }

    /// #4815 — a network that accepts the enroll's connection and never
    /// answers ends every enroll path at its bound, as `timed_out` with a
    /// Retry, instead of leaving the step on its hourglass. The request went
    /// out, so the words say that the server may have spent the token.
    #[tokio::test]
    async fn an_enroll_that_gets_no_answer_fails_as_timed_out() {
        let port = silent_server().await;
        let ended = every_enroll(&format!("http://127.0.0.1:{port}")).await;
        let wrong = wrong_in(ended, SHORT.total(), true);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    /// #4815 — a TLS handshake that never finishes ends every enroll path at
    /// its connect phase's bound, as `timed_out`. Nothing was sent, so the
    /// words say nothing of the token: the Retry can use it.
    #[tokio::test]
    async fn an_enroll_whose_handshake_never_finishes_fails_at_the_connect_bound() {
        let port = silent_server().await;
        let ended = every_enroll(&format!("https://127.0.0.1:{port}")).await;
        let wrong = wrong_in(ended, SHORT.connect(), false);
        assert!(wrong.is_empty(), "{wrong:#?}");
    }
}
