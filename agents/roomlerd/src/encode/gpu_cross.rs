// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17: the `gpu-cross` probe phase's verdict. It says what the child
//! proved, for which pair of adapters, and where that is kept.
//!
//! The child (`system_context::gpu_cross`) duplicates the panel's output and
//! takes one frame: within 5 s, the first that can tell a copy from none
//! ([`pick`], #4921). It proves two forms on that frame, each compared byte for
//! byte with D3D11's copy and `Map` of the same frame:
//!
//! | Form | Proven when |
//! |---|---|
//! | `copy_readback` | the panel adapter's COPY queue reads the frame back to the CPU unchanged |
//! | `cross_adapter`, one per NVENC cell | the frame crosses the heap to a landing texture on the NVIDIA adapter unchanged, and that cell takes landed frames as its GPU input and encodes them |
//!
//! The SYSTEM-context DXGI arm reads `copy_readback`'s verdict to choose its CPU
//! readback (`system_context::copy_readback`, R17 PR 2): at its open, and again when this
//! process stores a verdict ([`stored`]). `cross_adapter`'s is read the same way
//! by the route that lands the arm's frames on NVENC's adapter
//! (`system_context::cross_adapter`, R17 PR 3, [`cross_adapter_route`]), and by
//! an encoder opening its GPU input on a landed device, for its own cell
//! ([`cross_adapter_cell_proven`]). A session runs the child when its switches
//! ask for the proof ([`trigger`]).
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
//! | could not try (`could_not_try:<step>:<why>`): a desktop it could not bind (`bind`), no hardware adapter owns the panel or another pair than the key's, no duplication, no frame, a desktop that is not BGRA8, or no frame in 5 s that could tell a copy (`reference`, naming the frames seen) | a count under the key: the third caches `could_not_try:<step>:<why>` until the key changes |
//! | could not try because the input desktop is not `Default` | nothing, and no count: waiting is not a try |
//! | was stopped because its session ended first | nothing, and no count |
//! | died any other way (a security product's kill, an OOM kill) | a count under the key: the third such death caches every form it left `refused: killed` |
//! | never started | nothing, and no count |
//!
//! No child runs when the worker itself finds no pair: its session shows
//! `could_not_try:pair:<why>`, and nothing is counted ([`trigger`]).
//!
//! The two counts are kept apart, and a decided verdict sets both back to 0.
//! Without them, a host whose duplication never opens, or whose security
//! product kills the child, would start a child at every consented session.

// Read only by the phase, which only a build with the SYSTEM-context arm runs:
// the lint is off in every other build but a test's.
#![cfg_attr(
    not(any(
        test,
        all(
            target_os = "windows",
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture"
        )
    )),
    allow(dead_code)
)]

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// #4921: the frame the child proves on.
pub(crate) mod pick;
/// D19 = C: when a session runs the child.
pub(crate) mod trigger;

/// Marks each line the child prints for the parent.
pub(crate) const MARKER: &str = "ROOMLER_CAPS_CROSS:";
/// `ROOMLERD_CAPS_PHASE`'s value for this phase.
pub(crate) const PHASE: &str = "gpu-cross";
/// The child's inputs, as ONE variable it reads once: a JSON object
/// (`caps::cross::Input`) of the NVENC cells whose `cross_adapter` form it
/// proves (those the `gpu` phase proved) and, from the diagnostic only, its
/// `source` (`stand-in`: a texture of its own instead of a duplicated frame,
/// [`Source::StandIn`]) and its planted `fault` (`<step>`: it aborts as it
/// starts that step). The parent builds it from the cells and its knobs, and
/// only the diagnostic sets a knob. Every `caps-probe` spawn removes the
/// variable unless its caller names it (`caps::child::child_command`), so a
/// service whose environment carries one plants nothing: a fault or a
/// stand-in reaches a child only from the diagnostic, never from the
/// daemon's trigger.
pub(crate) const INPUT_ENV: &str = "ROOMLERD_CAPS_CROSS_INPUT";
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
/// The step a `could_not_try` names when the input desktop is not `Default`
/// ([`Unbound::could_not_try`]). It is a wait, not a try, and counts toward
/// nothing.
pub(crate) const DESKTOP_STEP: &str = "desktop";
/// The step a `could_not_try` names when the child's thread could not be bound
/// to the input desktop for any other reason ([`Unbound::could_not_try`]). It
/// is counted, as every step but the desktop's wait is.
pub(crate) const BIND_STEP: &str = "bind";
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
    } else if name.is_empty() {
        Err("the input desktop's name read empty".into())
    } else {
        Err(format!("the input desktop is {name}, not Default"))
    }
}

