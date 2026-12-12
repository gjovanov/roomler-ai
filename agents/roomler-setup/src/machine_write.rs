// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! #3609 — who writes a daemon install's config at step 7, and how the
//! background-service role's config reaches the machine.
//!
//! The background-service role's config is the machine's: the service runs it
//! as SYSTEM, and only while SYSTEM and Administrators alone may change it
//! (`roomler_node_core::machine_tree`). So a process running as an
//! administrator writes it, and only such a process:
//!
//! - an elevated wizard writes it itself, as it always has;
//! - a limited wizard has already crossed to the administrator once, for the
//!   step that runs the installer ([`crate::package_step`]). On this role that
//!   step stays after the installer and writes the config: the wizard enrolls
//!   (the network call, which spends the token) and hands the step what the
//!   server issued, over `wizard_shared::step_channel`. One prompt, as before,
//!   and nothing on the checklist moves.
//!
//! ```text
//! wizard (limited)                               step (administrator)
//!   channel made ── runas … --system-context 1 ──> stage, check, msiexec
//!                    <── msi {code}                 (0 or 3010; otherwise it exits)
//!   settle a reinstall's daemon
//!   prepare ──>                                     the parent taken and sealed; the
//!                    <── prepared | failed          config to fold into read; its
//!                                                   path probed
//!   enroll (network) → issued
//!   write {issued, advanced} ──>                    fold, a fresh install's defaults,
//!                    <── written | failed           the boxes, the folder taken, saved
//! ```
//!
//! What crosses is the server's answer and the Advanced options, nothing else.
//! The step builds the config itself (`Issued::into_config`, the one `enroll`
//! writes), folds it into the machine config it read itself, and writes only
//! `machine_global_config_path()`. Every other install (an elevated wizard, the
//! per-user and plain machine-wide roles) runs the same two functions,
//! [`prepare`] and [`write`], in its own process.
//!
//! FR-145 P3b-3 — Setup spends the enrollment token only on a machine tree its
//! save will accept. Before the enroll, after the parent's take and seal and
//! the take of an existing machine folder that an account other than an
//! administrator owns, whatever they answered, Setup looks at `%ProgramData%`,
//! the parent and the machine folder (`seal_parent`, on Windows). It stops
//! there wherever the save's own hold after the enroll would refuse them: a
//! link, an entry that is not a folder, one that ends elsewhere, or a folder
//! such an account still owns. An absent machine folder is no stop.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
#[cfg(target_os = "windows")]
use std::time::Duration;

use roomler_ai_remote_control::setup_diagnostics::ErrorCode;
use roomlerd::config::AgentConfig;
use roomlerd::enrollment::Issued;
use roomlerd::updater::WindowsInstallFlavour;
use serde::{Deserialize, Serialize};

use crate::orchestrator_agent::AdvancedOptions;

/// The wizard's requests to the step, in this order, once each.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Request {
    /// Step 7 up to the enroll ([`prepare`]).
    Prepare,
    /// The rest of it, once the enroll is done ([`write`]).
    Write {
        issued: Box<Issued>,
        advanced: AdvancedOptions,
    },
}

/// The step's words to the wizard.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum Answer {
    /// The installer's exit code: the step's first line, once it has run.
    Msi {
        code: i32,
    },
    Prepared(Prepared),
    Written(Written),
    Failed(Failure),
}

/// What [`prepare`] found, for the wizard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Prepared {
    /// The machine id of the config the enrollment folds into, so the server
    /// keeps its device row. `None`: derived from the path, as on a first
    /// install.
    pub machine_id: Option<String>,
    /// A config was there to fold into: a reinstall.
    pub had_config: bool,
    /// For the person, in order.
    pub warnings: Vec<String>,
}

/// What [`write`] did, for the wizard.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Written {
    /// The device the enrollment landed on (`enrollment::enrolled_identity`).
    pub agent_id: String,
    pub tenant_id: String,
    /// It is another organization's, beside the primary.
    pub added_org: bool,
    /// For the person, in order.
    pub warnings: Vec<String>,
}

/// Why step 7 stopped, with the words for the person.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Failure {
    pub kind: FailureKind,
    pub message: String,
}

/// Which diagnostics code a [`Failure`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureKind {
    ConfigWrite,
    AdvancedOptions,
    Enroll,
}

impl Failure {
    fn config(message: String) -> Self {
        Self {
            kind: FailureKind::ConfigWrite,
            message,
        }
    }

    /// The fold refused the enrollment, in the fold's words.
    fn enrollment(e: &anyhow::Error) -> Self {
        Self {
            kind: FailureKind::Enroll,
            message: format!("enrollment: {e}"),
        }
    }

    /// Record it in the install's diagnostics, as the failure of the step that
    /// is open (#3432). Its words crossed the administrator step's channel as
    /// text, so they are the step's own: a refusal in those words.
    pub fn fail(self) -> crate::failure::Failure {
        let code = match self.kind {
            FailureKind::ConfigWrite => ErrorCode::ConfigWrite,
            FailureKind::AdvancedOptions => ErrorCode::AdvancedOptions,
            FailureKind::Enroll => ErrorCode::EnrollRejected,
        };
        crate::steps::Steps::global().fail(code, crate::failure::Said(self.message))
    }
}

/// Why [`write`] stopped.
pub enum Stopped {
    /// Step 7 failed, in these words.
    Failed(Failure),
    /// #4352 — the fold refused an enrollment the server had already made: an
    /// ephemeral answer for a second organization. Nothing is written; the
    /// caller removes the row it made
    /// ([`roomlerd::enrollment::remove_refused_row`]) and says the result
    /// ([`Failure::enrollment`]).
    Refused(anyhow::Error),
}

impl From<Failure> for Stopped {
    fn from(failure: Failure) -> Self {
        Self::Failed(failure)
    }
}

/// What [`prepare`] read, kept for [`write`].
pub struct Found {
    pub prepared: Prepared,
    existing: Option<AgentConfig>,
}

/// Step 7 up to the enroll, for the config at `config_path`: the config to fold
/// into, read (`enroll_step::read_existing`, which on the machine location
/// repairs and checks it first), and the path probed (`config::probe_writable`).
/// A config this process may not read, or a path it may not write, stops the
/// install here, before the enroll spends the token (#3116). So does a file in
/// the machine folder that was not the machine's as found and could not be
/// kept aside.
pub fn prepare(config_path: &Path) -> Result<Found, Failure> {
    use crate::enroll_step::NotRead;
    use crate::orchestrator_agent::{NOTHING_SPENT, RUN_AS_ADMINISTRATOR, config_unwritable};
    let existing = crate::enroll_step::read_existing(config_path).map_err(|not| match not {
        NotRead::Denied(said) => {
            Failure::config(format!("{said} {RUN_AS_ADMINISTRATOR} {NOTHING_SPENT}"))
        }
        NotRead::Stopped(said) => Failure::config(format!("{said} {NOTHING_SPENT}")),
    })?;
    if let Err(e) = roomlerd::config::probe_writable(config_path) {
        return Err(Failure::config(config_unwritable(config_path, &e)));
    }
    Ok(Found {
        prepared: Prepared {
            machine_id: existing.cfg.as_ref().map(|cfg| cfg.machine_id.clone()),
            had_config: existing.cfg.is_some(),
            warnings: existing.warning.into_iter().collect(),
        },
        existing: existing.cfg,
    })
}

/// The rest of step 7, once the enroll is done: `issued` folded into the config
/// [`prepare`] read (#2338: a reinstall keeps the device's settings), a fresh
/// install's defaults and the boxes the person touched (`enroll_step::finish`),
/// and on the background-service role the machine folder taken for
/// Administrators, before the config is saved at `config_path`.
pub fn write(
    config_path: &Path,
    existing: Option<AgentConfig>,
    issued: Issued,
    advanced: &AdvancedOptions,
    is_system_context: bool,
    flavour: WindowsInstallFlavour,
) -> Result<Written, Stopped> {
    // #3666 — nothing folded, nothing kept (`config::save_fresh`).
    let folds = existing.is_some();
    let crate::enroll_step::Enrolled {
        mut cfg,
        outcome,
        previous_row,
    } = crate::enroll_step::fold(existing, issued.into_config()).map_err(|e| {
        if e.is::<roomlerd::enrollment::EphemeralOrgRefused>() {
            Stopped::Refused(e)
        } else {
            Stopped::Failed(Failure::enrollment(&e))
        }
    })?;
    let mut warnings = Vec::new();
    // F3: the machine id was read back from the config, so the server reuses
    // the row — unless it no longer can; then the old key is retired and said.
    if let Some(row) = &previous_row {
        warnings.push(roomlerd::enrollment::describe_previous_row(
            row,
            &cfg.agent_id,
        ));
    }
    let note = crate::enroll_step::finish(
        &mut cfg,
        &outcome,
        is_system_context,
        advanced,
        crate::orchestrator_agent::overlay_enabled_default(None, flavour),
    )
    .map_err(|message| Failure {
        kind: FailureKind::AdvancedOptions,
        message,
    })?;
    warnings.extend(note);
    // The device this install enrolled: on an org added beside the primary,
    // that org's row, never the primary's (the config's top-level ids).
    let (agent_id, tenant_id) = roomlerd::enrollment::enrolled_identity(&cfg, &outcome);
    let added_org = roomlerd::enrollment::is_added_org(&outcome);
    // #3609 — the machine folder is taken for Administrators first, so the
    // save's own repair seals it: the repair never takes over a folder another
    // account made (a person's daemon stages received files below it). From an
    // account that is not an administrator, the take also leaves that account
    // no entry of the folder's own (FR-145 P3b-3). This runs as an
    // administrator: an elevated wizard, or the step. Best-effort, said if it
    // fails.
    #[cfg(target_os = "windows")]
    if is_system_context && let Err(e) = roomlerd::config::take_machine_folder(config_path) {
        warnings.push(format!(
            "could not take the machine-global config folder for Administrators ({e}); \
             until it belongs to Administrators the service may not run this \
             enrollment as SYSTEM"
        ));
    }
    let config_path = config_path.to_path_buf();
    if folds {
        roomlerd::config::save(&config_path, &cfg)
    } else {
        roomlerd::config::save_fresh(&config_path, &cfg)
    }
    .map_err(|e| Failure::config(format!("write config.toml: {e}")))?;
    Ok(Written {
        agent_id,
        tenant_id,
        added_org,
        warnings,
    })
}

/// The step's end of the channel, connected to the step and checked
/// (Windows). Nowhere else is there a step.
#[cfg(target_os = "windows")]
pub type StepLink = wizard_shared::step_channel::Link;
/// The step's end of the channel: there is no step off Windows.
#[cfg(not(target_os = "windows"))]
pub enum StepLink {}

/// Who writes step 7's config, from the wizard's side.
pub enum ConfigWriter {
    /// This process: an elevated wizard, or a role whose config is the
    /// person's own.
    Local {
        config_path: PathBuf,
        is_system_context: bool,
        existing: Option<Box<AgentConfig>>,
    },
    /// The administrator step, over its channel: a limited wizard's
    /// background-service install.
    Step(StepLink),
}

/// What a limited wizard says when its background-service install has no
/// step to write the machine enrollment: it never writes it itself.
const NO_STEP: &str = "Roomler was installed, but its administrator step ended before it could \
     write this device's enrollment, which on this role only an administrator's process may write. \
     Run Roomler Setup again: nothing was enrolled, and the enrollment token is still unused.";

/// How long one exchange with the step may take: the parent's seal and a few
/// local reads and writes. 180 s, as when the seal was two `icacls` runs of up
/// to 20 s each on a host busy with higher-priority work (#3291).
#[cfg(target_os = "windows")]
const EXCHANGE: Duration = Duration::from_secs(180);

impl ConfigWriter {
    /// The writer for an install whose installer step handed back `link` (a
    /// limited wizard's background-service install), or none. A limited wizard
    /// never writes the background-service role's config itself: without the
    /// step's channel that install stops here.
    pub fn new(
        link: Option<StepLink>,
        config_path: &Path,
        is_system_context: bool,
        wizard_elevated: bool,
    ) -> Result<Self, Failure> {
        if let Some(link) = link {
            return Ok(Self::Step(link));
        }
        if is_system_context && !wizard_elevated {
            return Err(Failure::config(NO_STEP.to_string()));
        }
        Ok(Self::Local {
            config_path: config_path.to_path_buf(),
            is_system_context,
            existing: None,
        })
    }

    /// The config is written in this process.
    pub fn is_local(&self) -> bool {
        matches!(self, Self::Local { .. })
    }

    /// [`prepare`], here or in the step. Here on the background-service role,
    /// as in the step, the parent is then taken and sealed
    /// ([`sealed_after_the_read`]).
    pub async fn prepare(&mut self) -> Result<Prepared, Failure> {
        match self {
            Self::Local {
                config_path,
                is_system_context,
                existing,
            } => {
                let found = prepare(config_path)?;
                *existing = found.existing.map(Box::new);
                #[cfg(target_os = "windows")]
                if *is_system_context {
                    return sealed_after_the_read(config_path, found.prepared);
                }
                #[cfg(not(target_os = "windows"))]
                let _ = is_system_context;
                Ok(found.prepared)
            }
            #[cfg(target_os = "windows")]
            Self::Step(link) => match exchange(link, &Request::Prepare).await {
                Ok(Answer::Prepared(prepared)) => Ok(prepared),
                Ok(Answer::Failed(failure)) => Err(failure),
                Ok(other) => Err(Failure::config(format!(
                    "the administrator step answered {other:?} where it reads the config. {}",
                    crate::orchestrator_agent::NOTHING_SPENT
                ))),
                Err(e) => Err(Failure::config(format!(
                    "the administrator step ended before it read this device's config ({e}). {}",
                    crate::orchestrator_agent::NOTHING_SPENT
                ))),
            },
            #[cfg(not(target_os = "windows"))]
            Self::Step(never) => match *never {},
        }
    }

