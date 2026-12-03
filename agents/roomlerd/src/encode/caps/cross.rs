// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17 — the `gpu-cross` phase: the parent's run of its child, and the
//! child's entry point.
//!
//! The parent runs the child as every phase's child is run
//! ([`child::run_command`]): the same binary as `caps-probe`, under this
//! process's token, with the bounds, the job tie and the kill. A fault or a
//! hang in the child's driver calls ends the child and costs the `gpu-cross`
//! forms ([`verdict::fold`]), never this process. Unlike a first probe's, a
//! stuck child takes nothing from Media Foundation at its hang: it runs beside
//! a live session, and `stuck_reaches_the_daemon` is a first probe's rule. The
//! process-wide count of stuck children still counts it: no child starts while
//! one is stuck, and a #3280 ladder that is climbing reads it as any stuck
//! child, so once no session is live it holds Media Foundation back.

use super::child::{self, Bounds, Ending, Try};
use crate::encode::gpu_cross::{self as verdict, ChildRun, Ended, Out, Source};
use serde::{Deserialize, Serialize};

/// What the diagnostic subcommand gives its one child, and no other spawn
/// does: the daemon's trigger runs every child with the default.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Knobs {
    /// A stand-in texture instead of a duplicated frame.
    pub(crate) source: Option<Source>,
    /// The step to abort at: the planted fault.
    pub(crate) fault: Option<String>,
}

/// The child's inputs, handed to it as ONE variable ([`verdict::INPUT_ENV`]):
/// a JSON object its parent builds from the cells and the [`Knobs`]
/// ([`extra`]), and the child parses once ([`child_main`]).
#[derive(Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Input {
    /// The NVENC cells whose `cross_adapter` form the child proves.
    #[serde(default)]
    cells: Vec<String>,
    /// [`Knobs::source`]: absent, a duplicated frame.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    source: Option<Source>,
    /// [`Knobs::fault`]: absent, no fault.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fault: Option<String>,
}

impl Input {
    /// What the child reads. Unset or unreadable, it is no cell, a duplicated
    /// frame and no fault.
    fn parse(text: Option<&str>) -> Self {
        text.and_then(|text| serde_json::from_str(text).ok())
            .unwrap_or_default()
    }
}

/// Run one `gpu-cross` child for the NVENC `cells`, and say how it ended.
/// `stop` is read on every 50 ms poll of the child: true (its session ended)
/// kills it.
pub(crate) fn run(cells: &[String], knobs: &Knobs, stop: &dyn Fn() -> bool) -> ChildRun {
    let source = knobs.source.unwrap_or(Source::Duplicate);
    let not_spawned = |why: String| ChildRun {
        ended: Ended::NotSpawned(why),
        stdout: String::new(),
        last_step: None,
        elapsed_ms: 0,
        source,
    };
    if stop() {
        return from_run(Some(stopped()), source);
    }
    // #3280 — a second child would only pile onto the same stuck driver.
    if child::stuck_children() > 0 {
        return not_spawned("a probe child is still stuck in a driver".into());
    }
    let exe = match std::env::current_exe() {
        Ok(exe) => exe,
        Err(e) => return not_spawned(format!("cannot resolve our own path: {e}")),
    };
    let command = child::child_command(exe, &crate::encode::cells::learned(), &extra(cells, knobs));
    #[cfg(test)]
    child::SPAWNS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    from_run(
        child::run_command(&try_for(stop), command, Some(verdict::PHASE)),
        source,
    )
}

/// The child's environment on top of the probe's own: the phase, and its
/// [`Input`] as one variable: the cells, and the diagnostic's knobs when it
/// set them.
fn extra(cells: &[String], knobs: &Knobs) -> Vec<(&'static str, String)> {
    let input = Input {
        cells: cells.to_vec(),
        source: knobs.source,
        fault: knobs.fault.clone(),
    };
    vec![
        (child::PHASE_ENV, verdict::PHASE.to_string()),
        // Strings and a unit enum: serialising them cannot fail.
        (
            verdict::INPUT_ENV,
            serde_json::to_string(&input).unwrap_or_default(),
        ),
    ]
}