/// Why the child's thread is not bound to `Default`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Unbound {
    /// Bound, to an input desktop that is not `Default`: [`desktop_allows`]'s
    /// why.
    NotDefault(String),
    /// `OpenInputDesktop` refused this process.
    Denied,
    /// Any other error: attaching to `WinSta0`, opening the input desktop,
    /// binding the thread to it, or reading its name.
    Failed(String),
}

impl Unbound {
    /// The `could_not_try` this names, `(step, why)`. Only a desktop that is
    /// not `Default` is a wait ([`DESKTOP_STEP`]): bound and named so, or
    /// refused to a process that is not SYSTEM, as an administrator's
    /// diagnostic is on the secure desktop. SYSTEM is refused no input
    /// desktop, so its refusal, like every other error, is a try
    /// ([`BIND_STEP`]): counted, or a child that can never bind would run at
    /// every consented session.
    pub(crate) fn could_not_try(&self, system: bool) -> (&'static str, String) {
        match self {
            Unbound::NotDefault(why) => (DESKTOP_STEP, why.clone()),
            Unbound::Denied if system => (BIND_STEP, "OpenInputDesktop refused SYSTEM".into()),
            Unbound::Denied => (
                DESKTOP_STEP,
                "OpenInputDesktop refused this process, which is not SYSTEM: a secure desktop"
                    .into(),
            ),
            Unbound::Failed(why) => (BIND_STEP, why.clone()),
        }
    }
}

/// Where the name of the desktop the child's thread is bound to leaves it:
/// `Default` goes on, another name is a wait, and an empty name is a read
/// that failed.
pub(crate) fn bound_to(name: &str) -> Result<(), Unbound> {
    match desktop_allows(name) {
        Ok(()) => Ok(()),
        Err(why) if name.is_empty() => Err(Unbound::Failed(why)),
        Err(why) => Err(Unbound::NotDefault(why)),
    }
}

/// Whether `reference`, D3D11's copy of the frame (BGRA rows, packed), can
/// tell a copy from no copy. Every destination starts zeroed, so a copy that
/// wrote nothing matches a frame of zeros, and one that read the wrong rows
/// matches a frame of any one colour. Two pixels that differ are the least a
/// byte-for-byte proof needs.
pub(crate) fn tells_a_copy(reference: &[u8]) -> bool {
    let mut pixels = reference.chunks_exact(4);
    pixels
        .next()
        .is_some_and(|first| pixels.any(|pixel| pixel != first))
}

/// The stand-in texture's bytes: BGRA rows of `width` pixels, no two rows alike.
pub(crate) fn stand_in_pattern(width: u32, height: u32) -> Vec<u8> {
    (0..height)
        .flat_map(|y| {
            (0..width).flat_map(move |x| {
                let v = (x ^ y.wrapping_mul(7)) as u8;
                [v, y as u8, (x >> 3) as u8, 0xff]
            })
        })
        .collect()
}

/// The NVENC cells a run carries the frame to: those the `gpu` phase proved,
/// less any the denylist now refuses in 4:2:0, the form the child opens: the
/// operator's list, and what this process `learned` (#3267). A cell learned
/// while a session was live is still in the proven list. The child opens
/// whatever it is handed, so the process that hands it the cells reads the
/// list (`encoder-cells` §3).
pub(crate) fn cells_to_prove(
    proven: Vec<String>,
    learned: &[super::cells::LearnedDeny],
) -> Vec<String> {
    use roomler_ai_remote_control::models::ChromaFormat;
    let deny = super::cells::denied_with(learned);
    proven
        .into_iter()
        .filter(|cell| !super::cells::cell_denied(&deny, cell, ChromaFormat::Yuv420))
        .collect()
}