    /// [`write`], here or in the step. `flavour` is the role's; the step's is
    /// always the machine-wide one.
    pub async fn write(
        &mut self,
        issued: Issued,
        advanced: &AdvancedOptions,
        flavour: WindowsInstallFlavour,
    ) -> Result<Written, Failure> {
        match self {
            Self::Local {
                config_path,
                is_system_context,
                existing,
            } => {
                // An elevated wizard writing the machine's config does not
                // close until the write returns (`main.rs`'s close guard): it
                // runs to its end once begun, and waits on nothing remote.
                #[cfg(target_os = "windows")]
                let running =
                    (*is_system_context).then(crate::unix_daemon::PrivilegedRunning::begin);
                let written = write(
                    config_path,
                    existing.take().map(|cfg| *cfg),
                    issued,
                    advanced,
                    *is_system_context,
                    flavour,
                );
                #[cfg(target_os = "windows")]
                drop(running);
                match written {
                    Ok(written) => Ok(written),
                    Err(Stopped::Failed(failure)) => Err(failure),
                    Err(Stopped::Refused(e)) => Err(Failure::enrollment(
                        &roomlerd::enrollment::remove_refused_row(e).await,
                    )),
                }
            }
            #[cfg(target_os = "windows")]
            Self::Step(link) => {
                let _ = flavour;
                let request = Request::Write {
                    issued: Box::new(issued),
                    advanced: advanced.clone(),
                };
                match exchange(link, &request).await {
                    Ok(Answer::Written(written)) => Ok(written),
                    Ok(Answer::Failed(failure)) => Err(failure),
                    Ok(other) => Err(Failure::config(format!(
                        "the administrator step answered {other:?} where it writes the config"
                    ))),
                    Err(e) => Err(Failure::config(format!(
                        "the administrator step ended before it said it wrote this device's \
                         config ({e})"
                    ))),
                }
            }
            #[cfg(not(target_os = "windows"))]
            Self::Step(never) => match *never {},
        }
    }
}

/// One request to the step and its answer, within [`EXCHANGE`].
#[cfg(target_os = "windows")]
async fn exchange(link: &mut StepLink, request: &Request) -> std::io::Result<Answer> {
    let line = serde_json::to_string(request).map_err(std::io::Error::other)?;
    link.send(&line).await?;
    let answer = tokio::time::timeout(EXCHANGE, link.recv())
        .await
        .map_err(|_| {
            std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("no answer within {} s", EXCHANGE.as_secs()),
            )
        })??;
    serde_json::from_str(&answer)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// rc.52, #3609, #4488: `%ProgramData%\roomler`, the parent of the machine
/// config at `config_path`, as the process that writes that config leaves it
/// (an elevated wizard, or the step): taken for Administrators first, by
/// handle (`config::take_machine_parent`: a person's daemon may have made it),
/// then sealed through one handle to it, the one that judged it a plain folder
/// (`config::seal_machine_parent`). A parent that is not a plain folder, or
/// holds an explicit entry that is neither an allow nor a deny, is not sealed:
/// it and all it holds keep their permissions. A take or a seal that fails is
/// a warning, and no seal follows a take that failed, so a parent the take
/// could not take stays as found for the look below. The warnings, for the
/// person.
///
/// `Err` when what the machine folder holds could not be kept aside, or a
/// folder could not be closed while the save judges what it holds
/// (`config::Untaken::Stopped`): the install stops there, before the enroll
/// spends the token, saying so. So does (FR-145 P3b-3) a take that wrote the
/// parent's owner but not its DACL, where the parent as the take leaves it is
/// refused: the machine tree's check at a start would refuse it, or the look
/// below would be refused its open of it. The words say what refuses it, and
/// how to reset the parent's permissions.
///
/// FR-145 P3b-3 — then an existing machine folder that an account other than
/// an administrator owns is taken for Administrators
/// (`config::take_existing_machine_folder`, which makes nothing), so that
/// account holds no right in it while the enroll runs; a take that fails is a
/// warning, and one that wrote the folder's owner but not its DACL says so: the
/// save after the enroll seals that folder, and that account then keeps no
/// entry there. Such a take stops the install instead, as at the parent, where
/// the folder as it leaves it is refused: an entry that account still holds
/// is its way back in until that save, after the token. The look below then
/// does not run. Last, whatever the takes and the seal answered, Setup looks at the
/// parent and the machine folder (`config::check_machine_folder_before_the_token`,
/// which makes nothing): Setup spends the enrollment token only on a machine
/// tree its save will accept. A link, an entry that is not a folder, or one
/// that ends elsewhere at either, or either still owned by such an account
/// (its take failed, or `ROOMLERD_MACHINE_TREE_REPAIR=0` turned it off), stops
/// the install the same way: the save after the enroll would refuse it. So
/// does (FR-145 P3b-3) a link, an entry that is not a folder, or one that ends
/// elsewhere at `%ProgramData%` itself, in words that name no command. Any
/// change made to the tree after the look still costs the token: the save's
/// own hold, its repair or the service's check then refuses what changed or
/// seals it, and nothing is written through it.
#[cfg(target_os = "windows")]
pub(crate) fn seal_parent(config_path: &Path) -> Result<Vec<String>, Failure> {
    let mut warnings = match roomlerd::config::take_machine_parent(config_path) {
        Err(e) => untaken(e, |e| {
            format!(
                "could not take the machine-global config directory's parent for Administrators ({e})"
            )
        })?,
        Ok(_) => match roomlerd::config::seal_machine_parent(config_path) {
            Err(e) => untaken(e, |e| {
                format!(
                    "could not restrict permissions on the machine-global config directory ({e})"
                )
            })?,
            Ok(()) => Vec::new(),
        },
    };
    if let Err(e) = roomlerd::config::take_existing_machine_folder(config_path) {
        warnings.extend(untaken(e, |e| {
            format!("could not take the machine-global config folder for Administrators ({e})")
        })?);
    }
    if let Err(e) = roomlerd::config::check_machine_folder_before_the_token(config_path) {
        warnings.extend(untaken(e, |e| {
            format!("could not look at the machine-global config directory and folder ({e})")
        })?);
    }
    Ok(warnings)
}

/// What the read as found (`prepared`, from [`prepare`]) gives the person once
/// the parent is taken and sealed ([`seal_parent`]), as the step and an
/// elevated wizard both run them on the background-service role: the seal's
/// warnings, then the read's. #3666: only once the config was read as found:
/// sealed first, a parent another account made would read as the machine's,
/// and a sealed folder moved into it would be folded.
///
/// FR-145 P3b-2 — a stop at the seal is said alone. The read's warnings say
/// what the install will write (a fresh config in place of one that is not
/// carried over, a last good copy used), which no install that stops before
/// the token writes.
#[cfg(target_os = "windows")]
fn sealed_after_the_read(config_path: &Path, mut prepared: Prepared) -> Result<Prepared, Failure> {
    prepared.warnings.splice(0..0, seal_parent(config_path)?);
    Ok(prepared)
}

/// [`seal_parent`]'s answer for `e`: a stop before the token, or the warning
/// `said` words.
#[cfg(target_os = "windows")]
fn untaken(
    e: roomlerd::config::Untaken,
    said: impl FnOnce(&str) -> String,
) -> Result<Vec<String>, Failure> {
    use crate::orchestrator_agent::NOTHING_SPENT;
    match e {
        roomlerd::config::Untaken::Stopped(why) => {
            Err(Failure::config(format!("{why} {NOTHING_SPENT}")))
        }
        roomlerd::config::Untaken::Failed(why) => Ok(vec![said(&why)]),
    }
}

/// How long the step waits, once the installer ran, for the wizard to finish
/// the enroll and hand it over: a reinstall's daemon settling (90 s), the
/// enroll's network call, and room to spare.
#[cfg(target_os = "windows")]
const STEP_BUDGET: Duration = Duration::from_secs(20 * 60);

/// The step's side once the installer ran (`code`, 0 or 3010) on the
/// background-service role: reach the wizard's channel for `stage`, say the
/// installer ran, and serve its two requests for the machine config
/// (`machine_global_config_path`, never a path the wizard names). Its exit
/// code: `code` once the config is written, otherwise one of
/// `package_step::exit_code`'s codes for after the install. A watchdog ends the
/// step after [`STEP_BUDGET`], never in the middle of the write.
#[cfg(target_os = "windows")]
pub fn hand_over(stage: &str, code: i32) -> i32 {
    use crate::package_step::exit_code;
    static GATE: Mutex<()> = Mutex::new(());
    let name = wizard_shared::step_channel::pipe_name(stage);
    let Ok(pipe) = wizard_shared::step_channel::connect(&name) else {
        return exit_code::NO_WIZARD;
    };
    let Ok(read_half) = pipe.try_clone() else {
        return exit_code::NO_WIZARD;
    };
    std::thread::spawn(|| {
        std::thread::sleep(STEP_BUDGET);
        let _gate = GATE.lock().unwrap_or_else(|e| e.into_inner());
        std::process::exit(exit_code::TIMED_OUT);
    });
    let mut writer = pipe;
    if send(&mut writer, &Answer::Msi { code }).is_err() {
        return exit_code::NO_WIZARD;
    }
    let mut reader = std::io::BufReader::new(read_half);
    let config_path = roomlerd::config::machine_global_config_path();
    match serve(&mut reader, &mut writer, &config_path, &GATE) {
        Served::Written => code,
        Served::Failed => exit_code::WRITE_FAILED,
        Served::HungUp | Served::Refused(_) => exit_code::NOT_WRITTEN,
    }
}

/// The step's first word, from the wizard's side: wait for process `pid`, the
/// step, to connect, and read the installer's exit code.
#[cfg(target_os = "windows")]
pub async fn accept_install(
    listener: wizard_shared::step_channel::Listener,
    pid: u32,
) -> std::io::Result<(i32, StepLink)> {
    let mut link = listener.accept(pid).await?;
    let line = link.recv().await?;
    match serde_json::from_str::<Answer>(&line) {
        Ok(Answer::Msi { code }) => Ok((code, link)),
        _ => Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "the step's first word was not the installer's exit code",
        )),
    }
}

/// How the step's side of the conversation ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Served {
    /// The config is written.
    Written,
    /// Step 7 stopped, and the wizard was told why.
    Failed,
    /// The wizard hung up before it asked for the write.
    HungUp,
    /// The wizard asked for something out of turn, or said something that is
    /// not a request: nothing is written.
    Refused(String),
}

/// The step's side, once the installer has run and `Answer::Msi` is sent: the
/// wizard's two requests, in order, for the config at `config_path`, which is
/// the machine's (`hand_over`) and never one the wizard names. The read as
/// found, the parent's seal and the write each run under `gate`, which the
/// step's watchdog takes before it ends the process, so the process never ends
/// in the middle of one.
pub fn serve<R: BufRead, W: Write>(
    reader: &mut R,
    writer: &mut W,
    config_path: &Path,
    gate: &Mutex<()>,
) -> Served {
    match next_request(reader) {
        Ok(Request::Prepare) => {}
        Ok(Request::Write { .. }) => {
            return Served::Refused("a write before the config was read".into());
        }
        Err(end) => return end,
    }
    // Under `gate` too: the read as found holds the machine's folders closed
    // until it writes them back.
    let found = {
        let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        prepare(config_path)
    };
    let found = match found {
        Ok(found) => found,
        Err(failure) => {
            let _ = send(writer, &Answer::Failed(failure));
            return Served::Failed;
        }
    };
    #[allow(unused_mut)]
    let mut prepared = found.prepared;
    // The parent taken and sealed, as an elevated wizard does, here and only
    // for the machine's own config (`sealed_after_the_read`).
    #[cfg(target_os = "windows")]
    if config_path == roomlerd::config::machine_global_config_path().as_path() {
        let sealed = {
            let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
            sealed_after_the_read(config_path, prepared)
        };
        prepared = match sealed {
            Ok(prepared) => prepared,
            Err(failure) => {
                let _ = send(writer, &Answer::Failed(failure));
                return Served::Failed;
            }
        };
    }
    if send(writer, &Answer::Prepared(prepared)).is_err() {
        return Served::HungUp;
    }
    let (issued, advanced) = match next_request(reader) {
        Ok(Request::Write { issued, advanced }) => (*issued, advanced),
        Ok(Request::Prepare) => return Served::Refused("the config was read already".into()),
        Err(end) => return end,
    };
    let issued = match fit_issued(issued).and_then(|issued| {
        advanced
            .validate()
            .map(|()| issued)
            .map_err(|e| format!("the step refused the options: {e}"))
    }) {
        Ok(issued) => issued,
        Err(message) => {
            let _ = send(writer, &Answer::Failed(Failure::config(message)));
            return Served::Failed;
        }
    };
    let written = {
        let _gate = gate.lock().unwrap_or_else(|e| e.into_inner());
        write(
            config_path,
            found.existing,
            issued,
            &advanced,
            true,
            WindowsInstallFlavour::PerMachine,
        )
    };
    match written {
        Ok(written) => {
            let _ = send(writer, &Answer::Written(written));
            Served::Written
        }
        Err(stopped) => {
            let failure = match stopped {
                Stopped::Failed(failure) => failure,
                // Off the gate: nothing is written, and the removal is a
                // network call of a few seconds at most.
                Stopped::Refused(e) => Failure::enrollment(&remove_in_step(e)),
            };
            let _ = send(writer, &Answer::Failed(failure));
            Served::Failed
        }
    }
}

/// #4352 — [`roomlerd::enrollment::remove_refused_row`] from the step, which is
/// synchronous and runs outside any runtime: on a thread of its own, with a
/// runtime of its own, so it works whatever called the step. A removal that
/// cannot run leaves the refusal saying the row is still on the server.
fn remove_in_step(e: anyhow::Error) -> anyhow::Error {
    let kept = e
        .downcast_ref::<roomlerd::enrollment::EphemeralOrgRefused>()
        .cloned();
    let removal = std::thread::spawn(move || {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => runtime.block_on(roomlerd::enrollment::remove_refused_row(e)),
            Err(_) => e,
        }
    });
    removal.join().unwrap_or_else(|_| match kept {
        Some(refused) => refused.into(),
        None => anyhow::anyhow!("the enrollment was refused"),
    })
}

/// The wizard's next request, or how the conversation ended instead.
fn next_request<R: BufRead>(reader: &mut R) -> Result<Request, Served> {
    match wizard_shared::step_channel::read_line(reader) {
        Ok(line) => serde_json::from_str(&line)
            .map_err(|e| Served::Refused(format!("not a request the step reads ({e})"))),
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => Err(Served::HungUp),
        Err(e) => Err(Served::Refused(e.to_string())),
    }
}

fn send<W: Write>(writer: &mut W, answer: &Answer) -> std::io::Result<()> {
    let line = serde_json::to_string(answer).map_err(std::io::Error::other)?;
    wizard_shared::step_channel::write_line(writer, &line)
}