/// The bounds a first probe's child gets. The session never waits for this
/// one, and it is not a first probe, so a stuck child takes nothing from Media
/// Foundation at its hang. Through a #3280 ladder that is climbing it can, once
/// no session is live (the module doc).
fn try_for(stop: &dyn Fn() -> bool) -> Try<'_> {
    Try {
        bounds: Bounds::FIRST,
        denied: Vec::new(),
        stop,
        first: false,
    }
}

fn stopped() -> child::Run {
    child::Run {
        ending: Ending::Stopped { gone: true },
        stdout: String::new(),
        cut_off: false,
        elapsed: std::time::Duration::ZERO,
    }
}

/// How a child ended, in the fold's words. A child told to stop because its
/// session ended is `Stopped` whether or not it died: nothing is cached for a
/// session that ended first. One that would not die still counts as stuck.
pub(super) fn from_run(run: Option<child::Run>, source: Source) -> ChildRun {
    let Some(run) = run else {
        return ChildRun {
            ended: Ended::NotSpawned("the spawn failed".into()),
            stdout: String::new(),
            last_step: None,
            elapsed_ms: 0,
            source,
        };
    };
    let ended = match &run.ending {
        Ending::Clean if run.cut_off => Ended::OutOfTime,
        Ending::Clean => Ended::Clean,
        Ending::Died {
            status,
            fault: true,
        } => Ended::Fault(status.clone()),
        Ending::Died {
            status,
            fault: false,
        } => Ended::Killed(status.clone()),
        Ending::Hung { .. } => Ended::OutOfTime,
        Ending::Stopped { .. } => Ended::Stopped,
    };
    ChildRun {
        ended,
        last_step: child::last_progress(&run.stdout),
        elapsed_ms: u64::try_from(run.elapsed.as_millis()).unwrap_or(u64::MAX),
        stdout: run.stdout,
        source,
    }
}

/// The child: everything it says, said as it goes. `caps-probe` exits 0 after.
pub(super) fn child_main() {
    let Input {
        cells,
        source,
        fault,
    } = Input::parse(std::env::var(verdict::INPUT_ENV).ok().as_deref());
    let source = source.unwrap_or(Source::Duplicate);
    let out = out(fault.filter(|s| !s.is_empty()));
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    crate::system_context::gpu_cross::prove(&out, &cells, source);
    #[cfg(not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )))]
    {
        let _ = (cells, source);
        out.line(&verdict::Line::could_not_try(
            "build",
            "this build has no SYSTEM-context D3D12 copies",
        ));
        out.line(&verdict::Line::Done);
    }
}

fn out(fault: Option<String>) -> Out {
    Out {
        emit: child::emit,
        progress: child::PROGRESS,
        no_open: child::NO_OPEN,
        fault,
    }
}

/// The NVENC cells the diagnostic proves when `--cells` names none.
const SMOKE_CELLS: [&str; 3] = ["av1_nvenc", "h264_nvenc", "hevc_nvenc"];

/// `roomlerd gpu-cross-smoke` (FR-135 R17 PR 1): the parent's real path, by
/// hand. It spawns the one child the daemon's trigger would, with the same
/// spawn, bounds, job tie and fold, and prints the key, the child's lines, the
/// fold and the file it would write.
///
/// - `source`: `duplicate` (the default) or `stand-in`, which needs no
///   desktop and proves the pipeline, never a verdict.
/// - `fault`: the planted fault's step (`verdict::STEPS`). This is the only
///   place that sets it.
/// - `cells`: the NVENC cells to carry the frame to, or `none`.
/// - `write`: where to write the verdict file. It is never the daemon's own
///   cache directory: its verdict comes from a session.
pub fn smoke(
    source: &str,
    fault: Option<&str>,
    cells: Option<&str>,
    write: Option<&std::path::Path>,
) -> anyhow::Result<()> {
    let source = Source::from_wire(source)
        .ok_or_else(|| anyhow::anyhow!("--source is `duplicate` or `stand-in`, not `{source}`"))?;
    let cells: Vec<String> = match cells {
        None => SMOKE_CELLS.iter().map(|c| c.to_string()).collect(),
        Some(list) => list
            .split(',')
            .map(str::trim)
            .filter(|c| !c.is_empty() && *c != "none")
            .map(str::to_string)
            .collect(),
    };
    if let Some(step) = fault {
        fault_names_a_step(step, &cells)?;
    }
    if let Some(path) = write {
        refuse_the_agents_own(path)?;
    }
    let key = smoke_key()?;
    println!("key: {}", serde_json::to_string(&key)?);
    let knobs = Knobs {
        source: Some(source),
        fault: fault.map(str::to_string),
    };
    let run = run(&cells, &knobs, &|| false);
    println!("child: {:?} after {} ms", run.ended, run.elapsed_ms);
    for line in run.stdout.lines() {
        println!("  {line}");
    }
    let previous = write.and_then(verdict::load);
    let folded = verdict::fold(
        &run,
        &key,
        &cells,
        crate::encode::caps_cache::now_unix(),
        previous.as_ref(),
    );
    println!("state: {}", folded.state);
    match (&folded.store, write) {
        (None, _) => println!("file: nothing to write"),
        (Some(file), None) => {
            println!(
                "file (not written):\n{}",
                serde_json::to_string_pretty(file)?
            );
        }
        (Some(file), Some(path)) => {
            verdict::store(path, file)?;
            println!(
                "file written to {}:\n{}",
                path.display(),
                serde_json::to_string_pretty(file)?
            );
        }
    }
    Ok(())
}

