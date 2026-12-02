// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17: the `gpu-cross` probe phase's verdict. It says what the child
//! proved, for which pair of adapters, and where that is kept.
//!
//! The child (`system_context::gpu_cross`) duplicates the panel's output and
//! takes one frame. It proves two forms on that frame, each compared byte for
//! byte with D3D11's copy and `Map` of the same frame:
//!
//! | Form | Proven when |
//! |---|---|
//! | `copy_readback` | the panel adapter's COPY queue reads the frame back to the CPU unchanged |
//! | `cross_adapter`, one per NVENC cell | the frame crosses the heap to a landing texture on the NVIDIA adapter unchanged, and that cell takes landed frames as its GPU input and encodes them |
//!
//! In this build no session reads a verdict to choose its form. The forms' own
//! PRs do, behind the same switches (R17 PR 2 and PR 3). A session runs the
//! child when its switches ask for the proof ([`trigger`]).
//!
//! ## The key
//!
//! The key is stable ids only:
//! - the PCI vendor, device and subsystem ids and the driver version of the
//!   adapter that owns the panel, and of the first NVIDIA adapter when that is
//!   another adapter;
//! - the build (`caps_cache`'s);
//! - the OS build and its update revision, because DXGI and the D3D12 runtime
//!   ship with Windows.
//!
//! It is never a LUID: Windows assigns those at each boot. Unlike
//! `caps-cache.json`'s key, it holds neither the knobs nor an age. A proof does
//! not lapse with time, and the switches that pick a session's form are read
//! by the session.
//!
//! ## What a run leaves
//!
//! | The child | Cached |
//! |---|---|
//! | ran to its end | every form it printed; a form it left out is refused |
//! | died of a fault (`caps::child::is_fault`), or ran out of time | the forms it printed; every other form refused, naming the step it was in |
//! | could not try (`could_not_try:<step>:<why>`): no hardware adapter owns the panel, no duplication, no frame, a desktop that is not BGRA8, or it saw another pair than the key's | a count under the key: the third caches `could_not_try:<step>:<why>` until the key changes |
//! | could not try because the input desktop is not `Default` | nothing, and no count: waiting is not a try |
//! | was stopped because its session ended first | nothing, and no count |
//! | died any other way (a security product's kill, an OOM kill) | a count under the key: the third such death caches every form it left `refused: killed` |
//! | never started | nothing, and no count |
//!
//! The two counts are kept apart, and a decided verdict sets both back to 0.
//! Without them, a host whose duplication never opens, or whose security
//! product kills the child, would start a child at every consented session.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// D19 = C: when a session runs the child.
pub(crate) mod trigger;

/// Marks each line the child prints for the parent.
pub(crate) const MARKER: &str = "ROOMLER_CAPS_CROSS:";
/// `ROOMLERD_CAPS_PHASE`'s value for this phase.
pub(crate) const PHASE: &str = "gpu-cross";
/// The NVENC cells whose `cross_adapter` form the child proves: those the
/// `gpu` phase proved.
pub(crate) const NAMES_ENV: &str = "ROOMLERD_CAPS_CROSS_NAMES";
/// `<step>`: the child aborts as it starts that step, the planted fault. Only
/// the diagnostic sets it. Every other spawn removes it ([`DIAGNOSTIC_ONLY`]).
pub(crate) const FAULT_ENV: &str = "ROOMLERD_CAPS_CROSS_FAULT";
/// `stand-in`: the child proves on a texture of its own instead of a
/// duplicated frame ([`Source::StandIn`]). Only the diagnostic sets it.
pub(crate) const SOURCE_ENV: &str = "ROOMLERD_CAPS_CROSS_SOURCE";
/// The knobs only the diagnostic subcommand gives a child. Every other spawn
/// removes them, so a service whose environment carries one plants nothing.
pub(crate) const DIAGNOSTIC_ONLY: [&str; 2] = [FAULT_ENV, SOURCE_ENV];
/// Next to `caps-cache.json`.
pub(crate) const FILE_NAME: &str = "gpu-cross.json";
/// Bumped when the file's meaning changes. A file of another version reads as
/// no verdict, and the child runs again.
const FORMAT_VERSION: u32 = 1;
/// The non-fault deaths under one key that cache `refused: killed`. A security
/// product that kills the child would otherwise see it start again at every
/// consented session, the pattern such products escalate on.
pub(crate) const KILLS_BEFORE_REFUSED: u32 = 3;
/// The `could_not_try`s under one key that cache `could_not_try:<step>:<why>`
/// until the key changes, for the same reason.
pub(crate) const COULD_NOT_TRY_BEFORE_CACHED: u32 = 3;
/// The step a `could_not_try` names when the input desktop is not `Default`.
/// It is a wait, not a try, and counts toward nothing.
pub(crate) const DESKTOP_STEP: &str = "desktop";
/// The steps the child announces, in order, as its `PROGRESS` lines and the
/// planted fault name them. `encode:<cell>` is one step per NVENC cell.
pub(crate) const STEPS: [&str; 5] = [
    "duplicate",
    "reference",
    "readback",
    "carry",
    "encode:<cell>",
];

/// One adapter, by the ids that survive a reboot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdapterIds {
    pub(crate) vendor: u32,
    pub(crate) device: u32,
    pub(crate) subsys: u32,
    /// The user-mode driver's version, `a.b.c.d`.
    pub(crate) driver: String,
}