/// What the wizard handed over, as the step takes it: each value of the shape
/// an enrollment gives it, and the server reached over TLS, as `enroll` posted
/// to it (a loopback one excepted). Anything else is refused, naming the value.
fn fit_issued(mut issued: Issued) -> Result<Issued, String> {
    fn plain(value: &str, max: usize) -> bool {
        !value.is_empty()
            && value.len() <= max
            && !value.chars().any(|c| c.is_control() || c.is_whitespace())
    }
    let refused = |what: &str| Err(format!("the step refused the enrollment's {what}"));
    if crate::launch::safe_server(&issued.server_url).is_none() {
        return refused("server");
    }
    issued.server_url = roomler_ai_remote_control::server_url::secure(&issued.server_url, false)
        .url
        .trim_end_matches('/')
        .to_string();
    for (what, value) in [
        ("device id", &issued.agent_id),
        ("organization id", &issued.tenant_id),
    ] {
        if !plain(value, 64) || !value.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return refused(what);
        }
    }
    if !plain(&issued.agent_token, 16 * 1024) {
        return refused("token");
    }
    if !plain(&issued.machine_id, 256) {
        return refused("machine id");
    }
    let name = &issued.machine_name;
    if name.trim().is_empty() || name.len() > 1024 || name.chars().any(char::is_control) {
        return refused("device name");
    }
    Ok(issued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use roomler_ai_remote_control::models::LockOnEnd;

    pub(super) fn issued() -> Issued {
        Issued {
            server_url: "https://roomler.ai".into(),
            agent_id: "6af285450d1b34b5d32ea7c1".into(),
            tenant_id: "6a975e17971e2d55ddcdedb2".into(),
            agent_token: "header.payload.signature".into(),
            machine_id: "f00dfeed".into(),
            machine_name: "Front desk".into(),
            ephemeral: false,
        }
    }

    pub(super) fn advanced() -> AdvancedOptions {
        AdvancedOptions {
            overlay_enabled: None,
            advertise_local_subnets: Some(true),
            auto_grant_session: Some(false),
            overlay_advertised_routes: None,
            advertise_routes: None,
            touched: vec!["auto_grant_session".into()],
        }
    }

    fn line(request: &Request) -> String {
        format!("{}\n", serde_json::to_string(request).unwrap())
    }

    fn answers(sent: &[u8]) -> Vec<Answer> {
        String::from_utf8_lossy(sent)
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    /// A config path in a folder of its own, never the machine's.
    fn scratch() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir
            .path()
            .join("roomler")
            .join("roomler")
            .join("config.toml");
        (dir, path)
    }

    /// The wire: a request and an answer read back as sent, and a request
    /// carrying anything more than its own fields is not one.
    #[test]
    fn the_wire_reads_back_and_takes_nothing_more() {
        let sent = serde_json::to_string(&Request::Prepare).unwrap();
        assert_eq!(sent, r#""prepare""#);
        let write = serde_json::to_string(&Request::Write {
            issued: Box::new(issued()),
            advanced: advanced(),
        })
        .unwrap();
        assert!(matches!(
            serde_json::from_str::<Request>(&write).unwrap(),
            Request::Write { .. }
        ));
        let extra = write.replacen(
            r#""ephemeral":false"#,
            r#""ephemeral":false,"exec_enabled":true"#,
            1,
        );
        assert_ne!(extra, write, "the fixture holds the key");
        assert!(serde_json::from_str::<Request>(&extra).is_err());
        let path = write.replacen(r#"{"write":{"#, r#"{"write":{"config_path":"C:\\x","#, 1);
        assert!(
            serde_json::from_str::<Request>(&path).is_err(),
            "no path on the wire"
        );
        for answer in [
            Answer::Msi { code: 3010 },
            Answer::Prepared(Prepared {
                machine_id: Some("m".into()),
                had_config: true,
                warnings: vec!["w".into()],
            }),
            Answer::Written(Written::default()),
            Answer::Failed(Failure::config("no".into())),
        ] {
            let text = serde_json::to_string(&answer).unwrap();
            assert_eq!(serde_json::from_str::<Answer>(&text).unwrap(), answer);
        }
    }

    /// The step writes nothing unless it is asked to read first and to write
    /// second, and a wizard that hangs up in between leaves nothing written.
    #[test]
    fn the_step_writes_only_when_asked_in_turn() {
        let gate = Mutex::new(());
        let (_dir, path) = scratch();
        let write = line(&Request::Write {
            issued: Box::new(issued()),
            advanced: advanced(),
        });

        let mut out = Vec::new();
        let served = serve(&mut write.as_bytes(), &mut out, &path, &gate);
        assert!(matches!(served, Served::Refused(_)), "{served:?}");
        assert!(out.is_empty() && !path.exists());

        let mut out = Vec::new();
        let asked = line(&Request::Prepare);
        let served = serve(&mut asked.as_bytes(), &mut out, &path, &gate);
        assert_eq!(served, Served::HungUp);
        assert!(matches!(answers(&out)[..], [Answer::Prepared(_)]));
        assert!(!path.exists(), "nothing written");

        let twice = format!("{asked}{asked}");
        let served = serve(&mut twice.as_bytes(), &mut Vec::new(), &path, &gate);
        assert!(matches!(served, Served::Refused(_)), "{served:?}");
        assert!(!path.exists());

        let junk = format!("{asked}{{\"write\":42}}\n");
        let served = serve(&mut junk.as_bytes(), &mut Vec::new(), &path, &gate);
        assert!(matches!(served, Served::Refused(_)), "{served:?}");
        assert!(!path.exists());
    }

    /// Asked in turn, the step folds the enrollment into a fresh config with
    /// the background service's defaults and the boxes, and says which device
    /// it wrote.
    #[test]
    fn the_step_writes_what_the_server_issued_with_the_services_defaults() {
        let gate = Mutex::new(());
        let (_dir, path) = scratch();
        let talk = format!(
            "{}{}",
            line(&Request::Prepare),
            line(&Request::Write {
                issued: Box::new(issued()),
                advanced: advanced(),
            })
        );
        let mut out = Vec::new();
        assert_eq!(
            serve(&mut talk.as_bytes(), &mut out, &path, &gate),
            Served::Written
        );
        let said = answers(&out);
        assert!(
            matches!(&said[0], Answer::Prepared(p) if !p.had_config && p.machine_id.is_none()),
            "{said:?}"
        );
        let Answer::Written(written) = &said[1] else {
            panic!("{said:?}");
        };
        assert_eq!(written.agent_id, "6af285450d1b34b5d32ea7c1");
        assert_eq!(written.tenant_id, "6a975e17971e2d55ddcdedb2");
        assert!(!written.added_org);
        let cfg = roomlerd::config::load(&path).unwrap();
        assert_eq!(cfg.agent_token, "header.payload.signature");
        assert_eq!(cfg.machine_name, "Front desk");
        assert_eq!(cfg.lock_on_end, LockOnEnd::Auto, "the service's default");
        assert!(cfg.overlay_enabled, "the machine roles' default");
        assert!(!cfg.auto_grant_session, "the box as the person set it");
        assert!(!cfg.exec_enabled, "an enrollment's own default");
    }

    /// What the step takes from the wizard is the shape of an enrollment, and
    /// an option the Server page could not have sent is refused before
    /// anything is written.
    #[test]
    fn the_step_refuses_what_no_enrollment_gives() {
        let gate = Mutex::new(());
        let refused = |issued: Issued, advanced: AdvancedOptions| {
            let (_dir, path) = scratch();
            let talk = format!(
                "{}{}",
                line(&Request::Prepare),
                line(&Request::Write {
                    issued: Box::new(issued),
                    advanced,
                })
            );
            let mut out = Vec::new();
            let served = serve(&mut talk.as_bytes(), &mut out, &path, &gate);
            let failed = matches!(answers(&out).last(), Some(Answer::Failed(_)));
            served == Served::Failed && failed && !path.exists()
        };
        let with = |edit: fn(&mut Issued)| {
            let mut i = issued();
            edit(&mut i);
            i
        };
        assert!(refused(
            with(|i| i.server_url = "ftp://x".into()),
            advanced()
        ));
        assert!(refused(
            with(|i| i.server_url = "https://a b".into()),
            advanced()
        ));
        assert!(refused(with(|i| i.agent_id = "../x".into()), advanced()));
        assert!(refused(with(|i| i.tenant_id = String::new()), advanced()));
        assert!(refused(with(|i| i.agent_token = "a\nb".into()), advanced()));
        assert!(refused(with(|i| i.machine_id = "a b".into()), advanced()));
        assert!(refused(
            with(|i| i.machine_name = "a\u{7}".into()),
            advanced()
        ));
        let mut bad_route = advanced();
        bad_route.advertise_routes = Some("10.0.0.0/33".into());
        assert!(refused(issued(), bad_route));

        // Plaintext to a remote server is not what `enroll` posted to.
        let gate = Mutex::new(());
        let (_dir, path) = scratch();
        let talk = format!(
            "{}{}",
            line(&Request::Prepare),
            line(&Request::Write {
                issued: Box::new(with(|i| i.server_url = "http://roomler.ai/".into())),
                advanced: advanced(),
            })
        );
        assert_eq!(
            serve(&mut talk.as_bytes(), &mut Vec::new(), &path, &gate),
            Served::Written
        );
        let cfg = roomlerd::config::load(&path).unwrap();
        assert_eq!(cfg.server_url, "https://roomler.ai");
    }

    /// Who writes: a limited wizard's background-service install goes through
    /// its step and never writes the config itself; everything else writes in
    /// this process.
    #[test]
    fn a_limited_wizard_never_writes_the_machine_config_itself() {
        let (_dir, path) = scratch();
        assert!(
            ConfigWriter::new(None, &path, true, false).is_err(),
            "no step, no write"
        );
        assert!(
            ConfigWriter::new(None, &path, true, true)
                .unwrap()
                .is_local()
        );
        assert!(
            ConfigWriter::new(None, &path, false, false)
                .unwrap()
                .is_local()
        );
        assert!(
            ConfigWriter::new(None, &path, false, true)
                .unwrap()
                .is_local()
        );
    }

    #[cfg(target_os = "windows")]
    mod on_ntfs {
        use super::*;
        use roomler_node_core::machine_tree::test_support::{
            GUESTS, MissingConfig, USERS, aces, another_account, elevated_or_skip, icacls,
            junction, local_guest, me, missing_config, names, owner, protected, same_account, sddl,
            sealed, set_dacl,
        };
        use roomler_node_core::machine_tree::{self, MachineTree};

        const ROOT: &str = "ROOMLER_TEST_MACHINE_WRITE_ROOT";
        const THIS_TEST: &str = "machine_write::tests::on_ntfs::a_limited_setups_machine_enrollment_is_owned_by_administrators_and_sealed";
        const PERSON_TEST: &str = "machine_write::tests::on_ntfs::a_limited_setup_on_a_tree_a_person_made_comes_out_the_same";
        const PLANTED_TEST: &str = "machine_write::tests::on_ntfs::a_limited_setup_never_folds_into_a_folder_moved_into_a_parent_a_person_made";
        const SWITCH_TEST: &str = "machine_write::tests::on_ntfs::the_repair_switch_skips_the_parents_take_and_never_its_seal";
        const STOPS_TEST: &str = "machine_write::tests::on_ntfs::the_install_stops_before_the_token_when_a_save_could_not_keep_aside_what_it_did_not_judge";
        const SEAL_STOP_TEST: &str = "machine_write::tests::on_ntfs::the_parents_seal_stops_before_the_token_when_a_save_could_not_keep_aside_what_it_did_not_judge";
        const KEEP_ASIDE_TEST: &str = "machine_write::tests::on_ntfs::under_a_folder_another_account_owns_setup_keeps_aside_what_was_not_the_machines";
        const KEEP_ASIDE_STOPS_TEST: &str = "machine_write::tests::on_ntfs::under_a_parent_another_account_owns_setup_stops_before_the_token_when_it_cannot_keep_aside";
        const LINK_TEST: &str = "machine_write::tests::on_ntfs::a_link_at_the_machine_folder_stops_setup_before_the_token_under_a_parent_another_account_owns";
        const NO_FOLDER_TEST: &str = "machine_write::tests::on_ntfs::the_parents_seal_leaves_a_missing_machine_folder_missing";
        const SAID_ALONE_TEST: &str = "machine_write::tests::on_ntfs::an_elevated_setup_that_stops_before_the_token_says_only_why";
        const ENTRY_TEST: &str = "machine_write::tests::on_ntfs::a_machine_folder_that_is_no_folder_or_ends_elsewhere_stops_setup_before_the_token";
        const KEPT_BY_REFUSED_TEST: &str = "machine_write::tests::on_ntfs::setup_stops_before_the_token_where_a_save_cannot_hold_the_machine_folder_to_keep_aside";
        const TAKEN_BEFORE_TEST: &str = "machine_write::tests::on_ntfs::setup_takes_a_machine_folder_another_account_owns_before_the_token";
        const NOT_TAKEN_TEST: &str = "machine_write::tests::on_ntfs::a_machine_folder_another_account_still_owns_stops_setup_before_the_token";
        const LOOK_TEST: &str = "machine_write::tests::on_ntfs::the_look_stops_setup_before_the_token_at_a_parent_its_save_would_refuse";
        const BASE_TEST: &str = "machine_write::tests::on_ntfs::a_program_data_that_is_a_link_no_folder_or_ends_elsewhere_stops_setup_before_the_token";
        const PARENT_KEPT_OUT_TEST: &str = "machine_write::tests::on_ntfs::setup_takes_a_parent_that_keeps_administrators_out_before_the_token";
        const FOLDER_KEPT_OUT_TEST: &str = "machine_write::tests::on_ntfs::setup_takes_a_machine_folder_that_keeps_administrators_out_before_the_token";
        /// A config with a key no build writes, planted in the machine folder.
        const PLANTED: &str = "server_url = \"https://roomler.ai\"\nagent_token = \"tok\"\n\
                               agent_id = \"aid\"\ntenant_id = \"tid\"\nmachine_id = \"mid\"\n\
                               machine_name = \"planted\"\nplanted_marker = \"planted\"\n";
        /// A key file the daemon loads from `peer-auth\`, and what it holds.
        const KEY_FILE: &str = "66f0c0ffee00000000000a01.json";
        const KEY_HELD: &str = r#"{"version":1}"#;
        /// Which parent [`the_switch_case`] finds: `link` or `plain`.
        const CASE: &str = "ROOMLER_TEST_MACHINE_WRITE_CASE";
        const CHECKED: &str = "MACHINE WRITE CHECKED";

        /// `%ProgramData%`'s own DACL: SYSTEM and Administrators full control,
        /// full control for whoever creates an entry below it (CREATOR OWNER),
        /// Users read and execute, and Users' right to add files and folders.
        const PROGRAM_DATA: &str = "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICIIO;FA;;;CO)(A;OICI;0x1200a9;;;BU)(A;CI;0x116;;;BU)";

        /// The field's case (a fresh install of the background-service role
        /// from a Setup a person started, an administrator at its one prompt):
        /// the machine config comes out Administrators', SYSTEM's and
        /// Administrators' alone, in a sealed machine folder, and the service's
        /// check takes it.
        ///
        /// A child process runs it, with `%ProgramData%` a stand-in under a
        /// temporary folder: the machine's folders are read once per process.
        /// In it the wizard's side runs on a thread with a limited copy of this
        /// test's token (Administrators deny-only, Medium integrity), as a
        /// Setup a person started has; the step's side runs with the test's own,
        /// elevated one.
        #[test]
        fn a_limited_setups_machine_enrollment_is_owned_by_administrators_and_sealed() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_wizard_and_its_step(Path::new(&root));
            }
            if !elevated_or_skip("Setup's machine write") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            // What the service leaves on a fresh install, before Setup writes:
            // both folders Administrators', inheriting all they hold.
            let program_data = stand_in(root.path());
            for dir in [
                program_data.join("roomler"),
                program_data.join("roomler").join("roomler"),
            ] {
                assert!(
                    icacls(&dir, &["/setowner", "*S-1-5-32-544"]),
                    "{}",
                    dir.display()
                );
                assert!(icacls(&dir, &["/reset"]), "{}", dir.display());
            }
            run_the_child(THIS_TEST, root.path());
        }

        /// G7, the same install on a host where a person's daemon staged a
        /// received file before the service ever ran: the parent, the machine
        /// folder and the staging folder are that person's. The step takes the
        /// parent and the machine folder for Administrators, and the service's
        /// check takes the result; what the person made below keeps its owner.
        #[test]
        fn a_limited_setup_on_a_tree_a_person_made_comes_out_the_same() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_wizard_and_its_step(Path::new(&root));
            }
            if !elevated_or_skip("Setup's machine write over a person's tree") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let program_data = stand_in(root.path());
            let person = local_guest().unwrap_or_else(|| USERS.to_string());
            let staging = program_data.join("roomler").join("roomler").join("staging");
            std::fs::create_dir(&staging).unwrap();
            for dir in [
                program_data.join("roomler"),
                program_data.join("roomler").join("roomler"),
                staging.clone(),
            ] {
                assert!(
                    icacls(&dir, &["/setowner", &format!("*{person}")]),
                    "{}",
                    dir.display()
                );
            }
            let staging_owner = owner(&sddl(&staging));
            run_the_child(PERSON_TEST, root.path());
            assert_eq!(
                owner(&sddl(&staging)),
                staging_owner,
                "the person's own folder"
            );
        }

        /// #3666 — the same install where a sealed machine folder holding an
        /// administrator's config and `.prev` was moved into a parent a person
        /// made. Setup reads the config as found, before the step takes the
        /// parent: nothing is folded (the child sees no config to keep), the
        /// config is written fresh, and no `.prev` is kept.
        #[test]
        fn a_limited_setup_never_folds_into_a_folder_moved_into_a_parent_a_person_made() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_wizard_and_its_step(Path::new(&root));
            }
            if !elevated_or_skip("Setup's machine write over a folder moved in") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let program_data = stand_in(root.path());
            let person = local_guest().unwrap_or_else(|| USERS.to_string());
            let parent = program_data.join("roomler");
            let folder = parent.join("roomler");
            assert!(icacls(&parent, &["/setowner", &format!("*{person}")]));
            set_dacl(&folder, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
            let planted = "server_url = \"https://roomler.ai\"\nagent_token = \"tok\"\n\
                           agent_id = \"aid\"\ntenant_id = \"tid\"\nmachine_id = \"mid\"\n\
                           machine_name = \"planted\"\nplanted_marker = \"planted\"\n";
            for name in ["config.toml", "config.toml.prev"] {
                let file = folder.join(name);
                std::fs::write(&file, planted).unwrap();
                set_dacl(&file, "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            }
            run_the_child(PLANTED_TEST, root.path());
            assert!(
                !folder.join("config.toml.prev").exists(),
                "no .prev is kept"
            );
            let written = std::fs::read_to_string(folder.join("config.toml")).unwrap();
            assert!(!written.contains("planted"), "{written}");
        }

        /// An install whose machine folder holds a copy (`.prev`) that was
        /// not the machine's as found (the folder lets Users add to it), and
        /// every name it is kept aside under in use, stops before the enroll
        /// spends the token, and says so. The parent, the folder and the copy
        /// keep their owners and entries, and the copy what it holds.
        #[test]
        fn the_install_stops_before_the_token_when_a_save_could_not_keep_aside_what_it_did_not_judge()
         {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_install_that_stops(Path::new(&root));
            }
            if !elevated_or_skip("Setup's install beside a copy it cannot keep aside") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let program_data = stand_in(root.path());
            let parent = program_data.join("roomler");
            let folder = parent.join("roomler");
            for dir in [&parent, &folder] {
                assert!(icacls(dir, &["/reset"]), "icacls /reset {}", dir.display());
                assert!(icacls(dir, &["/setowner", "*S-1-5-32-544"]));
            }
            let copy = folder.join("config.toml.prev");
            std::fs::write(&copy, "agent_token = \"p\"\n").unwrap();
            set_dacl(&copy, "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            assert!(icacls(&copy, &["/setowner", "*S-1-5-32-544"]));
            for n in 0..10 {
                let name = match n {
                    0 => "config.toml.prev.set-aside".to_string(),
                    n => format!("config.toml.prev.set-aside-{n}"),
                };
                std::fs::write(folder.join(name), "in use").unwrap();
            }
            let found = [sddl(&parent), sddl(&folder), sddl(&copy)];
            run_the_child(STOPS_TEST, root.path());
            assert_eq!(
                [sddl(&parent), sddl(&folder), sddl(&copy)],
                found,
                "the owners and entries as found"
            );
            assert_eq!(
                std::fs::read_to_string(&copy).unwrap(),
                "agent_token = \"p\"\n"
            );
        }

        /// [`STOPS_TEST`]'s child, with the stand-in under `root` for the
        /// machine's `ProgramData`: Setup's read of the machine config, as its
        /// step runs it, stops with the words that say no token was spent.
        fn the_install_that_stops(root: &Path) {
            use crate::orchestrator_agent::{NOTHING_SPENT, RUN_AS_ADMINISTRATOR};
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(
                config_path.starts_with(root),
                "the machine config here is the stand-in's, never this computer's: {}",
                config_path.display()
            );
            let copy = config_path.with_extension("toml.prev");
            match prepare(&config_path) {
                Ok(_) => panic!("prepared: the install would go on to spend the token"),
                Err(failure) => {
                    let said = failure.message;
                    assert!(said.contains(NOTHING_SPENT), "{said}");
                    assert!(said.contains(&copy.display().to_string()), "{said}");
                    assert!(!said.contains(RUN_AS_ADMINISTRATOR), "{said}");
                }
            }
            println!("{CHECKED}");
        }

        /// The parent Setup's seal finds ([`the_parents_seal_ends_as_it_always_has`]).
        #[derive(Debug, Clone, Copy)]
        enum Found {
            /// Made below `%ProgramData%`, inheriting all it holds.
            AsMade,
            /// With an entry of its own that gives another account (Guests)
            /// full control, handed down: #4485 keeps one on a waiting host
            /// until an elevated save.
            AnotherAccountsEntry,
            /// Sealed by an earlier install, as a reinstall finds it.
            SealedBefore,
            /// With a machine folder and a config another account owns (G7).
            BelowAnotherAccounts,
        }

        impl Found {
            const ALL: [Found; 4] = [
                Found::AsMade,
                Found::AnotherAccountsEntry,
                Found::SealedBefore,
                Found::BelowAnotherAccounts,
            ];

            /// The parent's entries after the seal, in order.
            fn sealed(self) -> Vec<&'static str> {
                match self {
                    Found::AsMade | Found::BelowAnotherAccounts => {
                        vec!["A;OICI;FA;;;BA", "A;OICI;FA;;;SY"]
                    }
                    Found::AnotherAccountsEntry => {
                        vec!["A;OICI;FA;;;BA", "A;OICI;FA;;;SY", "A;OICI;FA;;;BG"]
                    }
                    Found::SealedBefore => vec!["A;OICI;FA;;;SY", "A;OICI;FA;;;BA"],
                }
            }
        }

        /// `%ProgramData%\roomler` below a stand-in under `root`, found as
        /// `found` says: the parent, the machine folder in it, the config in
        /// that, and the attempt record beside it, each inheriting all it
        /// holds before `found` changes it.
        fn parent_found(root: &Path, found: Found) -> [PathBuf; 4] {
            let parent = stand_in(root).join("roomler");
            let folder = parent.join("roomler");
            let config = folder.join("config.toml");
            let record = parent.join("last-system-context-attempt.json");
            std::fs::write(&config, b"x").unwrap();
            std::fs::write(&record, b"{}").unwrap();
            // Inherited entries only, whatever entry of its own a new entry
            // comes with on the machine running this.
            for entry in [&parent, &folder, &config, &record] {
                assert!(icacls(entry, &["/reset"]), "{} inherits", entry.display());
            }
            match found {
                Found::AsMade => {}
                Found::AnotherAccountsEntry => {
                    assert!(icacls(&parent, &["/grant", "*S-1-5-32-546:(OI)(CI)F"]));
                }
                Found::SealedBefore => {
                    set_dacl(&parent, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
                    assert!(icacls(&parent, &["/setowner", "*S-1-5-32-544"]));
                }
                Found::BelowAnotherAccounts => {
                    let other = another_account();
                    for entry in [&folder, &config] {
                        assert!(icacls(entry, &["/setowner", &format!("*{other}")]));
                    }
                }
            }
            [parent, folder, config, record]
        }

        /// #4488 — what Setup's seal of `%ProgramData%\roomler` leaves, on a
        /// stand-in, for each parent it can find: the folder Administrators',
        /// its DACL protected, SYSTEM and Administrators full control of it,
        /// its subfolders and its files, and any other entry of its own kept;
        /// each entry below it keeps its owner and holds what that DACL hands
        /// down. The owner, the protected flag and each
        /// entry with its inheritance flags, in order.
        #[test]
        fn the_parents_seal_ends_as_it_always_has() {
            if !elevated_or_skip("the parent's seal") {
                return;
            }
            for found in Found::ALL {
                let root = tempfile::tempdir().unwrap();
                let [parent, folder, config, record] = parent_found(root.path(), found);
                let below = [(&folder, "OICIID"), (&config, "ID"), (&record, "ID")];
                let owners: Vec<String> = below.iter().map(|(e, _)| owner(&sddl(e))).collect();
                let warnings = seal_parent(&config).expect("the seal goes on");
                assert!(warnings.is_empty(), "{found:?}: {warnings:?}");
                let got = sddl(&parent);
                assert_eq!(owner(&got), "BA", "{found:?}: {got}");
                assert!(protected(&got), "{found:?}: {got}");
                assert_eq!(aces(&got), found.sealed(), "{found:?}: {got}");
                for ((entry, inherited), was) in below.iter().zip(&owners) {
                    let got = sddl(entry);
                    let what = format!("{found:?}: {}: {got}", entry.display());
                    assert_eq!(&owner(&got), was, "it keeps its owner: {what}");
                    assert!(!protected(&got), "{what}");
                    let want: Vec<String> = found
                        .sealed()
                        .iter()
                        .map(|ace| ace.replacen(";OICI;", &format!(";{inherited};"), 1))
                        .collect();
                    assert_eq!(aces(&got), want, "{what}");
                }
            }
        }

        /// #4488 — a parent that is not a plain folder is refused, with the
        /// warning the person has always had: a link, never followed (what it
        /// leads to keeps its owner and DACL), and a file at its name, which
        /// stays a file.
        #[test]
        fn a_parent_that_is_not_a_plain_folder_is_refused_with_its_warning() {
            let root = tempfile::tempdir().unwrap();
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir_all(elsewhere.join("roomler")).unwrap();
            let parent = root.path().join("roomler");
            junction(&parent, &elsewhere);
            let target = sddl(&elsewhere);
            assert_eq!(
                seal_parent(&parent.join("roomler").join("config.toml")).expect("the seal goes on"),
                vec![format!(
                    "could not restrict permissions on the machine-global config directory ({} \
                     is a link (a junction or a symbolic link), not a plain folder)",
                    parent.display()
                )]
            );
            assert_eq!(sddl(&elsewhere), target, "what it leads to is as it was");

            let file = root.path().join("a-file");
            std::fs::write(&file, b"x").unwrap();
            let warnings =
                seal_parent(&file.join("roomler").join("config.toml")).expect("the seal goes on");
            let said = format!(
                "could not restrict permissions on the machine-global config directory (create {}: ",
                file.display()
            );
            assert!(
                matches!(&warnings[..], [w] if w.starts_with(&said)),
                "{warnings:?}"
            );
            assert_eq!(std::fs::read(&file).unwrap(), b"x", "it stays a file");
        }

        /// #4488 — a parent holding an entry of a kind the seal cannot write
        /// back (a conditional entry, neither an allow nor a deny) is refused
        /// before anything changes, with the warning the person has had for a
        /// parent the seal could not restrict, naming the entry's kind: it, the
        /// machine folder in it and the config there are left byte for byte as
        /// they were. The service's check refuses such a parent anyway.
        #[test]
        fn a_parent_with_an_entry_the_seal_cannot_write_back_is_left_as_found() {
            let root = tempfile::tempdir().unwrap();
            let parent = root.path().join("roomler");
            let folder = parent.join("roomler");
            std::fs::create_dir_all(&folder).unwrap();
            let config = folder.join("config.toml");
            std::fs::write(&config, b"x").unwrap();
            // This test's own account too, so that it opens the parent as the
            // seal does whether or not it runs elevated.
            set_dacl(
                &parent,
                &format!(
                    "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;{})\
                     (XA;OICI;FA;;;WD;(Member_of {{SID(BA)}}))",
                    me()
                ),
            );
            let entries = [&parent, &folder, &config];
            let found: Vec<String> = entries.iter().map(|e| sddl(e)).collect();
            assert!(found[0].contains("(XA;"), "{}", found[0]);
            assert_eq!(
                seal_parent(&config).expect("the seal goes on"),
                vec![format!(
                    "could not restrict permissions on the machine-global config directory ({} \
                     carries an access rule of a kind the seal cannot write back (type 9), so \
                     it keeps its permissions)",
                    parent.display()
                )]
            );
            let after: Vec<String> = entries.iter().map(|e| sddl(e)).collect();
            assert_eq!(after, found, "left as it was");
        }

        /// #4488 — `ROOMLERD_MACHINE_TREE_REPAIR=0` skips the take of the
        /// machine config's parent and never its seal: a parent that is a
        /// link is refused by the take, in its words, or with the switch off
        /// taken not at all, and by the seal, in its own; a plain parent a
        /// person made is sealed either way, and ends the same. FR-145 P3b-3:
        /// Setup's look then stops at such a link before the token, either
        /// way. A child process runs each case, with `%ProgramData%` a
        /// stand-in, as [`the_wizard_and_its_step`] does.
        #[test]
        fn the_repair_switch_skips_the_parents_take_and_never_its_seal() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_switch_case(Path::new(&root));
            }
            for repair_off in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let program_data = root.path().join("ProgramData");
                std::fs::create_dir(&program_data).unwrap();
                let elsewhere = root.path().join("elsewhere");
                std::fs::create_dir_all(elsewhere.join("roomler")).unwrap();
                junction(&program_data.join("roomler"), &elsewhere);
                let target = sddl(&elsewhere);
                run_the_case(root.path(), "link", repair_off);
                assert_eq!(sddl(&elsewhere), target, "what it leads to is as it was");
            }
            if !elevated_or_skip("the parent's seal with the repair switched off") {
                return;
            }
            let mut ends = Vec::new();
            for repair_off in [false, true] {
                let root = tempfile::tempdir().unwrap();
                let parent = stand_in(root.path()).join("roomler");
                let person = another_account();
                assert!(icacls(&parent, &["/setowner", &format!("*{person}")]));
                run_the_case(root.path(), "plain", repair_off);
                ends.push([sddl(&parent), sddl(&parent.join("roomler"))]);
            }
            assert_eq!(
                ends[0], ends[1],
                "the switch changes nothing the seal leaves"
            );
        }

        /// One case of [`the_repair_switch_skips_the_parents_take_and_never_its_seal`],
        /// in the child: Setup's seal of the parent of the machine config,
        /// which is the stand-in's.
        fn the_switch_case(root: &Path) {
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let parent = root.join("ProgramData").join("roomler");
            let repair_off = std::env::var_os("ROOMLERD_MACHINE_TREE_REPAIR").is_some();
            match std::env::var(CASE).as_deref() {
                Ok("link") => {
                    use roomlerd::config::Untaken;
                    let link = format!(
                        "{} is a link (a junction or a symbolic link), not a plain folder",
                        parent.display()
                    );
                    match roomlerd::config::take_machine_parent(&config_path) {
                        Ok(false) if repair_off => {}
                        Err(Untaken::Failed(why)) if !repair_off => assert_eq!(why, link),
                        other => panic!("the take, repair off {repair_off}: {other:?}"),
                    }
                    assert_eq!(
                        roomlerd::config::seal_machine_parent(&config_path),
                        Err(Untaken::Failed(link))
                    );
                    let said = match seal_parent(&config_path) {
                        Ok(warnings) => {
                            panic!("Setup would go on to spend the token: {warnings:?}")
                        }
                        Err(failure) => failure.message,
                    };
                    assert!(
                        said.contains(&format!("{} is a link", parent.display())),
                        "{said}"
                    );
                    assert!(
                        said.contains(crate::orchestrator_agent::NOTHING_SPENT),
                        "{said}"
                    );
                }
                Ok("plain") => {
                    let warnings = seal_parent(&config_path).expect("the seal goes on");
                    assert!(warnings.is_empty(), "{warnings:?}");
                    let got = sddl(&parent);
                    assert_eq!(owner(&got), "BA", "{got}");
                    assert!(protected(&got), "{got}");
                    assert_eq!(aces(&got), Found::AsMade.sealed(), "{got}");
                }
                other => panic!("no such case: {other:?}"),
            }
            println!("{CHECKED}");
        }

        /// Run [`SWITCH_TEST`] in a child process for the stand-in under
        /// `root`, finding the parent as `case` says, with the repair switched
        /// off when `repair_off`.
        fn run_the_case(root: &Path, case: &str, repair_off: bool) {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([SWITCH_TEST, "--exact", "--nocapture", "--test-threads=1"])
                .env(ROOT, root)
                .env(CASE, case)
                .env_remove("ROOMLERD_MACHINE_TREE_REPAIR")
                .env_remove("ROOMLER_NODE_MACHINE_TREE_REPAIR");
            if repair_off {
                child.env("ROOMLERD_MACHINE_TREE_REPAIR", "0");
            }
            let out = child.output().unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            assert!(
                out.status.success(),
                "{case}, repair off {repair_off}: {said}"
            );
            assert!(said.contains(CHECKED), "the child ran the case: {said}");
        }

        /// The parent's seal, as Setup runs it (in the wizard or in its step),
        /// stops before the token when the machine folder holds a copy that
        /// was not the machine's as found and that cannot be kept aside (every
        /// name it is kept aside under is in use): no warning lets the install
        /// go on, and the parent, the folder and the copy are as found.
        #[test]
        fn the_parents_seal_stops_before_the_token_when_a_save_could_not_keep_aside_what_it_did_not_judge()
         {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_seal_stop(Path::new(&root));
            }
            if !elevated_or_skip("the parent's seal beside a copy that cannot be kept aside") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let tree = missing_config(root.path(), MissingConfig::CopyInAnOpenFolder);
            for n in 0..10 {
                let name = match n {
                    0 => "config.toml.prev.set-aside".to_string(),
                    n => format!("config.toml.prev.set-aside-{n}"),
                };
                std::fs::write(tree.folder().join(name), "in use").unwrap();
            }
            run_the_child(SEAL_STOP_TEST, root.path());
        }

        /// [`SEAL_STOP_TEST`] in the child, on the stand-in under `root`.
        fn the_seal_stop(root: &Path) {
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let tree = MachineTree::here();
            let copy = std::fs::read(tree.prev()).unwrap();
            let found = [sddl(tree.parent()), sddl(tree.folder()), sddl(&tree.prev())];
            for (entry, was) in ["parent", "folder", "copy"].iter().zip(&found) {
                println!("SDDL C7 {entry} {was}");
            }
            let said = match seal_parent(&config_path) {
                Err(failure) => failure.message,
                Ok(warnings) => {
                    panic!("the parent's seal let the install go on to the token: {warnings:?}")
                }
            };
            assert!(
                said.contains(crate::orchestrator_agent::NOTHING_SPENT),
                "{said}"
            );
            assert!(
                said.contains(&tree.prev().display().to_string()),
                "it names the copy: {said}"
            );
            assert_eq!(
                [sddl(tree.parent()), sddl(tree.folder()), sddl(&tree.prev())],
                found,
                "the owners and entries as found"
            );
            assert_eq!(std::fs::read(tree.prev()).unwrap(), copy);
            println!("{CHECKED}");
        }

        /// FR-145 P3b — Setup where the parent, then the machine folder, is
        /// owned by an account that is not an administrator, and a sealed
        /// machine folder holds a config, its copy and a key file in
        /// `peer-auth\`, each SYSTEM's and Administrators' alone: none was the
        /// machine's as found, since that account could have moved them in.
        /// Setup's read keeps each aside under the name no reader loads,
        /// holding what it held, and says the config is not carried over. The
        /// parent's seal goes on, the write that follows the enroll folds none
        /// of them, and the service's check takes what it leaves.
        #[test]
        fn under_a_folder_another_account_owns_setup_keeps_aside_what_was_not_the_machines() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_keep_aside(Path::new(&root));
            }
            if !elevated_or_skip("Setup's keep-aside under a folder another account owns") {
                return;
            }
            let other = another_account();
            for theirs in ["the parent", "the machine folder"] {
                let root = tempfile::tempdir().unwrap();
                let parent = stand_in(root.path()).join("roomler");
                let folder = parent.join("roomler");
                set_dacl(&folder, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
                assert!(icacls(&folder, &["/setowner", "*S-1-5-32-544"]));
                let keys = folder.join("peer-auth");
                std::fs::create_dir(&keys).unwrap();
                assert!(icacls(&keys, &["/setowner", "*S-1-5-32-544"]));
                for (file, held) in [
                    (folder.join("config.toml"), PLANTED),
                    (folder.join("config.toml.prev"), PLANTED),
                    (keys.join(KEY_FILE), KEY_HELD),
                ] {
                    std::fs::write(&file, held).unwrap();
                    set_dacl(&file, "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
                    assert!(icacls(&file, &["/setowner", "*S-1-5-32-544"]));
                }
                let dir = match theirs {
                    "the parent" => &parent,
                    _ => &folder,
                };
                assert!(
                    icacls(dir, &["/setowner", &format!("*{other}")]),
                    "{theirs} to {other}"
                );
                run_the_child(KEEP_ASIDE_TEST, root.path());
            }
        }

        /// [`KEEP_ASIDE_TEST`]'s child, on the stand-in under `root`.
        fn the_keep_aside(root: &Path) {
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let tree = MachineTree::here();
            let aside = |name: &str| tree.folder().join(name);
            let kept = [
                (config_path.clone(), aside("config.toml.set-aside"), PLANTED),
                (tree.prev(), aside("config.toml.prev.set-aside"), PLANTED),
                (
                    tree.keys().join(KEY_FILE),
                    aside(&format!("peer-auth.{KEY_FILE}.set-aside")),
                    KEY_HELD,
                ),
            ];
            let found = match prepare(&config_path) {
                Ok(found) => found,
                Err(failure) => panic!("Setup's read stopped: {}", failure.message),
            };
            let said = format!("{} is not carried over", config_path.display());
            assert!(
                found.prepared.warnings.iter().any(|w| w.starts_with(&said)),
                "it says the config is not carried over: {:?}",
                found.prepared.warnings
            );
            for (at, aside, held) in &kept {
                assert!(!at.exists(), "{} is no longer at its name", at.display());
                assert_eq!(
                    std::fs::read_to_string(aside).ok().as_deref(),
                    Some(*held),
                    "{} holds what {} held",
                    aside.display(),
                    at.display()
                );
            }
            match seal_parent(&config_path) {
                Ok(warnings) => assert!(warnings.is_empty(), "{warnings:?}"),
                Err(failure) => panic!("the parent's seal stopped: {}", failure.message),
            }
            let written = write(
                &config_path,
                found.existing,
                issued(),
                &advanced(),
                true,
                WindowsInstallFlavour::PerMachine,
            );
            match written {
                Ok(_) => {}
                Err(Stopped::Failed(failure)) => panic!("not written: {}", failure.message),
                Err(Stopped::Refused(e)) => panic!("refused: {e:#}"),
            }
            let config = std::fs::read_to_string(&config_path).unwrap();
            assert!(!config.contains("planted"), "nothing folded: {config}");
            assert!(!tree.prev().exists(), "no copy is kept");
            assert_eq!(
                std::fs::read_dir(tree.keys()).unwrap().count(),
                0,
                "no key file is loaded"
            );
            for (_, aside, held) in &kept {
                assert_eq!(
                    std::fs::read_to_string(aside).ok().as_deref(),
                    Some(*held),
                    "{} as it was kept",
                    aside.display()
                );
            }
            assert_eq!(machine_tree::check(&tree), Ok(()), "the service takes it");
            println!("{CHECKED}");
        }

        /// FR-145 P3b — Setup where the parent is owned by an account that is
        /// not an administrator, and a sealed machine folder holds a copy that
        /// was not the machine's as found, with every name it is kept aside
        /// under taken by a folder: Setup's read stops before the enroll spends
        /// the token, and says so. The parent, the folder and the copy keep
        /// their owners and entries, and the copy what it holds.
        #[test]
        fn under_a_parent_another_account_owns_setup_stops_before_the_token_when_it_cannot_keep_aside()
         {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_install_that_stops(Path::new(&root));
            }
            if !elevated_or_skip("Setup under a parent another account owns, beside a copy") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let parent = stand_in(root.path()).join("roomler");
            let folder = parent.join("roomler");
            set_dacl(&folder, "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
            assert!(icacls(&folder, &["/setowner", "*S-1-5-32-544"]));
            let copy = folder.join("config.toml.prev");
            std::fs::write(&copy, "agent_token = \"p\"\n").unwrap();
            set_dacl(&copy, "D:P(A;;FA;;;SY)(A;;FA;;;BA)");
            assert!(icacls(&copy, &["/setowner", "*S-1-5-32-544"]));
            for n in 0..10 {
                let name = match n {
                    0 => "config.toml.prev.set-aside".to_string(),
                    n => format!("config.toml.prev.set-aside-{n}"),
                };
                std::fs::create_dir(folder.join(name)).unwrap();
            }
            assert!(icacls(
                &parent,
                &["/setowner", &format!("*{}", another_account())]
            ));
            let found = [sddl(&parent), sddl(&folder), sddl(&copy)];
            run_the_child(KEEP_ASIDE_STOPS_TEST, root.path());
            assert_eq!(
                [sddl(&parent), sddl(&folder), sddl(&copy)],
                found,
                "the owners and entries as found"
            );
            assert_eq!(
                std::fs::read_to_string(&copy).unwrap(),
                "agent_token = \"p\"\n"
            );
        }

        /// FR-145 P3b — Setup where the parent is owned by an account that is
        /// not an administrator, and the machine folder is a junction to an
        /// empty folder elsewhere: the probe stops at that parent, so the
        /// parent's seal stops Setup before the enroll spends the token,
        /// saying what is at the machine folder. Nothing is made where the
        /// junction leads, which keeps its owner and DACL.
        #[test]
        fn a_link_at_the_machine_folder_stops_setup_before_the_token_under_a_parent_another_account_owns()
         {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_link_that_stops(Path::new(&root));
            }
            if !elevated_or_skip("Setup beside a link at the machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let parent = stand_in(root.path()).join("roomler");
            let folder = parent.join("roomler");
            std::fs::remove_dir(&folder).unwrap();
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            junction(&folder, &elsewhere);
            assert!(icacls(
                &parent,
                &["/setowner", &format!("*{}", another_account())]
            ));
            let target = sddl(&elsewhere);
            run_the_child(LINK_TEST, root.path());
            assert_eq!(
                std::fs::read_dir(&elsewhere).unwrap().count(),
                0,
                "nothing is made where the junction leads"
            );
            assert_eq!(sddl(&elsewhere), target, "what it leads to is as it was");
        }

        /// [`LINK_TEST`]'s child, on the stand-in under `root`: Setup's read
        /// and the parent's seal, as Setup runs them before the enroll.
        fn the_link_that_stops(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let folder = config_path.parent().unwrap().to_path_buf();
            let said = match prepare(&config_path).and_then(|_| seal_parent(&config_path)) {
                Ok(warnings) => panic!("Setup would go on to spend the token: {warnings:?}"),
                Err(failure) => failure.message,
            };
            assert!(said.contains(NOTHING_SPENT), "{said}");
            assert!(
                said.contains(&format!("{} is a link", folder.display())),
                "it says what is at the machine folder: {said}"
            );
            println!("{CHECKED}");
        }

        /// FR-145 P3b-2 — an elevated Setup, which writes the machine's
        /// config in its own process, where an account that is not an
        /// administrator owns the parent and the machine folder is a junction
        /// to a folder holding a config. The parent's seal stops Setup before
        /// the token, and the person is told that stop alone, as the step's
        /// answer tells it: nothing of what the read would have said about the
        /// config, which describes a write that does not happen. What the
        /// junction leads to is as it was.
        #[test]
        fn an_elevated_setup_that_stops_before_the_token_says_only_why() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_stop_said_alone(Path::new(&root));
            }
            if !elevated_or_skip("an elevated Setup that stops before the token") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let parent = stand_in(root.path()).join("roomler");
            let folder = parent.join("roomler");
            std::fs::remove_dir(&folder).unwrap();
            let elsewhere = root.path().join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let config = elsewhere.join("config.toml");
            std::fs::write(&config, PLANTED).unwrap();
            junction(&folder, &elsewhere);
            assert!(icacls(
                &parent,
                &["/setowner", &format!("*{}", another_account())]
            ));
            let target = (sddl(&elsewhere), sddl(&config));
            run_the_child(SAID_ALONE_TEST, root.path());
            assert_eq!(
                std::fs::read_to_string(&config).unwrap(),
                PLANTED,
                "the config where the junction leads holds what it held"
            );
            assert_eq!(
                (sddl(&elsewhere), sddl(&config)),
                target,
                "what the junction leads to keeps its entries"
            );
            let left: Vec<String> = std::fs::read_dir(&elsewhere)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            assert_eq!(
                left,
                vec!["config.toml".to_string()],
                "nothing is made or kept aside where the junction leads"
            );
        }

        /// [`SAID_ALONE_TEST`]'s child, on the stand-in under `root`: the
        /// writer of an elevated Setup, read up to the enroll.
        fn the_stop_said_alone(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let folder = config_path.parent().unwrap().to_path_buf();
            let mut writer = ConfigWriter::new(None, &config_path, true, true).expect("a writer");
            let said = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
                .block_on(writer.prepare())
            {
                Ok(prepared) => panic!(
                    "Setup would go on to the token, saying {:?}",
                    prepared.warnings
                ),
                Err(failure) => failure.message,
            };
            assert!(said.contains(NOTHING_SPENT), "{said}");
            assert!(
                said.contains(&format!("{} is a link", folder.display())),
                "it says what is at the machine folder: {said}"
            );
            assert!(
                !said.contains("carried over") && !said.contains("fresh config"),
                "it says nothing of a write that does not happen: {said}"
            );
            println!("{CHECKED}");
        }

        /// FR-145 P3b-2 — Setup where the parent is owned by an account that
        /// is not an administrator, and at the machine folder's name stands a
        /// file, or a folder whose short name is that name, so that the name
        /// ends elsewhere: the parent's seal stops Setup before the token,
        /// saying what is at the machine folder. What stands there keeps its
        /// owner, its DACL and what it holds.
        #[test]
        fn a_machine_folder_that_is_no_folder_or_ends_elsewhere_stops_setup_before_the_token() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_entry_that_stops(Path::new(&root));
            }
            if !elevated_or_skip("Setup beside a machine folder that is not one") {
                return;
            }
            for case in ["file", "short-name"] {
                let root = tempfile::tempdir().unwrap();
                let parent = stand_in(root.path()).join("roomler");
                let folder = parent.join("roomler");
                std::fs::remove_dir(&folder).unwrap();
                // Protected, so that the parent's seal hands it nothing.
                let at = if case == "file" {
                    std::fs::write(&folder, b"x").unwrap();
                    set_dacl(&folder, "D:P(A;;FA;;;SY)(A;;FA;;;BA)(A;;0x1200a9;;;BU)");
                    folder.clone()
                } else {
                    let long = parent.join("roomler-long");
                    std::fs::create_dir(&long).unwrap();
                    if !short_name(&long, "ROOMLER") {
                        eprintln!(
                            "SKIPPED the short-name case of {ENTRY_TEST}: this volume gives no \
                             short names, so it proved nothing here"
                        );
                        continue;
                    }
                    set_dacl(
                        &long,
                        "D:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;0x1200a9;;;BU)",
                    );
                    long
                };
                assert!(icacls(
                    &parent,
                    &["/setowner", &format!("*{}", another_account())]
                ));
                let found = sddl(&at);
                run_the_child_with(ENTRY_TEST, root.path(), &[(CASE, case)]);
                assert_eq!(
                    sddl(&at),
                    found,
                    "{case}: what stands there keeps its owner and DACL"
                );
                if case == "file" {
                    assert_eq!(std::fs::read(&at).unwrap(), b"x", "a file still");
                } else {
                    assert_eq!(
                        std::fs::read_dir(&at).unwrap().count(),
                        0,
                        "nothing is made in it"
                    );
                }
            }
        }

        /// [`ENTRY_TEST`]'s child, on the stand-in under `root`: Setup's read
        /// and the parent's seal, as Setup runs them before the enroll.
        fn the_entry_that_stops(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let folder = config_path.parent().unwrap().to_path_buf();
            let what = match std::env::var(CASE).as_deref() {
                Ok("file") => format!("{} is not a folder", folder.display()),
                Ok("short-name") => format!("{} ends elsewhere", folder.display()),
                other => panic!("no such case: {other:?}"),
            };
            let said = match prepare(&config_path).and_then(|_| seal_parent(&config_path)) {
                Ok(warnings) => panic!("Setup would go on to spend the token: {warnings:?}"),
                Err(failure) => failure.message,
            };
            assert!(said.contains(NOTHING_SPENT), "{said}");
            assert!(
                said.contains(&what),
                "it says what is at the machine folder: {said}"
            );
            println!("{CHECKED}");
        }

        /// FR-145 P3b-2 — Setup where the sealed machine folder denies
        /// Administrators the right to list it: a save's keep-aside cannot
        /// hold the folder, so what was not the machine's as found
        /// (`peer-auth\`, which does not open) is not moved, and Setup's read
        /// stops before the enroll spends the token, saying why. The folder
        /// keeps its owner and DACL, and nothing is made or moved in it.
        #[test]
        fn setup_stops_before_the_token_where_a_save_cannot_hold_the_machine_folder_to_keep_aside()
        {
            /// Lifts the folder's deny whatever the test says, so that it can
            /// be listed and removed.
            struct Lifted<'a>(&'a Path);
            impl Drop for Lifted<'_> {
                fn drop(&mut self) {
                    let _ = icacls(self.0, &["/remove:d", "*S-1-5-32-544"]);
                }
            }
            if let Some(root) = std::env::var_os(ROOT) {
                return the_keep_aside_refused(Path::new(&root));
            }
            if !elevated_or_skip("Setup where a save cannot hold the machine folder") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let folder = stand_in(root.path()).join("roomler").join("roomler");
            set_dacl(&folder, "D:P(D;;0x1;;;BA)(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)");
            assert!(icacls(&folder, &["/setowner", "*S-1-5-32-544"]));
            let lifted = Lifted(&folder);
            let found = sddl(&folder);
            run_the_child_with(KEPT_BY_REFUSED_TEST, root.path(), &[]);
            assert_eq!(sddl(&folder), found, "the machine folder as found");
            drop(lifted);
            assert_eq!(
                std::fs::read_dir(&folder).unwrap().count(),
                0,
                "nothing is made or moved in it"
            );
        }

        /// [`KEPT_BY_REFUSED_TEST`]'s child, on the stand-in under `root`:
        /// Setup's read and the parent's seal, as Setup runs them before the
        /// enroll.
        fn the_keep_aside_refused(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let folder = config_path.parent().unwrap().to_path_buf();
            let said = match prepare(&config_path).and_then(|_| seal_parent(&config_path)) {
                Ok(warnings) => panic!("Setup would go on to spend the token: {warnings:?}"),
                Err(failure) => failure.message,
            };
            assert!(said.contains(NOTHING_SPENT), "{said}");
            assert!(
                said.contains(&format!(
                    "it is not moved ({} could not be used",
                    folder.display()
                )),
                "why: a save could not hold the machine folder: {said}"
            );
            println!("{CHECKED}");
        }

        /// Give the entry at `path` the short (8.3) name `short`
        /// (`fsutil file setshortname`). `false` where the volume gives no
        /// short names, or the call failed.
        fn short_name(path: &Path, short: &str) -> bool {
            std::process::Command::new("fsutil")
                .args(["file", "setshortname"])
                .arg(path)
                .arg(short)
                .output()
                .is_ok_and(|out| out.status.success())
        }

        /// [`run_the_child`] with `envs` set in the child, once FR-145's
        /// switches are taken out of what it inherits.
        fn run_the_child_with(test: &str, root: &Path, envs: &[(&str, &str)]) {
            if let Err(said) = the_child_said(test, root, envs) {
                panic!("{said}");
            }
        }

        /// [`run_the_child_with`]'s run, answering what a child that failed,
        /// or did not run the case, said, so that a test of several cases
        /// says each case's answer.
        fn the_child_said(test: &str, root: &Path, envs: &[(&str, &str)]) -> Result<(), String> {
            let mut child = std::process::Command::new(std::env::current_exe().unwrap());
            child
                .args([test, "--exact", "--nocapture", "--test-threads=1"])
                .env(ROOT, root);
            for name in [
                "ROOMLERD_MACHINE_TREE_REPAIR",
                "ROOMLER_NODE_MACHINE_TREE_REPAIR",
                "ROOMLERD_MACHINE_TREE_HELD",
                "ROOMLER_NODE_MACHINE_TREE_HELD",
            ] {
                child.env_remove(name);
            }
            let out = child.envs(envs.iter().copied()).output().unwrap();
            let said = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            if !out.status.success() {
                return Err(format!("{envs:?}: {said}"));
            }
            if !said.contains(CHECKED) {
                return Err(format!("{envs:?}: the child did not run the case: {said}"));
            }
            Ok(())
        }

        /// The names a folder holds, sorted.
        fn names_in(folder: &Path) -> Vec<String> {
            let mut held: Vec<String> = std::fs::read_dir(folder)
                .unwrap()
                .flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            held.sort();
            held
        }

        /// FR-145 P3b-3 — Setup where an account that is not an administrator
        /// (Guests) owns the machine folder, holds an entry of its own on it
        /// and made a folder in it: once the parent is taken and sealed, and
        /// before the enroll spends the token, Setup takes the machine folder
        /// for Administrators, and no entry on it names that account. It makes
        /// nothing: the folder holds what it held, and what that account made
        /// in it keeps its owner.
        #[test]
        fn setup_takes_a_machine_folder_another_account_owns_before_the_token() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_take_before_the_token(Path::new(&root));
            }
            if !elevated_or_skip("Setup's take of the machine folder before the token") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let folder = stand_in(root.path()).join("roomler").join("roomler");
            let staging = folder.join("staging");
            std::fs::create_dir(&staging).unwrap();
            assert!(icacls(
                &folder,
                &["/grant", &format!("*{GUESTS}:(OI)(CI)F")]
            ));
            for dir in [&folder, &staging] {
                assert!(icacls(dir, &["/setowner", &format!("*{GUESTS}")]));
            }
            let staging_owner = owner(&sddl(&staging));
            run_the_child(TAKEN_BEFORE_TEST, root.path());
            let taken = sddl(&folder);
            println!("SDDL P3b2-R8-2a {taken}");
            assert_eq!(owner(&taken), "BA", "{taken}");
            assert!(!names(&taken, GUESTS), "no entry names Guests: {taken}");
            assert_eq!(names_in(&folder), ["staging"], "nothing is made");
            assert_eq!(
                owner(&sddl(&staging)),
                staging_owner,
                "what that account made keeps its owner"
            );
        }

        /// [`TAKEN_BEFORE_TEST`]'s child, on the stand-in under `root`:
        /// Setup's read and the parent's seal, as Setup runs them before the
        /// enroll, go on with nothing to say.
        fn the_take_before_the_token(root: &Path) {
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            match prepare(&config_path).and_then(|_| seal_parent(&config_path)) {
                Ok(warnings) => assert!(warnings.is_empty(), "{warnings:?}"),
                Err(failure) => panic!("Setup stopped: {}", failure.message),
            }
            println!("{CHECKED}");
        }

        /// FR-145 P3b-3 — Setup where an account that is not an administrator
        /// (Guests) owns the machine folder, and no take of it runs before the
        /// token: its DACL lets Administrators read it and nothing more, and
        /// this process does not hold the right to restore files (the child
        /// removes it, as a policy that takes it from Administrators does), so
        /// it may not change the folder's owner (`untakeable`), or
        /// `ROOMLERD_MACHINE_TREE_REPAIR=0` turns the take off (`repair-off`).
        /// The save after the enroll would refuse such a folder, so Setup
        /// stops before the enroll spends the token, saying that the folder
        /// could not be taken for Administrators, or which variable turned the
        /// take off. The folder keeps its owner and DACL, and nothing is made
        /// in it.
        #[test]
        fn a_machine_folder_another_account_still_owns_stops_setup_before_the_token() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_folder_not_taken(Path::new(&root));
            }
            if !elevated_or_skip("Setup beside a machine folder it does not take") {
                return;
            }
            for case in ["repair-off", "untakeable"] {
                let root = tempfile::tempdir().unwrap();
                let folder = stand_in(root.path()).join("roomler").join("roomler");
                assert!(icacls(&folder, &["/setowner", &format!("*{GUESTS}")]));
                // Protected, so that the parent's seal hands it nothing.
                let administrators = match case {
                    "untakeable" => "0x1200a9",
                    _ => "FA",
                };
                set_dacl(
                    &folder,
                    &format!("D:P(A;OICI;FA;;;BG)(A;OICI;{administrators};;;BA)(A;OICI;FA;;;SY)"),
                );
                let found = sddl(&folder);
                let mut envs = vec![(CASE, case)];
                if case == "repair-off" {
                    envs.push(("ROOMLERD_MACHINE_TREE_REPAIR", "0"));
                }
                run_the_child_with(NOT_TAKEN_TEST, root.path(), &envs);
                assert_eq!(
                    sddl(&folder),
                    found,
                    "{case}: the folder keeps its owner and DACL"
                );
                assert!(
                    names_in(&folder).is_empty(),
                    "{case}: nothing is made in it"
                );
            }
        }

        /// [`NOT_TAKEN_TEST`]'s child, on the stand-in under `root`: Setup's
        /// read and the parent's seal, as Setup runs them before the enroll.
        fn the_folder_not_taken(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let folder = config_path.parent().unwrap().to_path_buf();
            let why = match std::env::var(CASE).as_deref() {
                Ok("untakeable") => {
                    remove_the_restore_privilege();
                    "it could not be taken for Administrators"
                }
                Ok("repair-off") => {
                    "ROOMLERD_MACHINE_TREE_REPAIR=0 turns off its take for Administrators"
                }
                other => panic!("no such case: {other:?}"),
            };
            let said = match prepare(&config_path).and_then(|_| seal_parent(&config_path)) {
                Ok(warnings) => panic!("Setup would go on to spend the token: {warnings:?}"),
                Err(failure) => failure.message,
            };
            assert!(said.contains(NOTHING_SPENT), "{said}");
            assert!(
                said.contains(&format!(
                    "{} is owned by another account ({GUESTS}), and {why}",
                    folder.display()
                )),
                "it says whose the folder is, and why it was not taken: {said}"
            );
            // FR-145 P3b-3 — an elevated prompt's command is refused there, or
            // can do no more than the take did.
            assert!(
                !said.contains("takeown") && !said.contains("icacls"),
                "and it names no command: {said}"
            );
            println!("{CHECKED}");
        }

        /// FR-145 P3b-3 — Setup where an account that is not an administrator
        /// (Guests) owns the parent, `%ProgramData%\roomler`, and its protected
        /// DACL keeps Administrators from changing its owner and permissions:
        /// it lets them and SYSTEM read it and nothing more (`read`), or names
        /// neither (`none`), and no machine folder is there. An elevated Setup
        /// may take such a folder: before the enroll spends the token,
        /// Administrators own it, no entry on it names Guests, and Setup goes
        /// on. No machine folder is made. Each case runs in a child that holds
        /// the rights that override a DACL disabled, as a prompt from the Start
        /// menu and the service do ([`disable_the_override_privileges`]).
        #[test]
        fn setup_takes_a_parent_that_keeps_administrators_out_before_the_token() {
            if let Some(root) = std::env::var_os(ROOT) {
                disable_the_override_privileges();
                return the_take_before_the_token(Path::new(&root));
            }
            if !elevated_or_skip("Setup's take of a parent that keeps Administrators out") {
                return;
            }
            let mut failed = Vec::new();
            for case in ["read", "none"] {
                let root = tempfile::tempdir().unwrap();
                let parent = stand_in(root.path()).join("roomler");
                std::fs::remove_dir(parent.join("roomler")).unwrap();
                keep_administrators_out(&parent, case);
                if let Err(said) =
                    the_child_said(PARENT_KEPT_OUT_TEST, root.path(), &[(CASE, case)])
                {
                    failed.push(format!("{case}: {said}"));
                    continue;
                }
                let taken = sddl(&parent);
                println!("SDDL P3b3-T75-{case} {taken}");
                if !same_account(&owner(&taken), "BA") || names(&taken, GUESTS) {
                    failed.push(format!(
                        "{case}: Administrators own it, and no entry names Guests: {taken}"
                    ));
                }
                if std::fs::symlink_metadata(parent.join("roomler")).is_ok() {
                    failed.push(format!("{case}: no machine folder is made"));
                }
            }
            assert!(failed.is_empty(), "{}", failed.join("\n\n"));
        }

        /// FR-145 P3b-3 — the same at an existing machine folder, below a
        /// parent Administrators own: Guests own the folder, and its
        /// protected DACL lets Administrators and SYSTEM read it and nothing
        /// more (`read`), or names neither (`none`). Before the enroll spends
        /// the token, Administrators own it, no entry on it names Guests, and
        /// Setup goes on. Nothing is made in it. Each case in a child that
        /// holds the rights that override a DACL disabled, as for the parent.
        #[test]
        fn setup_takes_a_machine_folder_that_keeps_administrators_out_before_the_token() {
            if let Some(root) = std::env::var_os(ROOT) {
                disable_the_override_privileges();
                return the_take_before_the_token(Path::new(&root));
            }
            if !elevated_or_skip("Setup's take of a machine folder that keeps Administrators out") {
                return;
            }
            let mut failed = Vec::new();
            for case in ["read", "none"] {
                let root = tempfile::tempdir().unwrap();
                let folder = stand_in(root.path()).join("roomler").join("roomler");
                keep_administrators_out(&folder, case);
                if let Err(said) =
                    the_child_said(FOLDER_KEPT_OUT_TEST, root.path(), &[(CASE, case)])
                {
                    failed.push(format!("{case}: {said}"));
                    continue;
                }
                let taken = sddl(&folder);
                println!("SDDL P3b3-T76-{case} {taken}");
                if !same_account(&owner(&taken), "BA") || names(&taken, GUESTS) {
                    failed.push(format!(
                        "{case}: Administrators own it, and no entry names Guests: {taken}"
                    ));
                }
                if !names_in(&folder).is_empty() {
                    failed.push(format!("{case}: nothing is made in it"));
                }
            }
            assert!(failed.is_empty(), "{}", failed.join("\n\n"));
        }

        /// Give `dir` to Guests, with a protected DACL that keeps
        /// Administrators from changing its owner and permissions: full
        /// control for Guests, and for Administrators and SYSTEM read only
        /// (`read`) or no entry at all (`none`).
        fn keep_administrators_out(dir: &Path, case: &str) {
            assert!(icacls(dir, &["/setowner", &format!("*{GUESTS}")]));
            set_dacl(
                dir,
                match case {
                    "read" => "D:P(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;BA)(A;OICI;0x1200a9;;;SY)",
                    "none" => "D:P(A;OICI;FA;;;BG)",
                    other => panic!("no such case: {other}"),
                },
            );
        }

        /// FR-145 P3b-3 — this process's token as a prompt from the Start menu
        /// and the service hold it: the rights to back up and restore files and
        /// to take ownership held but disabled. A shell may start this process
        /// with the first two enabled, and an open with backup intent then
        /// passes on the process's own rights: here Setup's take has only what
        /// it turns on for its own thread, and its second open reads the
        /// entry's attributes through the folder above's list right, as in
        /// production. Disabled, not removed, so that the take may turn the
        /// right to restore on. Only in a child process that runs one case.
        fn disable_the_override_privileges() {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
            use windows_sys::Win32::Security::{
                AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_BACKUP_NAME,
                SE_RESTORE_NAME, SE_TAKE_OWNERSHIP_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
                TOKEN_QUERY,
            };
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: this process's pseudo-handle; `token` is written on
            // success and closed below.
            let opened = unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut token,
                )
            };
            assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
            for name in [SE_BACKUP_NAME, SE_RESTORE_NAME, SE_TAKE_OWNERSHIP_NAME] {
                let mut luid = LUID {
                    LowPart: 0,
                    HighPart: 0,
                };
                // SAFETY: a NUL-terminated name, and a LUID to write.
                let found = unsafe { LookupPrivilegeValueW(std::ptr::null(), name, &mut luid) };
                assert_ne!(found, 0, "{}", std::io::Error::last_os_error());
                // Attributes 0: disabled, still held.
                let state = TOKEN_PRIVILEGES {
                    PrivilegeCount: 1,
                    Privileges: [LUID_AND_ATTRIBUTES {
                        Luid: luid,
                        Attributes: 0,
                    }],
                };
                // SAFETY: a token opened for TOKEN_ADJUST_PRIVILEGES, one
                // entry, and no previous state asked for.
                let adjusted = unsafe {
                    AdjustTokenPrivileges(
                        token,
                        0,
                        &state,
                        0,
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                // Read before CloseHandle, which may set it again.
                let said = std::io::Error::last_os_error();
                // ERROR_NOT_ALL_ASSIGNED: the token does not hold it, as an
                // elevated token does.
                assert!(
                    adjusted != 0 && said.raw_os_error() != Some(1300),
                    "disabling a right an elevated token holds: {said}"
                );
            }
            // SAFETY: the handle OpenProcessToken gave, closed once.
            unsafe { CloseHandle(token) };
        }

        /// FR-145 P3b-3 — this process's token without the right to restore
        /// files, as on a computer whose policy takes "Restore files and
        /// directories" from Administrators: Setup's take may then not open
        /// an entry whose DACL keeps Administrators out. Removed, not
        /// disabled, so that no thread may turn it on again. Only in a child
        /// process that runs one case.
        fn remove_the_restore_privilege() {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LUID};
            use windows_sys::Win32::Security::{
                AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW,
                SE_PRIVILEGE_REMOVED, SE_RESTORE_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
                TOKEN_QUERY,
            };
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: this process's pseudo-handle; `token` is written on
            // success and closed below.
            let opened = unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                    &mut token,
                )
            };
            assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            // SAFETY: a NUL-terminated name, and a LUID to write.
            let found =
                unsafe { LookupPrivilegeValueW(std::ptr::null(), SE_RESTORE_NAME, &mut luid) };
            assert_ne!(found, 0, "{}", std::io::Error::last_os_error());
            let state = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_REMOVED,
                }],
            };
            // SAFETY: a token opened for TOKEN_ADJUST_PRIVILEGES, one entry,
            // and no previous state asked for.
            let adjusted = unsafe {
                AdjustTokenPrivileges(
                    token,
                    0,
                    &state,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            // Read before CloseHandle, which may set it again.
            let said = std::io::Error::last_os_error();
            // SAFETY: the handle OpenProcessToken gave, closed once.
            unsafe { CloseHandle(token) };
            // ERROR_NOT_ALL_ASSIGNED: the token held no such privilege.
            assert!(
                adjusted != 0 && said.raw_os_error() != Some(1300),
                "removing SeRestorePrivilege: {said}"
            );
        }

        /// FR-145 P3b-3 — Setup's look before the token at the parent,
        /// `%ProgramData%\roomler`, runs whatever the parent's take and seal
        /// answered, and stops the install before the enroll spends the token
        /// wherever the save's own hold would refuse the parent, saying what
        /// it found there and what to do. Each case in a child process, with
        /// `%ProgramData%` a stand-in:
        ///
        /// - `swapped`: a plain folder at Setup's read, and a junction at the
        ///   parent's take: a link;
        /// - `denied-link`: a junction this process may not open as itself:
        ///   the folder above lists it as a link;
        /// - `untaken`: a folder another account owns whose DACL lets
        ///   Administrators read it and nothing more, in a child that does not
        ///   hold the right to restore files (removed, as a policy that takes
        ///   it from Administrators does), so its take fails: it is still that
        ///   account's;
        /// - `file`: a file at the parent's name;
        /// - `short-name`: a folder whose short name is the parent's name, so
        ///   that the name ends elsewhere.
        ///
        /// With `ROOMLERD_MACHINE_TREE_HELD=0` (`held-off`, a file at the
        /// parent's name) the look does nothing, and Setup goes on with the
        /// take's warning, as before the look. Nothing is made where a junction
        /// leads.
        #[test]
        fn the_look_stops_setup_before_the_token_at_a_parent_its_save_would_refuse() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_look_at_the_parent(Path::new(&root));
            }
            if !elevated_or_skip("Setup's look at the parent before the token") {
                return;
            }
            let mut failed = Vec::new();
            for case in [
                "swapped",
                "denied-link",
                "untaken",
                "file",
                "short-name",
                "held-off",
            ] {
                let root = tempfile::tempdir().unwrap();
                let program_data = stand_in(root.path());
                let parent = program_data.join("roomler");
                let elsewhere = root.path().join("elsewhere");
                std::fs::create_dir(&elsewhere).unwrap();
                let guests = format!("*{GUESTS}");
                match case {
                    "swapped" => assert!(icacls(&parent, &["/setowner", &guests])),
                    "denied-link" => {
                        std::fs::remove_dir_all(&parent).unwrap();
                        junction(&parent, &elsewhere);
                        assert!(icacls(&parent, &["/deny", "*S-1-5-32-544:(F)", "/L"]));
                    }
                    "untaken" => {
                        // No machine folder: an absent one is no stop.
                        std::fs::remove_dir(parent.join("roomler")).unwrap();
                        assert!(icacls(&parent, &["/setowner", &guests]));
                        set_dacl(
                            &parent,
                            "D:P(A;OICI;FA;;;BG)(A;OICI;0x1200a9;;;BA)(A;OICI;FA;;;SY)",
                        );
                    }
                    "file" | "held-off" => {
                        std::fs::remove_dir_all(&parent).unwrap();
                        std::fs::write(&parent, b"x").unwrap();
                    }
                    _ => {
                        std::fs::remove_dir_all(&parent).unwrap();
                        let long = program_data.join("roomler-long");
                        std::fs::create_dir(&long).unwrap();
                        if !short_name(&long, "ROOMLER") {
                            eprintln!(
                                "SKIPPED the short-name case of {LOOK_TEST}: this volume gives no \
                                 short names, so it proved nothing here"
                            );
                            continue;
                        }
                    }
                }
                let mut envs = vec![(CASE, case)];
                if case == "held-off" {
                    envs.push(("ROOMLERD_MACHINE_TREE_HELD", "0"));
                }
                let said = the_child_said(LOOK_TEST, root.path(), &envs);
                if case == "denied-link" {
                    assert!(icacls(&parent, &["/remove:d", "*S-1-5-32-544", "/L"]));
                }
                if let Err(said) = said {
                    failed.push(format!("{case}: {said}"));
                }
                assert!(
                    names_in(&elsewhere).is_empty(),
                    "{case}: nothing is made where a junction leads"
                );
            }
            assert!(failed.is_empty(), "{}", failed.join("\n\n"));
        }

        /// [`LOOK_TEST`]'s child, on the stand-in under `root`: Setup's read
        /// where it goes on (`swapped`, `untaken`), and the parent's seal, as
        /// Setup runs them before the enroll.
        fn the_look_at_the_parent(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let program_data = root.join("ProgramData");
            let parent = program_data.join("roomler");
            let case = std::env::var(CASE).unwrap();
            if case == "untaken" {
                remove_the_restore_privilege();
            }
            if matches!(case.as_str(), "swapped" | "untaken")
                && let Err(failure) = prepare(&config_path)
            {
                panic!("Setup's read stopped: {}", failure.message);
            }
            if case == "swapped" {
                std::fs::rename(&parent, program_data.join("roomler-was")).unwrap();
                junction(&parent, &root.join("elsewhere"));
            }
            let said = match (case.as_str(), seal_parent(&config_path)) {
                ("held-off", Ok(warnings)) => {
                    assert!(
                        warnings
                            .iter()
                            .any(|w| w.contains(&parent.display().to_string())),
                        "the take's warning names the parent: {warnings:?}"
                    );
                    println!("{CHECKED}");
                    return;
                }
                (_, Ok(warnings)) => {
                    panic!("Setup would go on to spend the token: {warnings:?}")
                }
                (_, Err(failure)) => failure.message,
            };
            let parent = parent.display();
            let what = match case.as_str() {
                "swapped" | "denied-link" => format!("{parent} is a link"),
                "untaken" => format!(
                    "{parent} is owned by another account ({GUESTS}), and it could not be taken \
                     for Administrators"
                ),
                "file" => format!("{parent} is not a folder"),
                "short-name" => format!("{parent} ends elsewhere"),
                other => panic!("no such case: {other}"),
            };
            assert!(
                said.contains(&what),
                "it says what is at the parent: {said}"
            );
            assert!(said.contains(NOTHING_SPENT), "{said}");
            // FR-145 P3b-3 — no command an elevated prompt would run there.
            assert!(
                !said.contains("takeown") && !said.contains("icacls"),
                "it names no command: {said}"
            );
            println!("{CHECKED}");
        }

        /// FR-145 P3b-3 — Setup where `%ProgramData%` itself, the folder the
        /// save's walk starts from, is not one it writes through: a junction
        /// to a tree (`link`), a file (`file`), or a name reached through a
        /// junction above it, so that it ends elsewhere (`elsewhere`). The
        /// look stops Setup before the token, saying what was found there and
        /// that the machine-global install does not write through it, and
        /// never that anything be moved. Setup's read stops there first: its
        /// probe holds the machine folder from the same base. Nothing is made
        /// or changed in the tree behind the junctions, and the file keeps
        /// what it holds.
        #[test]
        fn a_program_data_that_is_a_link_no_folder_or_ends_elsewhere_stops_setup_before_the_token()
        {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_base_that_stops(Path::new(&root));
            }
            if !elevated_or_skip("Setup where %ProgramData% is not a folder it writes through") {
                return;
            }
            let mut failed = Vec::new();
            for case in ["link", "file", "elsewhere"] {
                let root = tempfile::tempdir().unwrap();
                // The tree a walk through either junction would find.
                let real = root.path().join("real");
                std::fs::create_dir(&real).unwrap();
                let program_data = stand_in(&real);
                match case {
                    "link" => junction(&root.path().join("ProgramData"), &program_data),
                    "file" => std::fs::write(root.path().join("ProgramData"), b"x").unwrap(),
                    _ => junction(&root.path().join("above"), &real),
                }
                let entries = [
                    program_data.join("roomler"),
                    program_data.join("roomler").join("roomler"),
                ];
                let found: Vec<String> = entries.iter().map(|entry| sddl(entry)).collect();
                if let Err(said) = the_child_said(BASE_TEST, root.path(), &[(CASE, case)]) {
                    failed.push(format!("{case}: {said}"));
                }
                let now: Vec<String> = entries.iter().map(|entry| sddl(entry)).collect();
                assert_eq!(
                    now, found,
                    "{case}: the tree behind it keeps its owners and DACLs"
                );
                assert!(
                    names_in(&entries[1]).is_empty(),
                    "{case}: nothing is made in the machine folder behind it"
                );
                if case == "file" {
                    assert_eq!(
                        std::fs::read(root.path().join("ProgramData")).unwrap(),
                        b"x",
                        "the file keeps what it holds"
                    );
                }
            }
            assert!(failed.is_empty(), "{}", failed.join("\n\n"));
        }

        /// [`BASE_TEST`]'s child, on the stand-in under `root`: Setup's read,
        /// then the parent's seal and the look, as Setup runs them before the
        /// enroll, each asked on its own.
        fn the_base_that_stops(root: &Path) {
            use crate::orchestrator_agent::NOTHING_SPENT;
            let case = std::env::var(CASE).unwrap();
            let program_data = if case == "elsewhere" {
                root.join("above").join("ProgramData")
            } else {
                root.join("ProgramData")
            };
            roomler_node_core::appdirs::test_fixture::program_data_is(program_data.clone());
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            let base = program_data.display();
            let what = match case.as_str() {
                "link" => format!("{base} is a link"),
                "file" => format!("{base} is not a folder"),
                "elsewhere" => format!("{base} ends elsewhere"),
                other => panic!("no such case: {other}"),
            };
            match prepare(&config_path) {
                Ok(_) => panic!("Setup's read would go on"),
                Err(failure) => assert!(
                    failure.message.contains(&what) && failure.message.contains(NOTHING_SPENT),
                    "the read stops, saying what is there: {}",
                    failure.message
                ),
            }
            let said = match seal_parent(&config_path) {
                Ok(warnings) => panic!("Setup would go on to spend the token: {warnings:?}"),
                Err(failure) => failure.message,
            };
            assert!(said.contains(&what), "it says what is there: {said}");
            assert!(
                said.contains("the machine-global install does not write through it"),
                "{said}"
            );
            assert!(!said.contains("move it"), "nothing is to be moved: {said}");
            assert!(said.contains(NOTHING_SPENT), "{said}");
            println!("{CHECKED}");
        }

        /// FR-145 P3b — Setup's seal of the parent on a fresh host, where
        /// neither `%ProgramData%\roomler` nor the machine folder is there:
        /// the parent is made and sealed, as it always has been, and the
        /// machine folder is still not there. What the seal checks before the
        /// token makes nothing; the write after the enroll makes the folder.
        #[test]
        fn the_parents_seal_leaves_a_missing_machine_folder_missing() {
            if let Some(root) = std::env::var_os(ROOT) {
                return the_seal_that_makes_no_folder(Path::new(&root));
            }
            if !elevated_or_skip("the parent's seal where no machine folder is") {
                return;
            }
            let root = tempfile::tempdir().unwrap();
            let parent = stand_in(root.path()).join("roomler");
            std::fs::remove_dir(parent.join("roomler")).unwrap();
            std::fs::remove_dir(&parent).unwrap();
            run_the_child(NO_FOLDER_TEST, root.path());
            assert!(parent.is_dir(), "the parent is made");
            assert!(
                std::fs::symlink_metadata(parent.join("roomler")).is_err(),
                "no machine folder is made"
            );
        }

        /// [`NO_FOLDER_TEST`]'s child, on the stand-in under `root`.
        fn the_seal_that_makes_no_folder(root: &Path) {
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(config_path.starts_with(root), "{}", config_path.display());
            match seal_parent(&config_path) {
                Ok(warnings) => assert!(warnings.is_empty(), "{warnings:?}"),
                Err(failure) => panic!("the parent's seal stopped: {}", failure.message),
            }
            let folder = config_path.parent().unwrap();
            assert!(
                std::fs::symlink_metadata(folder).is_err(),
                "{} is not made",
                folder.display()
            );
            println!("{CHECKED}");
        }

        /// `%ProgramData%`'s stand-in under `root`, with the parent and the
        /// machine folder made below it, inheriting.
        fn stand_in(root: &Path) -> PathBuf {
            let program_data = root.join("ProgramData");
            std::fs::create_dir(&program_data).unwrap();
            set_dacl(&program_data, PROGRAM_DATA);
            std::fs::create_dir_all(program_data.join("roomler").join("roomler")).unwrap();
            program_data
        }

        /// Run `test` in a child process that takes the stand-in under `root` for
        /// the machine's `ProgramData` ([`the_wizard_and_its_step`]).
        fn run_the_child(test: &str, root: &Path) {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test, "--exact", "--nocapture", "--test-threads=1"])
                .env(ROOT, root)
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

        fn the_wizard_and_its_step(root: &Path) {
            // The stand-in `stand_in` made, before anything names the machine
            // tree.
            roomler_node_core::appdirs::test_fixture::program_data_is(root.join("ProgramData"));
            let config_path = roomlerd::config::machine_global_config_path();
            assert!(
                config_path.starts_with(root),
                "the machine config here is the stand-in's, never this computer's: {}",
                config_path.display()
            );
            let tree = MachineTree::here();
            let name =
                wizard_shared::step_channel::pipe_name(&crate::package_step::new_stage_name());
            let wizard_path = config_path.clone();
            let (written, served) = as_limited(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let listener =
                        wizard_shared::step_channel::Listener::create(&name).expect("the channel");
                    let step = {
                        let path = wizard_path.clone();
                        std::thread::spawn(move || the_step(&name, &path))
                    };
                    let (code, link) = accept_install(listener, std::process::id())
                        .await
                        .expect("the step's first word");
                    assert_eq!(code, 0);
                    let mut writer =
                        ConfigWriter::new(Some(link), &wizard_path, true, false).expect("a writer");
                    let prepared = writer.prepare().await.expect("prepared");
                    assert!(!prepared.had_config, "{prepared:?}");
                    let written = writer
                        .write(issued(), &advanced(), WindowsInstallFlavour::PerMachine)
                        .await
                        .expect("written");
                    drop(writer);
                    // Joined off the runtime's thread: the channel closes only
                    // once the runtime has seen its last read cancelled.
                    let served = tokio::task::spawn_blocking(move || step.join().unwrap())
                        .await
                        .unwrap();
                    (written, served)
                })
            });
            assert_eq!(written.agent_id, issued().agent_id);
            let config = sddl(&tree.config());
            assert_eq!(
                owner(&config),
                "BA",
                "the machine config belongs to Administrators: {config}"
            );
            assert!(
                sealed(&config, false),
                "SYSTEM and Administrators alone: {config}"
            );
            assert!(!names(&config, USERS), "{config}");
            let folder = sddl(tree.folder());
            assert_eq!(owner(&folder), "BA", "{folder}");
            assert!(
                sealed(&folder, true),
                "the machine folder is sealed: {folder}"
            );
            assert_eq!(machine_tree::check(&tree), Ok(()), "the service takes it");
            assert_eq!(served, Served::Written, "the step wrote it");
            let cfg = roomlerd::config::load(&config_path).unwrap();
            assert_eq!(cfg.agent_id, issued().agent_id);
            assert_eq!(cfg.lock_on_end, LockOnEnd::Auto);
            println!("{CHECKED}");
        }

        /// The step's side, with this process's own token: what `hand_over`
        /// does after the installer, for the config at `path`.
        fn the_step(name: &str, path: &Path) -> Served {
            let pipe = wizard_shared::step_channel::connect(name).expect("the step connects");
            let mut writer = pipe.try_clone().unwrap();
            let mut reader = std::io::BufReader::new(pipe);
            send(&mut writer, &Answer::Msi { code: 0 }).unwrap();
            serve(&mut reader, &mut writer, path, &Mutex::new(()))
        }

        /// Run `f` on a new thread with a limited copy of this process's
        /// token: Administrators deny-only, Medium integrity.
        fn as_limited<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
            use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
            use windows_sys::Win32::Security::Authorization::ConvertStringSidToSidW;
            use windows_sys::Win32::Security::{
                CreateRestrictedToken, DISABLE_MAX_PRIVILEGE, GetLengthSid,
                ImpersonateLoggedOnUser, PSID, RevertToSelf, SID_AND_ATTRIBUTES,
                SetTokenInformation, TOKEN_ADJUST_DEFAULT, TOKEN_ASSIGN_PRIMARY, TOKEN_DUPLICATE,
                TOKEN_MANDATORY_LABEL, TOKEN_QUERY, TokenIntegrityLevel,
            };
            use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
            /// `SE_GROUP_INTEGRITY`.
            const INTEGRITY: u32 = 0x20;

            fn sid(text: &str) -> PSID {
                let wide: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
                let mut sid: PSID = std::ptr::null_mut();
                // SAFETY: a NUL-terminated string; `sid` is LocalAlloc'd,
                // freed by the caller.
                let ok = unsafe { ConvertStringSidToSidW(wide.as_ptr(), &mut sid) };
                assert_ne!(ok, 0, "{text}: {}", std::io::Error::last_os_error());
                sid
            }

            let mut token: HANDLE = std::ptr::null_mut();
            // SAFETY: this process's pseudo-handle; `token` is written on
            // success and closed below.
            let opened = unsafe {
                OpenProcessToken(
                    GetCurrentProcess(),
                    TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT,
                    &mut token,
                )
            };
            assert_ne!(opened, 0, "{}", std::io::Error::last_os_error());
            let admins = sid("S-1-5-32-544");
            let medium = sid("S-1-16-8192");
            let deny_only = [SID_AND_ATTRIBUTES {
                Sid: admins,
                Attributes: 0,
            }];
            let mut limited: HANDLE = std::ptr::null_mut();
            // SAFETY: a token opened for TOKEN_DUPLICATE; one SID to make
            // deny-only, DISABLE_MAX_PRIVILEGE, nothing named to delete
            // and no restricting SIDs.
            let made = unsafe {
                CreateRestrictedToken(
                    token,
                    DISABLE_MAX_PRIVILEGE,
                    1,
                    deny_only.as_ptr(),
                    0,
                    std::ptr::null(),
                    0,
                    std::ptr::null(),
                    &mut limited,
                )
            };
            assert_ne!(made, 0, "{}", std::io::Error::last_os_error());
            let label = TOKEN_MANDATORY_LABEL {
                Label: SID_AND_ATTRIBUTES {
                    Sid: medium,
                    Attributes: INTEGRITY,
                },
            };
            // SAFETY: the new token, and a label whose SID lives until after
            // the call.
            let labelled = unsafe {
                SetTokenInformation(
                    limited,
                    TokenIntegrityLevel,
                    (&raw const label).cast(),
                    std::mem::size_of::<TOKEN_MANDATORY_LABEL>() as u32 + GetLengthSid(medium),
                )
            };
            assert_ne!(labelled, 0, "{}", std::io::Error::last_os_error());
            // SAFETY: both SIDs were LocalAlloc'd above, and the token opened.
            unsafe {
                LocalFree(admins as _);
                LocalFree(medium as _);
                CloseHandle(token);
            }
            let limited = limited as usize;
            let joined = std::thread::spawn(move || {
                let limited = limited as HANDLE;
                // SAFETY: a token this process made; the thread reverts and
                // closes it below.
                let on = unsafe { ImpersonateLoggedOnUser(limited) };
                assert_ne!(on, 0, "{}", std::io::Error::last_os_error());
                let out = f();
                // SAFETY: this thread's own token, and the handle.
                unsafe {
                    RevertToSelf();
                    CloseHandle(limited);
                }
                out
            })
            .join();
            match joined {
                Ok(out) => out,
                Err(panic) => std::panic::resume_unwind(panic),
            }
        }
    }
}
