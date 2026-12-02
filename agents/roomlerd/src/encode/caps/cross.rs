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

/// What the diagnostic subcommand gives its one child, and no other spawn
/// does ([`verdict::DIAGNOSTIC_ONLY`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Knobs {
    /// A stand-in texture instead of a duplicated frame.
    pub(crate) source: Option<Source>,
    /// The step to abort at: the planted fault.
    pub(crate) fault: Option<String>,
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

/// The child's environment on top of the probe's own: the phase, the cells,
/// and the diagnostic's knobs when it set them.
fn extra(cells: &[String], knobs: &Knobs) -> Vec<(&'static str, String)> {
    let mut extra = vec![
        (child::PHASE_ENV, verdict::PHASE.to_string()),
        (verdict::NAMES_ENV, cells.join(",")),
    ];
    if let Some(source) = knobs.source {
        extra.push((verdict::SOURCE_ENV, source.wire().to_string()));
    }
    if let Some(step) = &knobs.fault {
        extra.push((verdict::FAULT_ENV, step.clone()));
    }
    extra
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
    let cells: Vec<String> = std::env::var(verdict::NAMES_ENV)
        .unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect();
    let source = std::env::var(verdict::SOURCE_ENV)
        .ok()
        .and_then(|s| Source::from_wire(&s))
        .unwrap_or(Source::Duplicate);
    let out = out(std::env::var(verdict::FAULT_ENV)
        .ok()
        .filter(|s| !s.is_empty()));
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
/// - `write`: where to write the verdict file. It is never the agent's own
///   cache directory: the daemon's verdict comes from a session.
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
/// directory of this process's own `gpu-cross.json`, or the service's data
/// root under `%ProgramData%\roomler`.
fn refuse_the_agents_own(path: &std::path::Path) -> anyhow::Result<()> {
    let dir_of = |p: &std::path::Path| {
        p.parent()
            .and_then(|d| std::fs::canonicalize(d).ok())
            .map(|d| d.to_string_lossy().to_lowercase())
    };
    let target = dir_of(path)
        .ok_or_else(|| anyhow::anyhow!("--write's directory must exist: {}", path.display()))?;
    let own = verdict::path().and_then(|own| dir_of(&own));
    let service = std::env::var_os("ProgramData")
        .and_then(|root| std::fs::canonicalize(std::path::Path::new(&root).join("roomler")).ok())
        .map(|d| d.to_string_lossy().to_lowercase());
    if own.as_deref() == Some(target.as_str())
        || service.is_some_and(|service| target.starts_with(&service))
    {
        anyhow::bail!(
            "--write may not name the agent's own directory: the daemon's verdict comes from a \
             session, never from this diagnostic"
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

    /// A2 item 2: a parent whose own environment carries the planted fault
    /// spawns a child whose environment does not, unless the diagnostic's flag
    /// asked for it. Red first: without the removal, the child inherits it.
    #[test]
    fn the_planted_fault_reaches_a_child_only_from_the_diagnostic() {
        let _fault = tunnel_core::env::test_env::Saved::cleared("CAPS_CROSS_FAULT");
        let _source = tunnel_core::env::test_env::Saved::cleared("CAPS_CROSS_SOURCE");
        // SAFETY: both names are this test's own, restored by the guards above.
        unsafe {
            tunnel_core::env::test_env::set("CAPS_CROSS_FAULT", "carry");
            tunnel_core::env::test_env::set("CAPS_CROSS_SOURCE", "stand-in");
        }
        let exe = std::path::PathBuf::from("roomlerd.exe");
        let plain = child::child_command(exe.clone(), &[], &extra(&cells(), &Knobs::default()));
        assert_eq!(
            env_of(&plain, verdict::FAULT_ENV),
            Some(None),
            "removed, though this process carries it"
        );
        assert_eq!(env_of(&plain, verdict::SOURCE_ENV), Some(None));
        let asked = Knobs {
            source: Some(Source::StandIn),
            fault: Some("readback".into()),
        };
        let diagnostic = child::child_command(exe, &[], &extra(&cells(), &asked));
        assert_eq!(
            env_of(&diagnostic, verdict::FAULT_ENV),
            Some(Some("readback"))
        );
        assert_eq!(
            env_of(&diagnostic, verdict::SOURCE_ENV),
            Some(Some("stand-in"))
        );
        assert_eq!(
            env_of(&diagnostic, child::PHASE_ENV),
            Some(Some(verdict::PHASE))
        );
    }

    /// The environment variable that makes this test binary a stand-in for the
    /// `gpu-cross` child ([`stand_in_child`]), and what it does.
    #[cfg(windows)]
    const STAND_IN_CHILD: &str = "ROOMLERD_TEST_GPU_CROSS_STAND_IN";

    /// Not a test of its own: the child half of the tests below, run in a
    /// process of its own, which says what a child says through the child's own
    /// [`Out`]. `fault` aborts at the carry by the planted fault's own path;
    /// `hang` says every form and then never ends; `could-not-try` says so and
    /// ends.
    #[cfg(windows)]
    #[test]
    #[ignore = "the child half of the gpu-cross parent's tests"]
    fn stand_in_child() {
        let Ok(mode) = std::env::var(STAND_IN_CHILD) else {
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

    /// The environment variable that makes this test binary the real
    /// `gpu-cross` child ([`real_child`]).
    #[cfg(all(
        windows,
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    ))]
    const REAL_CHILD: &str = "ROOMLERD_TEST_GPU_CROSS_REAL";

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
        if std::env::var_os(REAL_CHILD).is_some() {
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
            .env(REAL_CHILD, "1");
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
            .env(STAND_IN_CHILD, mode)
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
}