impl AdapterIds {
    /// `a.b.c.d` from the 64-bit version DXGI's `CheckInterfaceSupport`
    /// returns, 16 bits a part.
    pub(crate) fn driver_version(raw: i64) -> String {
        let v = raw as u64;
        format!(
            "{}.{}.{}.{}",
            v >> 48,
            (v >> 32) & 0xffff,
            (v >> 16) & 0xffff,
            v & 0xffff
        )
    }
}

/// The adapters a frame would cross between: the one that owns the panel, and
/// the first NVIDIA adapter when that is another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Pair {
    pub(crate) panel: AdapterIds,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) encoder: Option<AdapterIds>,
}

/// NVIDIA's PCI vendor id: NVENC's adapters.
pub(crate) const NVIDIA: u32 = 0x10de;

/// One adapter as an enumeration sees it now, with the LUID this boot gave it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Seen {
    pub(crate) vendor: u32,
    pub(crate) device: u32,
    pub(crate) subsys: u32,
    /// `CheckInterfaceSupport`'s version.
    pub(crate) driver: i64,
    /// `(HighPart << 32) | LowPart`.
    pub(crate) luid: i64,
    /// WARP and the Basic Render Driver: no panel, no NVENC.
    pub(crate) software: bool,
    /// It owns the output at the desktop's origin, the one the SYSTEM-context
    /// DXGI arm duplicates (`dxgi_direct::find_primary_output`).
    pub(crate) owns_panel: bool,
}

impl Seen {
    /// The ids that hold across a reboot. The LUID is left out.
    pub(crate) fn ids(&self) -> AdapterIds {
        AdapterIds {
            vendor: self.vendor,
            device: self.device,
            subsys: self.subsys,
            driver: AdapterIds::driver_version(self.driver),
        }
    }
}

/// Where the pair sits in one enumeration: the panel's adapter, and the NVIDIA
/// adapter when that is another. `None` when no hardware adapter owns the
/// panel.
pub(crate) fn pair_at(seen: &[Seen]) -> Option<(usize, Option<usize>)> {
    let panel = seen.iter().position(|a| a.owns_panel && !a.software)?;
    // The first NVIDIA hardware adapter, the one the `gpu` phase proves NVENC
    // on (`gpu_frame::device_on_vendor`). The LUIDs tell it from the panel's
    // this boot, and stay out of the pair.
    let encoder = seen
        .iter()
        .position(|a| a.vendor == NVIDIA && !a.software)
        .filter(|&i| seen[i].luid != seen[panel].luid);
    Some((panel, encoder))
}

/// The pair from one enumeration ([`pair_at`]).
pub(crate) fn pair_from(seen: &[Seen]) -> Option<Pair> {
    let (panel, encoder) = pair_at(seen)?;
    Some(Pair {
        panel: seen[panel].ids(),
        encoder: encoder.map(|i| seen[i].ids()),
    })
}

/// What a verdict holds under. See the module doc.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CrossKey {
    pub(crate) build: String,
    /// `CurrentBuildNumber.UBR`.
    pub(crate) os: String,
    pub(crate) pair: Pair,
}

impl CrossKey {
    /// `pair` under this build and OS. Only the SYSTEM-context build reads a key
    /// (`system_context::gpu_cross::key_now`).
    #[cfg_attr(
        not(all(
            target_os = "windows",
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture"
        )),
        allow(dead_code)
    )]
    pub(crate) fn for_pair(pair: Pair) -> Self {
        Self {
            build: super::caps_cache::build_identity(),
            os: super::hwid::os_build().unwrap_or_default(),
            pair,
        }
    }
}

/// The child proves only on the `Default` desktop. A lock, Ctrl+Alt+Del, a UAC
/// prompt or nobody signed in puts the input on `Winlogon`, whose surface no
/// one has measured. A refusal there would keep the route off on the desktop it
/// runs on, until the next key change.
pub(crate) fn desktop_allows(name: &str) -> Result<(), String> {
    if name.eq_ignore_ascii_case("Default") {
        Ok(())
    } else {
        Err(format!("the input desktop is {name}, not Default"))
    }
}

/// Where the child's frame comes from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(crate) enum Source {
    /// One frame the duplication hands out: what a session's run proves.
    Duplicate,
    /// A texture of the child's own, shared as the duplication's is. It needs
    /// no desktop, so the diagnostic can run it anywhere. It proves the
    /// pipeline, never a verdict: [`needs_run`] reads its file as none.
    StandIn,
}

impl Source {
    pub(crate) fn wire(self) -> &'static str {
        match self {
            Source::Duplicate => "duplicate",
            Source::StandIn => "stand-in",
        }
    }

    pub(crate) fn from_wire(s: &str) -> Option<Self> {
        [Source::Duplicate, Source::StandIn]
            .into_iter()
            .find(|v| v.wire() == s)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Verdict {
    Proven,
    /// Why not: a D3D12 step's name and what it said, the encoder's error, or
    /// how the child ended and the step it was in.
    Refused(String),
}

/// A form the child proves.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Form {
    CopyReadback,
    /// The route to the named NVENC cell.
    CrossAdapter(String),
}

impl Form {
    fn wire(&self) -> String {
        match self {
            Form::CopyReadback => "copy_readback".into(),
            Form::CrossAdapter(cell) => format!("cross_adapter:{cell}"),
        }
    }
}