/// A cell is opened and fed at even sides, as NVENC's GPU input refuses an odd
/// side. Its verdict covers no odd native size; PR 3 decides how one is fed.
pub(crate) fn even_dims(width: u32, height: u32) -> (u32, u32) {
    (width & !1, height & !1)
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
    /// #4921: the frames the child took to find the one it proves on, said
    /// once it kept one or gave up ([`pick::pick`]).
    Frames(pick::Frames),
    /// A form decided, and how long its copies took.
    Form {
        form: Form,
        verdict: Verdict,
        ms: u64,
    },
    /// Nothing could be tried, at `step` (one of [`STEPS`], `pair`, [`BIND_STEP`]
    /// or [`DESKTOP_STEP`]), for `why`: an HRESULT as `0x887A0022 (<call>)`, or
    /// words. Counted under the key ([`COULD_NOT_TRY_BEFORE_CACHED`]), the
    /// desktop's wait left out.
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
    /// The planted fault's step ([`INPUT_ENV`]'s `fault`), read in the child only.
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
    /// The frames the child took (#4921), for the trigger's log line.
    pub(crate) frames: Option<pick::Frames>,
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
            Ok(Line::Frames(frames)) => {
                said.frames.get_or_insert(frames);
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
    // What the last file under this key holds, carried into the next one. A
    // count keeps the verdict on disk as it is. A run that decides replaces it
    // with what it printed, and refuses every form it did not print, one the
    // last verdict proved included: an early death refuses, the safe way.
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
    super::caps_cache::write_atomic(path, &json)?;
    STORED.fetch_add(1, Ordering::AcqRel);
    Ok(())
}

/// How many verdicts this process has written ([`store`]).
static STORED: AtomicU64 = AtomicU64::new(0);

/// How many verdicts this process has written. A capture on `Map` with
/// `copy_readback` on reads this once a frame, and reads the file again only
/// when it moves: D19's C1 move, with no reopen. The child's verdict is written
/// by its session's trigger in the same SYSTEM worker process as the capture.
pub(crate) fn stored() -> u64 {
    STORED.load(Ordering::Acquire)
}

/// Whether `file` proves `copy_readback` under `key`: `Ok` when it does, else
/// why not, in the words a capture's line and its session's ladder use:
/// `no_verdict` (no file, another format, a stand-in's, or only counts),
/// `stale_key`, `refused:<why>` or `could_not_try:<step>:<why>`.
pub(crate) fn copy_readback_proven(file: Option<&CrossFile>, key: &CrossKey) -> Result<(), String> {
    match &decided(file, |k| k == key)?.copy_readback {
        Verdict::Proven => Ok(()),
        Verdict::Refused(why) => Err(format!("refused:{why}")),
    }
}

/// The verdicts `file` holds, when it is a duplicated frame's under a key that
/// `key_holds`; else why not, in [`copy_readback_proven`]'s words.
fn decided(
    file: Option<&CrossFile>,
    key_holds: impl FnOnce(&CrossKey) -> bool,
) -> Result<&Verdicts, String> {
    let Some(file) = file else {
        return Err("no_verdict".into());
    };
    if file.version != FORMAT_VERSION || file.source != Source::Duplicate {
        return Err("no_verdict".into());
    }
    if !key_holds(&file.key) {
        return Err("stale_key".into());
    }
    match (&file.verdict, &file.could_not_try_cached) {
        (Some(v), _) => Ok(v),
        (None, Some(why)) => Err(format!("could_not_try:{why}")),
        (None, None) => Err("no_verdict".into()),
    }
}

/// FR-135 R17 PR 3 — the key's digest: SHA-256 of its JSON, in hex. The device
/// a route lands its frames on carries it (`capture::gpu_frame::mark_landed`),
/// so the encoder opening there reads a cell's verdict under the key that route
/// was proven under, and under no other.
pub(crate) fn key_digest(key: &CrossKey) -> String {
    use sha2::{Digest, Sha256};
    // A struct of strings and numbers: serialising it cannot fail.
    let json = serde_json::to_vec(key).unwrap_or_default();
    hex::encode(Sha256::digest(&json))
}

/// FR-135 R17 PR 3 — whether `file` proves the route under `key`: a duplicated
/// frame crossed to a texture on the NVIDIA adapter unchanged, and at least one
/// NVENC cell took landed frames (its `cross_adapter` proven). `Ok` with the
/// key's digest, the mark the landing device gets; else why not, in
/// [`copy_readback_proven`]'s words, or `no_cell` (no NVENC cell was tried).
pub(crate) fn cross_adapter_route(
    file: Option<&CrossFile>,
    key: &CrossKey,
) -> Result<String, String> {
    let verdicts = decided(file, |k| k == key)?;
    if verdicts
        .cross_adapter
        .values()
        .any(|v| *v == Verdict::Proven)
    {
        return Ok(key_digest(key));
    }
    match verdicts.cross_adapter.values().find_map(|v| match v {
        Verdict::Refused(why) => Some(why),
        Verdict::Proven => None,
    }) {
        Some(why) => Err(format!("refused:{why}")),
        None => Err("no_cell".into()),
    }
}

/// FR-135 R17 PR 3 — a GPU input's gate on a landed device (`gpu_input::plan`,
/// which only an FFmpeg build has): `cell`'s own `cross_adapter` verdict in
/// `file`, under the key the device's `digest` names. Without it: `unproven`.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn cross_adapter_cell_proven(
    file: Option<&CrossFile>,
    digest: &str,
    cell: &str,
) -> Result<(), String> {
    match decided(file, |k| key_digest(k) == digest)?
        .cross_adapter
        .get(cell)
    {
        Some(Verdict::Proven) => Ok(()),
        Some(Verdict::Refused(why)) => Err(format!("refused:{why}")),
        None => Err("no_cell".into()),
    }
}