/// The key the daemon's trigger would read on this host now.
fn smoke_key() -> anyhow::Result<verdict::CrossKey> {
    #[cfg(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    {
        crate::system_context::gpu_cross::key_now()
            .map_err(anyhow::Error::msg)?
            .ok_or_else(|| anyhow::anyhow!("no hardware adapter owns the panel on this host"))
    }
    #[cfg(not(all(
        target_os = "windows",
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )))]
    {
        anyhow::bail!("this build has no SYSTEM-context D3D12 copies")
    }
}

/// A planted fault must name a step the child announces ([`verdict::STEPS`],
/// `encode:<cell>` for one of the run's cells). Any other name never fires,
/// and the run would read as a fault that changed nothing.
fn fault_names_a_step(fault: &str, cells: &[String]) -> anyhow::Result<()> {
    let announced = verdict::STEPS
        .iter()
        .any(|step| match step.strip_suffix("<cell>") {
            Some(prefix) => fault
                .strip_prefix(prefix)
                .is_some_and(|cell| cells.iter().any(|c| c == cell)),
            None => *step == fault,
        });
    if announced {
        return Ok(());
    }
    let mut steps: Vec<String> = verdict::STEPS
        .iter()
        .filter(|step| !step.ends_with("<cell>"))
        .map(|step| step.to_string())
        .collect();
    steps.extend(cells.iter().map(|cell| format!("encode:{cell}")));
    anyhow::bail!(
        "--fault `{fault}` names no step the child announces; one of: {}",
        steps.join(", ")
    )
}