/// One line from the child, after [`MARKER`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Line {
    /// First: the pair the child resolved.
    Pair(Pair),
    /// A form decided, and how long its copies took.
    Form {
        form: Form,
        verdict: Verdict,
        ms: u64,
    },
    /// Nothing could be tried, at `step` (one of [`STEPS`], `pair`, or
    /// [`DESKTOP_STEP`]), for `why`: an HRESULT as `0x887A0022 (<call>)`, or
    /// words. Counted under the key ([`COULD_NOT_TRY_BEFORE_CACHED`]).
    CouldNotTry { step: String, why: String },
    /// Last: the child got to its end.
    Done,
}

impl Line {
    pub(crate) fn could_not_try(step: &str, why: impl Into<String>) -> Self {
        Line::CouldNotTry {
            step: step.into(),
            why: why.into(),
        }
    }

    /// The line as the child prints it.
    pub(crate) fn render(&self) -> String {
        // An enum of strings and numbers: serialising it cannot fail.
        format!(
            "{MARKER}{}",
            serde_json::to_string(self).unwrap_or_default()
        )
    }
}

/// How the child speaks: every line through the probe child's one writer
/// (`caps::child::emit`), which never panics on a parent that has gone. Off
/// Windows the child has no steps to announce: it says it could not try.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) struct Out {
    pub(crate) emit: fn(&str),
    /// `caps::child::PROGRESS` and `NO_OPEN`: a step's line, and its end.
    pub(crate) progress: &'static str,
    pub(crate) no_open: &'static str,
    /// The planted fault's step ([`FAULT_ENV`]), read in the child only.
    pub(crate) fault: Option<String>,
}

impl Out {
    pub(crate) fn line(&self, line: &Line) {
        (self.emit)(&line.render());
    }

    /// Announce `step`, flushed, so a death inside it names it. The planted
    /// fault aborts here: on Windows that is `0xC0000409`, a status on
    /// `caps::child::is_fault`'s list, so the parent caches `refused` at
    /// this step, as a driver's fault would leave it.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn step(&self, step: &str) {
        (self.emit)(&format!("{}{PHASE}:{step}", self.progress));
        if self.fault.as_deref() == Some(step) {
            std::process::abort();
        }
    }

    /// The step announced last has ended.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn step_done(&self) {
        (self.emit)(&format!("{}{}", self.progress, self.no_open));
    }
}

/// The verdicts of one run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Verdicts {
    pub(crate) copy_readback: Verdict,
    /// One per NVENC cell, empty when the key has no NVIDIA adapter of its own.
    #[serde(default)]
    pub(crate) cross_adapter: BTreeMap<String, Verdict>,
}

impl Verdicts {
    /// The first form refused, as `<form>:<why>`, or `None` when all are proven.
    fn first_refused(&self) -> Option<String> {
        std::iter::once((Form::CopyReadback, &self.copy_readback))
            .chain(
                self.cross_adapter
                    .iter()
                    .map(|(cell, v)| (Form::CrossAdapter(cell.clone()), v)),
            )
            .find_map(|(form, v)| match v {
                Verdict::Proven => None,
                Verdict::Refused(why) => Some(format!("{}:{why}", form.wire())),
            })
    }

    /// `proven`, or `refused:<form>:<why>`.
    fn state(&self) -> String {
        match self.first_refused() {
            None => "proven".into(),
            Some(refused) => format!("refused:{refused}"),
        }
    }
}

/// `gpu-cross.json`: the last verdict, under its key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct CrossFile {
    pub(crate) version: u32,
    pub(crate) key: CrossKey,
    pub(crate) source: Source,
    pub(crate) decided_at_unix: u64,
    /// How long the last child ran.
    pub(crate) child_ms: u64,
    /// The non-fault deaths under this key that have not yet decided anything
    /// ([`KILLS_BEFORE_REFUSED`]).
    #[serde(default)]
    pub(crate) killed: u32,
    /// The `could_not_try`s under this key, the desktop's wait left out
    /// ([`COULD_NOT_TRY_BEFORE_CACHED`]).
    #[serde(default)]
    pub(crate) could_not_try: u32,
    /// The last one's `<step>:<why>` once the count reached its bound: no child
    /// runs again under this key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) could_not_try_cached: Option<String>,
    /// `None` while only deaths and `could_not_try`s are counted.
    #[serde(default)]
    pub(crate) verdict: Option<Verdicts>,
}

/// What the child's lines said.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Said {
    pub(crate) pair: Option<Pair>,
    pub(crate) forms: Vec<(Form, Verdict)>,
    /// `(step, why)`.
    pub(crate) could_not_try: Option<(String, String)>,
    pub(crate) done: bool,
}

/// The child's lines, from everything it printed. Other output, and a line a
/// death cut short, are skipped.
pub(crate) fn parse(out: &str) -> Said {
    let mut said = Said::default();
    for line in out.lines() {
        let Some(json) = line.trim().strip_prefix(MARKER) else {
            continue;
        };
        match serde_json::from_str::<Line>(json) {
            Ok(Line::Pair(pair)) => {
                said.pair.get_or_insert(pair);
            }
            Ok(Line::Form { form, verdict, .. }) => {
                if !said.forms.iter().any(|(f, _)| *f == form) {
                    said.forms.push((form, verdict));
                }
            }
            Ok(Line::CouldNotTry { step, why }) => {
                said.could_not_try.get_or_insert((step, why));
            }
            Ok(Line::Done) => said.done = true,
            Err(_) => {}
        }
    }
    said
}