/// FR-135 R17 PR 3 — the verdict on disk now ([`path`], [`load`]), as an
/// encoder opening on a landed device reads it.
// Read by the GPU input's gate and by the SYSTEM arm's route
// (`cross_adapter_proof`). A test build with neither reads it nowhere, so the
// lint is off in every build without the GPU input.
#[cfg_attr(
    not(all(
        target_os = "windows",
        feature = "ffmpeg-encoder",
        any(feature = "mf-encoder", feature = "wgc-capture")
    )),
    allow(dead_code)
)]
pub(crate) fn load_current() -> Option<CrossFile> {
    #[cfg(test)]
    if let Some(file) = TEST_FILE.with(|f| f.borrow().clone()) {
        return file;
    }
    path().and_then(|p| load(&p))
}

#[cfg(test)]
thread_local! {
    /// A test's own verdict on disk, for its thread only ([`with_file`]).
    static TEST_FILE: std::cell::RefCell<Option<Option<CrossFile>>> =
        const { std::cell::RefCell::new(None) };
}

/// Run `f` with `file` as the verdict on disk on this thread ([`load_current`]),
/// for the GPU input's tests, its only callers.
#[cfg(all(
    test,
    target_os = "windows",
    feature = "ffmpeg-encoder",
    any(feature = "mf-encoder", feature = "wgc-capture")
))]
pub(crate) fn with_file<T>(file: Option<CrossFile>, f: impl FnOnce() -> T) -> T {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_FILE.with(|f| *f.borrow_mut() = None);
        }
    }
    TEST_FILE.with(|f| *f.borrow_mut() = Some(file));
    let _reset = Reset;
    f()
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

    /// F1, red first: only a desktop that is not `Default` is a wait: bound and
    /// named so, or refused to a process that is not SYSTEM, which is what an
    /// administrator's diagnostic meets on the secure desktop. Every other error
    /// while binding is `bind`, a try that counts.
    #[test]
    fn only_a_desktop_that_is_not_default_waits() {
        assert_eq!(bound_to("Default"), Ok(()));
        let winlogon = bound_to("Winlogon").unwrap_err();
        assert_eq!(
            winlogon,
            Unbound::NotDefault("the input desktop is Winlogon, not Default".into())
        );
        for system in [true, false] {
            assert_eq!(
                winlogon.could_not_try(system).0,
                DESKTOP_STEP,
                "system={system}"
            );
        }
        assert_eq!(
            Unbound::Denied.could_not_try(false).0,
            DESKTOP_STEP,
            "a diagnostic refused the secure desktop waits"
        );
        assert_eq!(
            Unbound::Denied.could_not_try(true),
            (BIND_STEP, "OpenInputDesktop refused SYSTEM".to_string()),
            "SYSTEM is refused no desktop"
        );
        for failed in [
            "WinSta0: OpenWindowStationW(\"WinSta0\") failed: win32 error 5",
            "the input desktop: SetThreadDesktop failed (err 170)",
            "the input desktop's name: GetThreadDesktop failed (err 6)",
        ] {
            for system in [true, false] {
                assert_eq!(
                    Unbound::Failed(failed.into()).could_not_try(system),
                    (BIND_STEP, failed.to_string()),
                    "system={system}"
                );
            }
        }
        assert_eq!(
            bound_to("").unwrap_err().could_not_try(true),
            (BIND_STEP, "the input desktop's name read empty".to_string()),
            "an empty name is a read that failed"
        );
    }

    /// F1, red first: a desktop the child could not bind is a try. Three under
    /// one key cache it until the key changes, as every other `could_not_try`.
    #[test]
    fn the_third_child_that_could_not_bind_caches_it() {
        let why = "the input desktop: SetThreadDesktop failed (err 170)";
        let (step, why) = Unbound::Failed(why.into()).could_not_try(true);
        let out = lines(&[Line::could_not_try(step, why), Line::Done]);
        let state = "could_not_try:bind:the input desktop: SetThreadDesktop failed (err 170)";
        let mut previous: Option<CrossFile> = None;
        for count in 1..=COULD_NOT_TRY_BEFORE_CACHED {
            let folded = fold(
                &run(Ended::Clean, &out, None),
                &key(),
                &cells(),
                7,
                previous.as_ref(),
            );
            assert!(
                folded.store.is_some(),
                "run {count} stored nothing: {}",
                folded.state
            );
            assert_eq!(folded.state, state);
            let file = stored(folded);
            assert_eq!(file.could_not_try, count);
            previous = Some(file);
        }
        let third = previous.expect("three runs");
        assert_eq!(cached_state(&third), format!("cached:{state}"));
        assert!(
            !needs_run(Some(&third), &key(), &cells()),
            "no child again under this key"
        );
    }

    /// F2, red first: a frame whose every pixel is the same cannot tell a copy
    /// from no copy, since every destination starts zeroed.
    #[test]
    fn only_a_frame_of_two_colours_can_tell_a_copy_from_none() {
        assert!(
            !tells_a_copy(&[0u8; 64 * 4]),
            "all zero, as every destination starts"
        );
        assert!(
            !tells_a_copy(&[0x10, 0x20, 0x30, 0xff].repeat(64)),
            "one colour"
        );
        assert!(!tells_a_copy(&[]), "no pixel at all");
        assert!(
            tells_a_copy(&stand_in_pattern(1280, 720)),
            "the stand-in's pattern"
        );
        let mut last_alpha = [0u8; 64 * 4];
        last_alpha[64 * 4 - 1] = 0xff;
        assert!(tells_a_copy(&last_alpha), "one byte of the last pixel");
    }

    /// N2, red first: a cell the learned list denies is never handed to the
    /// child, which opens whatever it is handed (#3267: a process that opens
    /// encoders reads the same list). A 4:4:4 deny names a form it never opens.
    #[test]
    fn a_learned_denied_cell_is_not_handed_to_the_child() {
        use crate::encode::cells::LearnedDeny;
        use tunnel_core::env::test_env::Saved;
        let _guard = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _deny = Saved::cleared("ENCODER_CELLS_DENY");
        let _learned = Saved::cleared("ENCODER_CELLS_LEARNED");
        let learned = |cell: &str| LearnedDeny {
            cell: cell.into(),
            why: "fault (exit code: 0xc0000005)".into(),
            confirmed: true,
            timed_out: false,
        };
        assert_eq!(cells_to_prove(cells(), &[]), cells(), "nothing denied");
        assert_eq!(
            cells_to_prove(cells(), &[learned("h264_nvenc:yuv420")]),
            vec!["av1_nvenc".to_string(), "hevc_nvenc".to_string()]
        );
        assert_eq!(
            cells_to_prove(cells(), &[learned("h264_nvenc:yuv444")]),
            cells(),
            "a 4:4:4 deny"
        );
    }

    /// N3, red first: a cell opens and is fed at even sides, as NVENC's GPU
    /// input refuses an odd side; its verdict covers no odd native size.
    #[test]
    fn an_odd_panel_is_fed_at_even_dims() {
        assert_eq!(even_dims(1365, 767), (1364, 766));
        assert_eq!(even_dims(2560, 1600), (2560, 1600), "even sides stay");
    }

    /// The frames of a child that kept none: `pointer_only` passed over
    /// unread and the rest uniform, the first with both fields zero and the
    /// last presented, `accumulated` presents in it.
    fn none_could_tell(seen: u32, pointer_only: u32, accumulated: u32) -> pick::Frames {
        pick::Frames {
            seen,
            pointer_only,
            uniform: seen - pointer_only,
            kept: false,
            first: Some(pick::Offered {
                presented: false,
                accumulated: 0,
            }),
            last: Some(pick::Offered {
                presented: true,
                accumulated,
            }),
        }
    }

    /// F2, and #4921: the child's `could_not_try` when no frame in 5 s could
    /// tell a copy is counted as any other is, and it proves and refuses no
    /// form: the verdict on disk under the key stays as it was. Its `frames`
    /// line reaches the parent, for the trigger's log line.
    #[test]
    fn no_frame_that_could_tell_a_copy_is_counted_and_keeps_the_verdict_on_disk() {
        let before = stored(fold(
            &run(Ended::Clean, &all_proven(&pair(), &cells()), None),
            &key(),
            &cells(),
            7,
            None,
        ));
        let frames = none_could_tell(3, 1, 1);
        let (step, why) = frames.could_not_try(pick::FRAME_WAIT);
        let out = lines(&[
            Line::Pair(pair()),
            Line::Frames(frames.clone()),
            Line::could_not_try(step, why),
            Line::Done,
        ]);
        assert_eq!(parse(&out).frames, Some(frames), "the frames line");
        let folded = fold(
            &run(Ended::Clean, &out, None),
            &key(),
            &cells(),
            8,
            Some(&before),
        );
        assert_eq!(
            folded.state,
            "could_not_try:reference:no frame in 5 s could tell a copy: 3 seen, 1 pointer-only, \
             2 uniform; last: LastPresentTime!=0, AccumulatedFrames=1"
        );
        let after = stored(folded);
        assert_eq!(after.could_not_try, 1, "counted");
        assert_eq!(after.verdict, before.verdict, "no form proven or refused");
    }

    /// #4921: the third such `could_not_try` caches it, and the cached state
    /// fits `rc:media-plan`'s line whole, though 5 s of a 240 Hz pointer and a
    /// readback every `READ_GAP` name four-figure counts.
    #[test]
    fn the_cached_reference_could_not_try_fits_the_media_plan_s_line() {
        let frames = none_could_tell(1250, 1200, 120);
        let (step, why) = frames.could_not_try(pick::FRAME_WAIT);
        let out = lines(&[
            Line::Frames(frames),
            Line::could_not_try(step, why),
            Line::Done,
        ]);
        let mut previous: Option<CrossFile> = None;
        for _ in 0..COULD_NOT_TRY_BEFORE_CACHED {
            previous = Some(stored(fold(
                &run(Ended::Clean, &out, None),
                &key(),
                &cells(),
                7,
                previous.as_ref(),
            )));
        }
        let cached = cached_state(&previous.expect("three runs"));
        assert!(
            cached.starts_with(
                "cached:could_not_try:reference:no frame in 5 s could tell a copy: 1250 seen, \
                 1200 pointer-only, 50 uniform; last: "
            ),
            "{cached}"
        );
        assert!(cached.ends_with("AccumulatedFrames=120"), "{cached}");
        assert!(
            cached.chars().count() <= crate::media_plan::MAX_WHY,
            "{} characters: {cached}",
            cached.chars().count()
        );
    }

    /// A file with `copy_readback`'s verdict, under [`key`], from a duplicated
    /// frame.
    fn proof_file(copy_readback: Verdict) -> CrossFile {
        CrossFile {
            version: FORMAT_VERSION,
            key: key(),
            source: Source::Duplicate,
            decided_at_unix: 7,
            child_ms: 90,
            killed: 0,
            could_not_try: 0,
            could_not_try_cached: None,
            verdict: Some(Verdicts {
                copy_readback,
                cross_adapter: BTreeMap::new(),
            }),
        }
    }

    /// R17 PR 2, the capture's gate: only a verdict of this format, from a
    /// duplicated frame, under this very key, with `copy_readback` proven, lets
    /// the COPY queue read a session's frames. Anything else says why not, in
    /// the words the capture's line and the session's ladder carry.
    #[test]
    fn only_a_proof_under_this_key_opens_the_copy_queue() {
        let proven = proof_file(Verdict::Proven);
        assert_eq!(copy_readback_proven(Some(&proven), &key()), Ok(()));
        let no = |file: &CrossFile| copy_readback_proven(Some(file), &key()).unwrap_err();
        assert_eq!(
            copy_readback_proven(None, &key()).unwrap_err(),
            "no_verdict"
        );
        let updated = CrossKey {
            os: "26300.2".into(),
            ..key()
        };
        assert_eq!(
            copy_readback_proven(Some(&proven), &updated).unwrap_err(),
            "stale_key"
        );
        let refused = proof_file(Verdict::Refused("fence_late: at 0, waiting for 1".into()));
        assert_eq!(no(&refused), "refused:fence_late: at 0, waiting for 1");
        let stand_in = CrossFile {
            source: Source::StandIn,
            ..proven.clone()
        };
        assert_eq!(no(&stand_in), "no_verdict", "a stand-in proves no host");
        let other_format = CrossFile {
            version: FORMAT_VERSION + 1,
            ..proven.clone()
        };
        assert_eq!(no(&other_format), "no_verdict");
        let counted = CrossFile {
            verdict: None,
            could_not_try: 2,
            ..proven.clone()
        };
        assert_eq!(no(&counted), "no_verdict");
        let could_not = CrossFile {
            verdict: None,
            could_not_try: 3,
            could_not_try_cached: Some("duplicate:0x887A0022 (DuplicateOutput)".into()),
            ..proven.clone()
        };
        assert_eq!(
            no(&could_not),
            "could_not_try:duplicate:0x887A0022 (DuplicateOutput)"
        );
        // A cell's route refused leaves the readback's own verdict standing.
        let mut one_cell = proven.clone();
        if let Some(v) = one_cell.verdict.as_mut() {
            v.cross_adapter
                .insert("h264_nvenc".into(), Verdict::Refused("landing".into()));
        }
        assert_eq!(copy_readback_proven(Some(&one_cell), &key()), Ok(()));
    }

    /// R17 PR 2, D19's C1 move: every verdict this process writes moves the
    /// count a capture on `Map` reads once a frame.
    #[test]
    fn a_written_verdict_moves_the_count_a_capture_reads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        let before = super::stored();
        store(&path, &proof_file(Verdict::Proven)).unwrap();
        assert!(super::stored() > before);
        assert_eq!(
            copy_readback_proven(load(&path).as_ref(), &key()),
            Ok(()),
            "what a capture reads after the move"
        );
    }

    /// R17 PR 3 — a file under [`key`], from a duplicated frame, with
    /// `copy_readback` proven and `cross` as the cells' `cross_adapter` verdicts.
    pub(crate) fn route_file(cross: &[(&str, Verdict)]) -> CrossFile {
        let mut file = proof_file(Verdict::Proven);
        if let Some(v) = file.verdict.as_mut() {
            v.cross_adapter = cross
                .iter()
                .map(|(cell, verdict)| (cell.to_string(), verdict.clone()))
                .collect();
        }
        file
    }

    /// R17 PR 3, the route's gate: any NVENC cell's `cross_adapter` proven
    /// under this very key opens it, with the key's digest for the landing
    /// device's mark. Anything else says why not, in the readback's words.
    #[test]
    fn any_cell_s_proof_under_this_key_opens_the_route() {
        let refused = Verdict::Refused("encode: it opened on CPU frames".into());
        let file = route_file(&[
            ("av1_nvenc", refused.clone()),
            ("h264_nvenc", Verdict::Proven),
        ]);
        assert_eq!(
            cross_adapter_route(Some(&file), &key()),
            Ok(key_digest(&key()))
        );
        let none_proven = route_file(&[("av1_nvenc", refused.clone())]);
        assert_eq!(
            cross_adapter_route(Some(&none_proven), &key()).unwrap_err(),
            "refused:encode: it opened on CPU frames"
        );
        assert_eq!(
            cross_adapter_route(Some(&route_file(&[])), &key()).unwrap_err(),
            "no_cell"
        );
        assert_eq!(cross_adapter_route(None, &key()).unwrap_err(), "no_verdict");
        let updated = CrossKey {
            build: "0.4.244/1/2".into(),
            ..key()
        };
        assert_eq!(
            cross_adapter_route(Some(&file), &updated).unwrap_err(),
            "stale_key",
            "PR 1's child's verdict is not PR 3's build's"
        );
        let stand_in = CrossFile {
            source: Source::StandIn,
            ..file.clone()
        };
        assert_eq!(
            cross_adapter_route(Some(&stand_in), &key()).unwrap_err(),
            "no_verdict"
        );
    }

    /// R17 PR 3, the encoder's gate on a landed device: its own cell's verdict,
    /// under the key whose digest the device carries.
    #[test]
    fn a_landed_device_s_encoder_reads_its_own_cell_under_the_device_s_key() {
        let file = route_file(&[
            ("av1_nvenc", Verdict::Refused("encode: no frame".into())),
            ("h264_nvenc", Verdict::Proven),
        ]);
        let digest = key_digest(&key());
        assert_eq!(digest.len(), 64);
        assert_eq!(
            cross_adapter_cell_proven(Some(&file), &digest, "h264_nvenc"),
            Ok(())
        );
        assert_eq!(
            cross_adapter_cell_proven(Some(&file), &digest, "av1_nvenc").unwrap_err(),
            "refused:encode: no frame"
        );
        assert_eq!(
            cross_adapter_cell_proven(Some(&file), &digest, "hevc_nvenc").unwrap_err(),
            "no_cell"
        );
        let other = key_digest(&CrossKey {
            os: "26300.2".into(),
            ..key()
        });
        assert_ne!(other, digest);
        assert_eq!(
            cross_adapter_cell_proven(Some(&file), &other, "h264_nvenc").unwrap_err(),
            "stale_key",
            "a device marked under another key"
        );
        assert_eq!(
            cross_adapter_cell_proven(None, &digest, "h264_nvenc").unwrap_err(),
            "no_verdict"
        );
    }
}