/// The diagnostic never writes where the daemon reads its verdict: the
/// directory of this process's own `gpu-cross.json`, or, on Windows, the
/// service's data root, `roomler` below the machine's `ProgramData` folder,
/// which `appdirs` names from the system, never from a variable (#3702).
fn refuse_the_agents_own(path: &std::path::Path) -> anyhow::Result<()> {
    let dir_of = |p: &std::path::Path| {
        p.parent()
            .and_then(|d| std::fs::canonicalize(d).ok())
            .map(|d| d.to_string_lossy().to_lowercase())
    };
    let target = dir_of(path)
        .ok_or_else(|| anyhow::anyhow!("--write's directory must exist: {}", path.display()))?;
    let own = verdict::path().and_then(|own| dir_of(&own));
    #[cfg(windows)]
    let service = std::fs::canonicalize(crate::appdirs::machine_program_data().join("roomler"))
        .ok()
        .map(|d| d.to_string_lossy().to_lowercase());
    #[cfg(not(windows))]
    let service: Option<String> = None;
    if own.as_deref() == Some(target.as_str())
        || service.is_some_and(|service| target.starts_with(&service))
    {
        anyhow::bail!(
            "--write may not name roomlerd's own directory: its verdict comes from a session, \
             never from this diagnostic"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::gpu_cross::tests::cells;
    // The tests that spawn a child, or fold what one said, are Windows-only.
    #[cfg(windows)]
    use crate::encode::gpu_cross::tests::{key, pair, proven};
    #[cfg(windows)]
    use crate::encode::gpu_cross::{Form, Line, Verdict, fold};

    fn env_of<'a>(cmd: &'a std::process::Command, name: &str) -> Option<Option<&'a str>> {
        cmd.get_envs()
            .find(|(k, _)| *k == std::ffi::OsStr::new(name))
            .map(|(_, v)| v.and_then(|v| v.to_str()))
    }

    /// The child's [`Input`] as a spawn hands it over, read as [`child_main`]
    /// reads it.
    fn input_of(cmd: &std::process::Command) -> Option<Input> {
        env_of(cmd, verdict::INPUT_ENV)
            .flatten()
            .map(|text| Input::parse(Some(text)))
    }

    /// A2 item 2, for the one variable: a parent whose own environment carries
    /// the child's inputs, a planted fault and a stand-in among them, hands a
    /// `gpu-cross` child only the inputs it built, and any other child none,
    /// unless the diagnostic's flags asked for them. Red first: without the
    /// removal, a child inherits them.
    #[test]
    fn the_planted_fault_reaches_a_child_only_from_the_diagnostic() {
        let _input = tunnel_core::env::test_env::Saved::cleared("CAPS_CROSS_INPUT");
        // SAFETY: the name is this test's own, restored by the guard above.
        unsafe {
            tunnel_core::env::test_env::set(
                "CAPS_CROSS_INPUT",
                r#"{"cells":["av1_qsv"],"source":"stand-in","fault":"carry"}"#,
            );
        }
        let exe = std::path::PathBuf::from("roomlerd.exe");
        let trigger = child::child_command(exe.clone(), &[], &extra(&cells(), &Knobs::default()));
        assert_eq!(
            input_of(&trigger),
            Some(Input {
                cells: cells(),
                source: None,
                fault: None,
            }),
            "the inputs it built, though this process carries a fault"
        );
        let other =
            child::child_command(exe.clone(), &[], &[(child::PHASE_ENV, "gpu".to_string())]);
        assert_eq!(
            env_of(&other, verdict::INPUT_ENV),
            Some(None),
            "removed, though this process carries it"
        );
        let asked = Knobs {
            source: Some(Source::StandIn),
            fault: Some("readback".into()),
        };
        let diagnostic = child::child_command(exe, &[], &extra(&cells(), &asked));
        assert_eq!(
            input_of(&diagnostic),
            Some(Input {
                cells: cells(),
                source: Some(Source::StandIn),
                fault: Some("readback".into()),
            })
        );
        assert_eq!(
            env_of(&diagnostic, child::PHASE_ENV),
            Some(Some(verdict::PHASE))
        );
    }

    /// A child whose variable is unset or unreadable runs as the trigger's
    /// spawn would have it: no cell, a duplicated frame and no fault.
    #[test]
    fn an_unset_or_unreadable_input_is_no_cell_and_no_fault() {
        for text in [
            None,
            Some(""),
            Some("carry"),
            Some(r#"{"cells":"h264_nvenc"}"#),
        ] {
            assert_eq!(Input::parse(text), Input::default(), "{text:?}");
        }
    }

    /// The environment variable that makes this test binary a child of the
    /// tests below, and which one: a stand-in's mode ([`stand_in_child`]),
    /// `real` ([`real_child`]) or `service-root`
    /// ([`write_refuses_the_service_root_appdirs_names`]). The one switch the
    /// test children read.
    #[cfg(windows)]
    const TEST_CHILD: &str = "ROOMLERD_TEST_GPU_CROSS_CHILD";

    /// Which child of the tests below this test binary was started as, read
    /// once: `None` in the parent.
    #[cfg(windows)]
    fn test_child() -> Option<String> {
        std::env::var(TEST_CHILD).ok()
    }

    /// Not a test of its own: the child half of the tests below, run in a
    /// process of its own, which says what a child says through the child's own
    /// [`Out`]. `fault` aborts at the carry by the planted fault's own path;
    /// `hang` says every form and then never ends; `could-not-try` says so and
    /// ends.
    #[cfg(windows)]
    #[test]
    #[ignore = "the child half of the gpu-cross parent's tests"]
    fn stand_in_child() {
        let Some(mode) = test_child() else {
            return;
        };
        end_libtests_line();
        let out = out(Some("carry".into()));
        out.line(&Line::Pair(pair()));
        match mode.as_str() {
            "fault" => {
                out.step("readback");
                out.line(&proven(Form::CopyReadback));
                out.step_done();
                out.step("carry");
                unreachable!("the planted fault aborts at its step");
            }
            "hang" => {
                out.line(&proven(Form::CopyReadback));
                for cell in cells() {
                    out.line(&proven(Form::CrossAdapter(cell)));
                }
                out.line(&Line::Done);
                std::thread::sleep(std::time::Duration::from_secs(30));
            }
            // Ended by something other than a fault: a security product's
            // terminate reads as a plain exit code.
            "killed" => {
                out.step("readback");
                std::process::exit(1);
            }
            _ => {
                out.line(&Line::could_not_try("duplicate", "no frame in 5 s"));
                out.line(&Line::Done);
            }
        }
    }

    /// A child half runs under libtest, which has printed `test <name> ... `
    /// with no newline before the test's own output: end that line, or the
    /// child's first marker line would follow it and not be read.
    #[cfg(windows)]
    fn end_libtests_line() {
        child::emit("");
    }

    /// Not a test of its own: the real child's body ([`child_main`]) in a
    /// process of its own, as `caps-probe` runs it.
    #[cfg(all(
        windows,
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    #[test]
    #[ignore = "the child half of the real-frame tests"]
    fn real_child() {
        if test_child().as_deref() == Some("real") {
            end_libtests_line();
            child_main();
        }
    }

    /// The parent's real path on this host, as the daemon's trigger runs it:
    /// [`child::child_command`], a first probe's bounds and the job tie
    /// ([`child::run_command`]), and the fold under this boot's key. Only the
    /// binary differs: this test binary, running [`real_child`].
    #[cfg(all(
        windows,
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    fn real(source: Source, cells: &[String]) -> (ChildRun, verdict::Folded) {
        // A cell takes GPU frames only where `zero_copy` admits it, as in a
        // session; the `gpu` phase's own hardware test turns it on the same way.
        let _zero_copy = tunnel_core::env::test_env::Saved::cleared("ZERO_COPY");
        // SAFETY: these tests run alone (`--test-threads=1`), and the guard
        // restores the variable.
        unsafe { tunnel_core::env::test_env::set("ZERO_COPY", "1") };
        let knobs = Knobs {
            source: Some(source),
            fault: None,
        };
        let mut command =
            child::child_command(std::env::current_exe().unwrap(), &[], &extra(cells, &knobs));
        command
            .args([
                "--exact",
                "encode::caps::cross::tests::real_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(TEST_CHILD, "real");
        let run = from_run(
            child::run_command(&try_for(&|| false), command, Some(verdict::PHASE)),
            source,
        );
        let key = crate::system_context::gpu_cross::key_now()
            .expect("this boot's adapters")
            .expect("a hardware adapter owns the panel");
        let folded = fold(
            &run,
            &key,
            cells,
            crate::encode::caps_cache::now_unix(),
            None,
        );
        println!(
            "key: {}\nchild: {:?} after {} ms\n{}\nstate: {}",
            serde_json::to_string(&key).unwrap(),
            run.ended,
            run.elapsed_ms,
            run.stdout,
            folded.state
        );
        (run, folded)
    }

    /// R17 PR 1, on the real screen and both GPUs (neo16: the panel on the
    /// Radeon, NVENC on the RTX 5090). Run it only with the console unlocked:
    /// ONE duplicated frame, both forms proven against D3D11's copy of it, and a
    /// verdict the daemon would cache.
    #[cfg(all(
        windows,
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    #[test]
    #[ignore = "opens the real screen and both GPUs; run with the console unlocked"]
    fn a_real_duplicated_frame_proves_both_forms_on_this_host() {
        let (run, folded) = real(Source::Duplicate, &cells());
        assert_eq!(run.ended, Ended::Clean, "{}", run.stdout);
        assert_eq!(folded.state, "proven", "{}", run.stdout);
        let file = folded.store.expect("a decided verdict is stored");
        assert_eq!(file.source, Source::Duplicate);
        assert!(file.key.pair.encoder.is_some(), "a second, NVIDIA adapter");
    }

    /// The same path on a texture of the child's own: no desktop needed, so it
    /// is what runs while the console is locked. It proves the pipeline, and
    /// the file it leaves reads as no verdict.
    #[cfg(all(
        windows,
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    #[test]
    #[ignore = "opens both GPUs"]
    fn a_stand_in_proves_the_pipeline_on_this_host() {
        let (run, folded) = real(Source::StandIn, &cells());
        assert_eq!(run.ended, Ended::Clean, "{}", run.stdout);
        assert_eq!(folded.state, "proven", "{}", run.stdout);
        let file = folded.store.expect("stored, as a stand-in's");
        assert!(
            verdict::needs_run(Some(&file), &file.key, &cells()),
            "a stand-in's file is no verdict"
        );
    }

    /// With the console locked, the input desktop is Winlogon's: a duplicated
    /// frame is not even tried, and the wait counts toward nothing. Run it only
    /// while the console is locked.
    #[cfg(all(
        windows,
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    #[test]
    #[ignore = "reads the real console; run it only while the console is locked"]
    fn a_locked_console_could_not_try_and_counts_nothing() {
        let (run, folded) = real(Source::Duplicate, &cells());
        assert_eq!(run.ended, Ended::Clean, "{}", run.stdout);
        assert!(
            folded.state.starts_with("could_not_try:desktop:"),
            "{}",
            folded.state
        );
        assert!(folded.store.is_none(), "a wait is not a try");
    }

    /// This test binary as the child, in `mode` ([`stand_in_child`]).
    #[cfg(windows)]
    fn stand_in(mode: &str) -> std::process::Command {
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "encode::caps::cross::tests::stand_in_child",
                "--ignored",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(TEST_CHILD, mode)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null());
        command
    }

    /// R17 PR 1, red first: a planted fault in the child costs `gpu-cross` and
    /// not the daemon. The child aborts through the planted fault's own path
    /// ([`Out::step`]), and the parent's own spawn and wait read its death. This
    /// process, standing in for the daemon, is still here to fold it.
    #[cfg(windows)]
    #[test]
    fn a_planted_fault_costs_gpu_cross_and_not_the_daemon() {
        let run = from_run(
            child::run_command(&try_for(&|| false), stand_in("fault"), Some(verdict::PHASE)),
            Source::Duplicate,
        );
        assert!(
            matches!(&run.ended, Ended::Fault(status) if status.contains("0xc0000409")),
            "{:?}\n{}",
            run.ended,
            run.stdout
        );
        assert_eq!(run.last_step.as_deref(), Some("gpu-cross:carry"));
        let folded = fold(&run, &key(), &cells(), 7, None);
        let file = folded.store.expect("a fault's verdict is cached");
        let verdicts = file.verdict.expect("a verdict");
        assert_eq!(
            verdicts.copy_readback,
            Verdict::Proven,
            "it said this first"
        );
        for cell in cells() {
            assert_eq!(
                verdicts.cross_adapter[&cell],
                Verdict::Refused("fault (exit code: 0xc0000409) at carry".into()),
                "{cell}"
            );
        }
    }

    /// R17 PR 1, red first: a session that ends first leaves nothing cached,
    /// and its child is ended, not waited out.
    #[cfg(windows)]
    #[test]
    fn a_session_that_ends_first_leaves_nothing_cached() {
        let started = std::time::Instant::now();
        let ended = || started.elapsed() > std::time::Duration::from_secs(3);
        let run = from_run(
            child::run_command(&try_for(&ended), stand_in("hang"), Some(verdict::PHASE)),
            Source::Duplicate,
        );
        assert_eq!(run.ended, Ended::Stopped, "{}", run.stdout);
        assert!(
            run.stdout.contains("\"done\""),
            "the child had said every form before its session ended: {}",
            run.stdout
        );
        assert!(
            started.elapsed() < std::time::Duration::from_secs(20),
            "the child was waited out: {:?}",
            started.elapsed()
        );
        let folded = fold(&run, &key(), &cells(), 7, None);
        // A3 item 4: our own kill is `stopped`, never `killed`. Nothing is
        // written, so both counts stay 0.
        assert_eq!(folded.store, None, "it said every form, and none counts");
        assert_eq!(folded.state, "stopped");
    }

    /// A2 item 3: a death that is not a fault is counted as `killed`, through
    /// the same spawn and wait.
    #[cfg(windows)]
    #[test]
    fn a_death_that_is_not_a_fault_is_counted_as_killed() {
        let run = from_run(
            child::run_command(
                &try_for(&|| false),
                stand_in("killed"),
                Some(verdict::PHASE),
            ),
            Source::Duplicate,
        );
        assert_eq!(
            run.ended,
            Ended::Killed("exit code: 1".into()),
            "{}",
            run.stdout
        );
        let folded = fold(&run, &key(), &cells(), 7, None);
        assert_eq!(folded.state, "killed");
        let file = folded.store.expect("the count");
        assert_eq!((file.killed, file.verdict), (1, None));
    }

    /// A clean child's `could_not_try`, through the same spawn and wait: no
    /// verdict, and a count (A3 item 1).
    #[cfg(windows)]
    #[test]
    fn a_clean_childs_could_not_try_is_counted() {
        let run = from_run(
            child::run_command(
                &try_for(&|| false),
                stand_in("could-not-try"),
                Some(verdict::PHASE),
            ),
            Source::Duplicate,
        );
        assert_eq!(run.ended, Ended::Clean, "{}", run.stdout);
        let folded = fold(&run, &key(), &cells(), 7, None);
        assert_eq!(folded.state, "could_not_try:duplicate:no frame in 5 s");
        let file = folded.store.expect("the count");
        assert_eq!((file.could_not_try, file.verdict), (1, None));
    }

    #[test]
    fn a_stop_before_the_spawn_starts_nothing() {
        let run = run(&cells(), &Knobs::default(), &|| true);
        assert_eq!(run.ended, Ended::Stopped);
    }

    /// A planted fault that names no announced step never fires, so the
    /// diagnostic refuses it before it spawns anything.
    #[test]
    fn a_planted_fault_must_name_a_step_the_child_announces() {
        let cells = cells();
        for step in [
            "duplicate",
            "reference",
            "readback",
            "carry",
            "encode:h264_nvenc",
        ] {
            assert!(super::fault_names_a_step(step, &cells).is_ok(), "{step}");
        }
        for step in [
            "carr",
            "encode:<cell>",
            "encode:av1_qsv",
            "pair",
            "desktop",
            "",
        ] {
            let refused = super::fault_names_a_step(step, &cells).expect_err(step);
            assert!(
                refused.to_string().contains("encode:h264_nvenc"),
                "{refused}"
            );
        }
    }

    /// What the child of [`write_refuses_the_service_root_appdirs_names`]
    /// says once its case has run.
    #[cfg(windows)]
    const SERVICE_ROOT_CHECKED: &str = "gpu-cross service root: checked";

    /// `--write` refuses the service's data root that `appdirs` names,
    /// `roomler` below the machine's `ProgramData`, whatever the variable
    /// says (#3702). The case runs in a child of this test binary, since the
    /// stand-in for the machine's folder (`program_data_is`) is process-wide:
    /// the variable names a folder with no `roomler` in it, the stand-in's
    /// `roomler` and a folder below it are refused, and a folder beside them
    /// is not. Red first: with the root read from the variable, nothing is
    /// refused.
    #[cfg(windows)]
    #[test]
    fn write_refuses_the_service_root_appdirs_names() {
        if test_child().as_deref() == Some("service-root") {
            let stand_in = tempfile::tempdir().unwrap();
            crate::appdirs::test_fixture::program_data_is(stand_in.path().to_path_buf());
            let root = stand_in.path().join("roomler");
            let below = root.join("gpu");
            let beside = stand_in.path().join("elsewhere");
            for dir in [&below, &beside] {
                std::fs::create_dir_all(dir).unwrap();
            }
            for refused in [
                root.join(verdict::FILE_NAME),
                below.join(verdict::FILE_NAME),
            ] {
                let why = refuse_the_agents_own(&refused).expect_err("the service root");
                assert!(why.to_string().contains("roomlerd's own"), "{why}");
            }
            refuse_the_agents_own(&beside.join(verdict::FILE_NAME))
                .expect("a folder beside the service root");
            println!("{SERVICE_ROOT_CHECKED}");
            return;
        }
        let variable = tempfile::tempdir().unwrap();
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "encode::caps::cross::tests::write_refuses_the_service_root_appdirs_names",
                "--nocapture",
                "--test-threads=1",
            ])
            .env(TEST_CHILD, "service-root")
            // The variable names a folder with no service root in it.
            .env("ProgramData", variable.path())
            .stdin(std::process::Stdio::null())
            .output()
            .unwrap();
        let said = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(out.status.success(), "{said}");
        assert!(
            said.contains(SERVICE_ROOT_CHECKED),
            "the child ran the case: {said}"
        );
    }
}