/// How the child ended, as [`fold`] reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Ended {
    /// Exit 0.
    Clean,
    /// A status a fault leaves (`caps::child::is_fault`).
    Fault(String),
    /// Still running at its bound, or its stdout still open there. A child that
    /// would not die counts too.
    OutOfTime,
    /// Told to stop because its session ended.
    Stopped,
    /// Any other status: a security product's kill, an OOM kill.
    Killed(String),
    /// It never started.
    NotSpawned(String),
}

/// One run of the child, as the parent saw it.
#[derive(Debug, Clone)]
pub(crate) struct ChildRun {
    pub(crate) ended: Ended,
    pub(crate) stdout: String,
    /// The step the child last announced and had not finished
    /// (`caps::child::last_progress`).
    pub(crate) last_step: Option<String>,
    pub(crate) elapsed_ms: u64,
    pub(crate) source: Source,
}

/// What one run leaves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Folded {
    /// The file to write, or `None` to leave the one on disk as it is.
    pub(crate) store: Option<CrossFile>,
    /// What the session says the child did: `rc:media-plan`'s `gpu_cross`.
    pub(crate) state: String,
}

impl Folded {
    fn nothing(state: impl Into<String>) -> Self {
        Self {
            store: None,
            state: state.into(),
        }
    }
}

/// What a run of the child leaves under `key`, for the NVENC `cells` it was
/// given, over `previous`, the file on disk. See the module doc's table.
pub(crate) fn fold(
    run: &ChildRun,
    key: &CrossKey,
    cells: &[String],
    now_unix: u64,
    previous: Option<&CrossFile>,
) -> Folded {
    // The previous file counts only under the same key and source.
    let previous =
        previous.filter(|f| f.version == FORMAT_VERSION && f.key == *key && f.source == run.source);
    let unanswered = match &run.ended {
        // Our own kill, at the session's end: it counts toward nothing.
        Ended::Stopped => return Folded::nothing("stopped"),
        // No child ran, so none would run at every session either.
        Ended::NotSpawned(why) => {
            return Folded::nothing(format!("could_not_try:spawn:{why}"));
        }
        Ended::Clean => "the child left it unanswered".to_string(),
        Ended::Fault(status) => format!("fault ({status}){}", at_step(&run.last_step)),
        Ended::OutOfTime => format!("timeout{}", at_step(&run.last_step)),
        Ended::Killed(_) => "killed".to_string(),
    };
    let said = parse(&run.stdout);
    // What the last file under this key holds, carried into the next one: a
    // count never takes a verdict away.
    let carried = CrossFile {
        version: FORMAT_VERSION,
        key: key.clone(),
        source: run.source,
        decided_at_unix: now_unix,
        child_ms: run.elapsed_ms,
        killed: previous.map_or(0, |f| f.killed),
        could_not_try: previous.map_or(0, |f| f.could_not_try),
        could_not_try_cached: previous.and_then(|f| f.could_not_try_cached.clone()),
        verdict: previous.and_then(|f| f.verdict.clone()),
    };
    let could_not_try = said.could_not_try.or_else(|| {
        said.pair
            .as_ref()
            .is_some_and(|pair| *pair != key.pair)
            .then(|| {
                (
                    "pair".into(),
                    "the child found another pair of adapters".into(),
                )
            })
    });
    if let Some((step, why)) = could_not_try {
        let state = format!("could_not_try:{step}:{why}");
        if step == DESKTOP_STEP {
            return Folded::nothing(state);
        }
        let count = carried.could_not_try + 1;
        return Folded {
            store: Some(CrossFile {
                could_not_try: count,
                could_not_try_cached: (count >= COULD_NOT_TRY_BEFORE_CACHED)
                    .then(|| format!("{step}:{why}"))
                    .or(carried.could_not_try_cached.clone()),
                ..carried
            }),
            state,
        };
    }
    if let Ended::Killed(_) = run.ended {
        let killed = carried.killed + 1;
        if killed < KILLS_BEFORE_REFUSED {
            // Only the count: a verdict on disk under this key stays as it is.
            return Folded {
                store: Some(CrossFile { killed, ..carried }),
                state: "killed".into(),
            };
        }
    }
    let printed = |form: &Form| {
        said.forms
            .iter()
            .find(|(f, _)| f == form)
            .map(|(_, verdict)| verdict.clone())
            .unwrap_or_else(|| Verdict::Refused(unanswered.clone()))
    };
    let cross_adapter = if key.pair.encoder.is_some() {
        cells
            .iter()
            .map(|cell| (cell.clone(), printed(&Form::CrossAdapter(cell.clone()))))
            .collect()
    } else {
        BTreeMap::new()
    };
    let verdicts = Verdicts {
        copy_readback: printed(&Form::CopyReadback),
        cross_adapter,
    };
    Folded {
        state: verdicts.state(),
        // A decided verdict sets both counts back.
        store: Some(CrossFile {
            killed: 0,
            could_not_try: 0,
            could_not_try_cached: None,
            verdict: Some(verdicts),
            ..carried
        }),
    }
}

fn at_step(last_step: &Option<String>) -> String {
    match last_step {
        Some(step) => format!(
            " at {}",
            step.strip_prefix(PHASE)
                .and_then(|s| s.strip_prefix(':'))
                .unwrap_or(step)
        ),
        None => String::new(),
    }
}

/// Whether the child should run for `key`: no verdict under it, or one that
/// leaves out an NVENC cell the `gpu` phase has proven since. A cached
/// `could_not_try` runs nothing until the key changes.
pub(crate) fn needs_run(file: Option<&CrossFile>, key: &CrossKey, cells: &[String]) -> bool {
    let Some(file) = file else {
        return true;
    };
    if file.version != FORMAT_VERSION || file.key != *key || file.source != Source::Duplicate {
        return true;
    }
    if file.could_not_try_cached.is_some() {
        return false;
    }
    let Some(verdict) = &file.verdict else {
        return true;
    };
    key.pair.encoder.is_some() && cells.iter().any(|c| !verdict.cross_adapter.contains_key(c))
}

/// What a session says when the file on disk holds and no child runs:
/// `cached:proven`, `cached:refused:<form>:<why>`, or
/// `cached:could_not_try:<step>:<why>`.
pub(crate) fn cached_state(file: &CrossFile) -> String {
    match (&file.verdict, &file.could_not_try_cached) {
        (Some(v), _) => format!("cached:{}", v.state()),
        (None, Some(why)) => format!("cached:could_not_try:{why}"),
        (None, None) => "cached:none".into(),
    }
}

/// `gpu-cross.json`, beside `caps-cache.json`.
pub(crate) fn path() -> Option<PathBuf> {
    super::caps_cache::path().map(|p| p.with_file_name(FILE_NAME))
}

/// The verdict on disk, if one can be read. Anything unreadable reads as none,
/// and the child runs again.
pub(crate) fn load(path: &Path) -> Option<CrossFile> {
    let text = super::caps_cache::read_text(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write `file` over the last verdict, atomically.
pub(crate) fn store(path: &Path, file: &CrossFile) -> std::io::Result<()> {
    let json = serde_json::to_vec_pretty(file).map_err(std::io::Error::other)?;
    super::caps_cache::write_atomic(path, &json)
}

/// Shared with the parent's tests (`caps::cross`) and the trigger's.
#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn ids(vendor: u32, driver: &str) -> AdapterIds {
        AdapterIds {
            vendor,
            device: 0x1681,
            subsys: 0x8b2c_103c,
            driver: driver.into(),
        }
    }

    pub(crate) fn pair() -> Pair {
        Pair {
            panel: ids(0x1002, "32.0.21043.1"),
            encoder: Some(ids(NVIDIA, "32.0.15.6094")),
        }
    }

    pub(crate) fn key() -> CrossKey {
        CrossKey {
            build: "0.4.243/1/2".into(),
            os: "26300.1".into(),
            pair: pair(),
        }
    }

    pub(crate) fn cells() -> Vec<String> {
        vec!["av1_nvenc".into(), "h264_nvenc".into(), "hevc_nvenc".into()]
    }

    pub(crate) fn lines(lines: &[Line]) -> String {
        lines
            .iter()
            .map(Line::render)
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub(crate) fn proven(form: Form) -> Line {
        Line::Form {
            form,
            verdict: Verdict::Proven,
            ms: 3,
        }
    }

    fn run(ended: Ended, stdout: &str, last_step: Option<&str>) -> ChildRun {
        ChildRun {
            ended,
            stdout: stdout.into(),
            last_step: last_step.map(str::to_string),
            elapsed_ms: 1234,
            source: Source::Duplicate,
        }
    }

    pub(crate) fn all_proven(pair: &Pair, cells: &[String]) -> String {
        let mut said = vec![Line::Pair(pair.clone()), proven(Form::CopyReadback)];
        said.extend(cells.iter().map(|c| proven(Form::CrossAdapter(c.clone()))));
        said.push(Line::Done);
        lines(&said)
    }

    fn stored(folded: Folded) -> CrossFile {
        folded
            .store
            .unwrap_or_else(|| panic!("nothing stored: {}", folded.state))
    }

    fn verdicts(file: &CrossFile) -> &Verdicts {
        file.verdict.as_ref().expect("a verdict")
    }

    #[test]
    fn the_driver_version_reads_as_its_four_parts() {
        // 32.0.15.6094, as CheckInterfaceSupport packs it.
        let raw = (32i64 << 48) | (15 << 16) | 6094;
        assert_eq!(AdapterIds::driver_version(raw), "32.0.15.6094");
        assert_eq!(
            AdapterIds::driver_version(-1),
            "65535.65535.65535.65535",
            "the top bit is a version bit, not a sign"
        );
    }

    #[test]
    fn a_line_round_trips_and_other_output_is_skipped() {
        let out = format!(
            "noise from a driver\n{}\n{MARKER}{{\"form\":{{\"form\":\"copy_re\n{}",
            Line::Pair(pair()).render(),
            Line::Done.render()
        );
        let said = parse(&out);
        assert_eq!(said.pair, Some(pair()));
        assert!(said.forms.is_empty(), "a line cut short is skipped");
        assert!(said.done);
    }

    #[test]
    fn a_child_that_ran_to_its_end_leaves_what_it_proved() {
        let out = lines(&[
            Line::Pair(pair()),
            proven(Form::CopyReadback),
            proven(Form::CrossAdapter("h264_nvenc".into())),
            Line::Form {
                form: Form::CrossAdapter("av1_nvenc".into()),
                verdict: Verdict::Refused("it opened on CPU frames".into()),
                ms: 9,
            },
            proven(Form::CrossAdapter("hevc_nvenc".into())),
            Line::Done,
        ]);
        let folded = fold(&run(Ended::Clean, &out, None), &key(), &cells(), 7, None);
        assert_eq!(
            folded.state,
            "refused:cross_adapter:av1_nvenc:it opened on CPU frames"
        );
        let file = stored(folded);
        assert_eq!(file.key, key());
        let v = verdicts(&file);
        assert_eq!(v.copy_readback, Verdict::Proven);
        assert_eq!(v.cross_adapter["h264_nvenc"], Verdict::Proven);
        assert_eq!(
            v.cross_adapter["av1_nvenc"],
            Verdict::Refused("it opened on CPU frames".into())
        );
        assert_eq!((file.decided_at_unix, file.child_ms), (7, 1234));
        let all = fold(
            &run(Ended::Clean, &all_proven(&pair(), &cells()), None),
            &key(),
            &cells(),
            7,
            None,
        );
        assert_eq!(all.state, "proven");
    }

    fn could_not_try_at_duplicate() -> ChildRun {
        let out = lines(&[
            Line::Pair(pair()),
            Line::could_not_try("duplicate", "0x887A0022 (DuplicateOutput)"),
            Line::Done,
        ]);
        run(Ended::Clean, &out, Some("gpu-cross:duplicate"))
    }

    /// A3 item 1, red first: two `could_not_try`s under a key cache nothing,
    /// the third caches it until the key changes, and a new key asks again.
    #[test]
    fn the_third_could_not_try_under_a_key_caches_it_and_a_new_key_asks_again() {
        let state = "could_not_try:duplicate:0x887A0022 (DuplicateOutput)";
        let first = fold(&could_not_try_at_duplicate(), &key(), &cells(), 7, None);
        assert_eq!(first.state, state, "it names the step and the HRESULT");
        let first = stored(first);
        assert_eq!(
            (
                first.could_not_try,
                &first.could_not_try_cached,
                &first.verdict
            ),
            (1, &None, &None)
        );
        assert!(needs_run(Some(&first), &key(), &cells()), "one: ask again");
        let second = stored(fold(
            &could_not_try_at_duplicate(),
            &key(),
            &cells(),
            8,
            Some(&first),
        ));
        assert_eq!(
            (second.could_not_try, &second.could_not_try_cached),
            (2, &None)
        );
        assert!(needs_run(Some(&second), &key(), &cells()), "two: ask again");
        let third = fold(
            &could_not_try_at_duplicate(),
            &key(),
            &cells(),
            9,
            Some(&second),
        );
        assert_eq!(third.state, state);
        let third = stored(third);
        assert_eq!(third.could_not_try, 3);
        assert!(
            !needs_run(Some(&third), &key(), &cells()),
            "the third is cached"
        );
        assert_eq!(
            cached_state(&third),
            "cached:could_not_try:duplicate:0x887A0022 (DuplicateOutput)"
        );
        let mut next = key();
        next.os = "26300.2".into();
        assert!(
            needs_run(Some(&third), &next, &cells()),
            "a new key asks again"
        );
        let again = stored(fold(
            &could_not_try_at_duplicate(),
            &next,
            &cells(),
            10,
            Some(&third),
        ));
        assert_eq!(
            (again.could_not_try, &again.could_not_try_cached),
            (1, &None),
            "a key change resets the count"
        );
        // A verdict decided later sets the count back.
        let proven = stored(fold(
            &run(Ended::Clean, &all_proven(&pair(), &cells()), None),
            &next,
            &cells(),
            11,
            Some(&again),
        ));
        assert_eq!((proven.could_not_try, proven.killed), (0, 0));
    }

    /// A count never takes a verdict away: a cell the `gpu` phase proved since
    /// asks again, and a `could_not_try` there keeps what was proven.
    #[test]
    fn a_could_not_try_keeps_the_verdict_on_disk() {
        let one = vec!["h264_nvenc".to_string()];
        let before = stored(fold(
            &run(Ended::Clean, &all_proven(&pair(), &one), None),
            &key(),
            &one,
            7,
            None,
        ));
        assert!(needs_run(Some(&before), &key(), &cells()));
        let after = stored(fold(
            &could_not_try_at_duplicate(),
            &key(),
            &cells(),
            8,
            Some(&before),
        ));
        assert_eq!(after.verdict, before.verdict);
        assert_eq!(after.could_not_try, 1);
    }

    /// A1 item 4 and A3 item 1: the child proves on `Default` only; on
    /// `Winlogon` it could not try, which caches nothing and counts toward
    /// nothing, because waiting is not a try.
    #[test]
    fn a_child_on_winlogon_could_not_try_and_counts_nothing() {
        assert_eq!(desktop_allows("Default"), Ok(()));
        assert_eq!(desktop_allows("default"), Ok(()));
        let why = desktop_allows("Winlogon").unwrap_err();
        assert_eq!(why, "the input desktop is Winlogon, not Default");
        let out = lines(&[Line::could_not_try(DESKTOP_STEP, why), Line::Done]);
        let mut previous = None;
        for _ in 0..COULD_NOT_TRY_BEFORE_CACHED + 1 {
            let folded = fold(
                &run(Ended::Clean, &out, None),
                &key(),
                &cells(),
                7,
                previous.as_ref(),
            );
            assert_eq!(
                folded,
                Folded::nothing("could_not_try:desktop:the input desktop is Winlogon, not Default")
            );
            previous = folded.store;
        }
    }

    #[test]
    fn a_pair_that_moved_is_a_could_not_try() {
        let mut moved = pair();
        moved.panel.vendor = 0x8086;
        let out = lines(&[Line::Pair(moved), proven(Form::CopyReadback), Line::Done]);
        let folded = fold(&run(Ended::Clean, &out, None), &key(), &cells(), 7, None);
        assert_eq!(
            folded.state,
            "could_not_try:pair:the child found another pair of adapters"
        );
        let file = stored(folded);
        assert_eq!((file.could_not_try, &file.verdict), (1, &None));
    }

    #[test]
    fn a_run_out_of_time_refuses_what_it_left_at_its_step() {
        let out = lines(&[Line::Pair(pair()), proven(Form::CopyReadback)]);
        let folded = fold(
            &run(Ended::OutOfTime, &out, Some("gpu-cross:carry")),
            &key(),
            &cells(),
            7,
            None,
        );
        let file = stored(folded);
        let v = verdicts(&file);
        assert_eq!(v.copy_readback, Verdict::Proven, "what it printed stands");
        assert_eq!(
            v.cross_adapter["hevc_nvenc"],
            Verdict::Refused("timeout at carry".into())
        );
    }

    /// A2 item 3: two kills cache no verdict, the third caches `refused:
    /// killed`, and a new key asks again.
    #[test]
    fn the_third_kill_under_a_key_refuses_and_a_new_key_asks_again() {
        let out = lines(&[Line::Pair(pair())]);
        let killed = || {
            run(
                Ended::Killed("exit code: 1".into()),
                &out,
                Some("gpu-cross:carry"),
            )
        };
        let first = fold(&killed(), &key(), &cells(), 7, None);
        assert_eq!(first.state, "killed");
        let first = stored(first);
        assert_eq!((first.killed, first.verdict.is_none()), (1, true));
        assert!(
            needs_run(Some(&first), &key(), &cells()),
            "one kill: ask again"
        );
        let second = stored(fold(&killed(), &key(), &cells(), 8, Some(&first)));
        assert_eq!((second.killed, second.verdict.is_none()), (2, true));
        assert!(
            needs_run(Some(&second), &key(), &cells()),
            "two kills: ask again"
        );
        let third = fold(&killed(), &key(), &cells(), 9, Some(&second));
        assert_eq!(third.state, "refused:copy_readback:killed");
        let third = stored(third);
        assert_eq!(
            verdicts(&third).cross_adapter["h264_nvenc"],
            Verdict::Refused("killed".into())
        );
        assert!(
            !needs_run(Some(&third), &key(), &cells()),
            "the third decides"
        );
        assert_eq!(third.killed, 0, "a decided verdict sets the count back");
        let mut next = key();
        next.build = "0.4.244/1/2".into();
        assert!(
            needs_run(Some(&third), &next, &cells()),
            "a new key asks again"
        );
        let again = stored(fold(&killed(), &next, &cells(), 10, Some(&second)));
        assert_eq!(again.killed, 1, "a key change resets the count");
    }

    /// A3 item 4, red first: our own kill at a session's end is `stopped`,
    /// never `killed`, and it counts toward neither bound. Nor does a child that
    /// never started.
    #[test]
    fn a_session_that_ended_first_or_a_child_that_never_started_counts_nothing() {
        let counted = CrossFile {
            version: FORMAT_VERSION,
            key: key(),
            source: Source::Duplicate,
            decided_at_unix: 7,
            child_ms: 9,
            killed: 0,
            could_not_try: 0,
            could_not_try_cached: None,
            verdict: None,
        };
        let out = lines(&[Line::Pair(pair()), proven(Form::CopyReadback)]);
        for _ in 0..KILLS_BEFORE_REFUSED.max(COULD_NOT_TRY_BEFORE_CACHED) {
            let stopped = fold(
                &run(Ended::Stopped, &out, Some("gpu-cross:carry")),
                &key(),
                &cells(),
                8,
                Some(&counted),
            );
            assert_eq!(stopped, Folded::nothing("stopped"), "both counts stay 0");
        }
        let none = fold(
            &run(Ended::NotSpawned("access denied".into()), "", None),
            &key(),
            &cells(),
            8,
            Some(&counted),
        );
        assert_eq!(none, Folded::nothing("could_not_try:spawn:access denied"));
    }

    #[test]
    fn a_host_with_one_adapter_proves_the_readback_alone() {
        let mut one = key();
        one.pair.encoder = None;
        let out = all_proven(&one.pair, &[]);
        let file = stored(fold(
            &run(Ended::Clean, &out, None),
            &one,
            &cells(),
            7,
            None,
        ));
        assert!(verdicts(&file).cross_adapter.is_empty());
        assert!(!needs_run(Some(&file), &one, &cells()));
    }

    #[test]
    fn a_cell_proven_since_asks_again() {
        let one = vec!["h264_nvenc".to_string()];
        let out = all_proven(&pair(), &one);
        let file = stored(fold(&run(Ended::Clean, &out, None), &key(), &one, 7, None));
        assert!(!needs_run(Some(&file), &key(), &one));
        assert!(needs_run(Some(&file), &key(), &cells()));
    }

    #[test]
    fn a_stand_in_verdict_is_never_a_sessions() {
        let out = all_proven(&pair(), &cells());
        let mut stand_in = run(Ended::Clean, &out, None);
        stand_in.source = Source::StandIn;
        let file = stored(fold(&stand_in, &key(), &cells(), 7, None));
        assert_eq!(file.source, Source::StandIn);
        assert!(needs_run(Some(&file), &key(), &cells()));
    }

    /// neo16's shape: the Radeon owns the panel, the RTX 5090 is listed after
    /// it, and WARP last. `boot` moves every LUID, as a reboot does.
    fn neo16(boot: i64, nvidia_driver: i64) -> Vec<Seen> {
        vec![
            Seen {
                vendor: 0x1002,
                device: 0x1681,
                subsys: 0x8b2c_103c,
                driver: (32 << 48) | (21043 << 16) | 1,
                luid: boot * 100 + 1,
                software: false,
                owns_panel: true,
            },
            Seen {
                vendor: NVIDIA,
                device: 0x2b85,
                subsys: 0x8b2c_103c,
                driver: nvidia_driver,
                luid: boot * 100 + 2,
                software: false,
                owns_panel: false,
            },
            Seen {
                vendor: 0x1414,
                device: 0x8c,
                subsys: 0,
                driver: 0,
                luid: boot * 100 + 3,
                software: true,
                owns_panel: false,
            },
        ]
    }

    const NV_DRIVER: i64 = (32 << 48) | (15 << 16) | 6094;
    const NV_DRIVER_NEXT: i64 = (32 << 48) | (15 << 16) | 6118;
    const OS: &str = "26300.1";
    const OS_NEXT: &str = "26300.2";

    fn key_on(seen: &[Seen], os: &str) -> CrossKey {
        CrossKey {
            build: "0.4.243/1/2".into(),
            os: os.into(),
            pair: pair_from(seen).expect("a pair"),
        }
    }

    /// What the trigger does with an enumeration: the key for this boot, and
    /// whether the child must run against the verdict on disk.
    fn asks(seen: &[Seen], os: &str, path: &Path) -> bool {
        needs_run(load(path).as_ref(), &key_on(seen, os), &cells())
    }

    /// The verdict a child leaves on `seen`'s boot, stored at `path`.
    fn proven_on(seen: &[Seen], path: &Path) {
        let key = key_on(seen, OS);
        let out = all_proven(&key.pair, &cells());
        let file = stored(fold(
            &run(Ended::Clean, &out, None),
            &key,
            &cells(),
            7,
            None,
        ));
        store(path, &file).unwrap();
    }

    /// R17 PR 1, red first: a verdict cached before a reboot holds after it,
    /// under new LUIDs.
    #[test]
    fn a_verdict_cached_before_a_reboot_holds_after_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert!(
            asks(&neo16(1, NV_DRIVER), OS, &path),
            "no verdict yet: the child runs"
        );
        proven_on(&neo16(1, NV_DRIVER), &path);
        assert!(
            !asks(&neo16(1, NV_DRIVER), OS, &path),
            "the same boot: cached"
        );
        let rebooted = neo16(2, NV_DRIVER);
        assert_ne!(rebooted[0].luid, neo16(1, NV_DRIVER)[0].luid);
        assert!(
            !asks(&rebooted, OS, &path),
            "a reboot moved every LUID and nothing else: the verdict holds"
        );
    }

    /// R17 PR 1, red first: a driver version change asks again.
    #[test]
    fn a_driver_version_change_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        proven_on(&neo16(1, NV_DRIVER), &path);
        assert!(
            !asks(&neo16(1, NV_DRIVER), OS, &path),
            "the control: cached"
        );
        assert!(
            asks(&neo16(1, NV_DRIVER_NEXT), OS, &path),
            "the NVIDIA driver moved: the child runs again"
        );
        let mut radeon_update = neo16(1, NV_DRIVER);
        radeon_update[0].driver += 1;
        assert!(
            asks(&radeon_update, OS, &path),
            "the panel's driver moved too"
        );
    }

    /// A1 item 3, red first: the same ids under a new update revision miss.
    #[test]
    fn an_os_update_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        proven_on(&neo16(1, NV_DRIVER), &path);
        assert!(
            !asks(&neo16(1, NV_DRIVER), OS, &path),
            "the control: cached"
        );
        assert!(
            asks(&neo16(1, NV_DRIVER), OS_NEXT, &path),
            "the same adapters and drivers under a new UBR: the child runs again"
        );
    }

    #[test]
    fn the_pair_is_the_panels_adapter_and_the_first_nvidia_one() {
        let pair = pair_from(&neo16(1, NV_DRIVER)).unwrap();
        assert_eq!(pair.panel.vendor, 0x1002);
        assert_eq!(pair.encoder.as_ref().map(|e| e.vendor), Some(NVIDIA));
        // The panel on the NVIDIA adapter: one adapter, no carry.
        let mut on_nvidia = neo16(1, NV_DRIVER);
        on_nvidia[0].owns_panel = false;
        on_nvidia[1].owns_panel = true;
        let pair = pair_from(&on_nvidia).unwrap();
        assert_eq!((pair.panel.vendor, pair.encoder), (NVIDIA, None));
        // WARP owns nothing a session duplicates.
        let mut warp_only = neo16(1, NV_DRIVER);
        warp_only[0].owns_panel = false;
        warp_only[2].owns_panel = true;
        assert_eq!(pair_from(&warp_only), None);
    }

    #[test]
    fn the_file_round_trips_on_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        assert_eq!(load(&path), None, "no file, no verdict");
        let out = all_proven(&pair(), &[]);
        let file = stored(fold(&run(Ended::Clean, &out, None), &key(), &[], 7, None));
        store(&path, &file).unwrap();
        assert_eq!(load(&path), Some(file.clone()));
        assert_eq!(cached_state(&file), "cached:proven");
        std::fs::write(&path, b"{ not json").unwrap();
        assert_eq!(load(&path), None, "an unreadable file reads as none");
    }
}
