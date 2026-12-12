// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17 PR 3 — `cross_adapter`: the SYSTEM-context DXGI arm lands its
//! frames on NVENC's adapter, where the `gpu-cross` child proved that route on
//! this host.
//!
//! ## The class it serves
//!
//! A host whose panel sits on an adapter with no proven GPU-input cell of its
//! own (an AMD iGPU, or an Intel one without a QSV cell), and whose NVENC cells
//! are proven on another adapter, the first NVIDIA one ([`class`]). There every
//! cell refuses a GPU frame on the panel's adapter (`adapter_mismatch`), so
//! before this route a session read each frame back on the panel's adapter.
//!
//! ## Each frame, once the route is open
//!
//! ```text
//! acquire -> panel D3D11: ready(a) -> panel COPY: wait ready(a), surface -> buffer, signal crossed(c)
//!   -> CPU sees crossed(c) within FENCE_BOUND -> damage read, ReleaseFrame
//!   -> landing pool: take -> landing D3D11, locked: released(r)
//!   -> landing COPY: wait crossed(c) and released(r), buffer -> texture, signal landed(l)
//!   -> CPU sees landed(l) within FENCE_BOUND -> a smaller box scaled on the landing device
//!   -> a GPU frame on the landing device
//! ```
//!
//! The copies are `d3d12::Route` and `d3d12::land`, the ones the `gpu-cross`
//! child proves (its `carry`). `released` orders the landing copy after every
//! D3D11 read of the texture it writes that was given before its take: the
//! encoder's conversion, a frame's readback, the box scale. A D3D12 copy is not
//! ordered after D3D11 work, and the pool hands out its newest free texture
//! first.
//!
//! ## The gate
//!
//! | `cross_adapter` | `zero_copy` at the open | class | verdict under this boot's key | Frames |
//! |---|---|---|---|---|
//! | off (the default, or `rc_media_legacy`) | any | not read | not read | today's: no [`Home`] is made |
//! | on | off | not read | not read | today's |
//! | on | on | no | not read | today's, GPU frames on the panel's adapter included |
//! | on | on | yes | none yet, another key's, refused, a stand-in's | CPU frames (`Map`, or `copy_readback`) |
//! | on | on | yes | proven | landed |
//!
//! A session the route claims (the last two rows) never hands out a GPU frame
//! on the panel's adapter, before its verdict or after a refusal alike, and a
//! claim holds for the session's life. Before its verdict its encoder opens on
//! CPU frames (`cpu_frames`); the first landed frame moves it
//! (`encoder::follow_capture_device`'s `late`), one reopen and one key frame.
//! The verdict is read at each open and again when this process writes one
//! (`encode::gpu_cross::stored`), as `copy_readback`'s is (D19's C1).
//!
//! The landing device carries the key's digest
//! (`capture::gpu_frame::mark_landed`). An encoder opening its GPU input there
//! needs its own cell's `cross_adapter` verdict under that key too
//! (`gpu_input::plan`), so a cell the child refused takes CPU frames.
//!
//! ## A refused step
//!
//! Every refusal writes one line naming the step, one ladder entry
//! (`cross_adapter → map|copy_readback`, `cross_adapter:<step>`), and takes CPU
//! frames for `VP_RETRY_AFTER`; the retry is a ladder entry too, and builds the
//! halves again. A refusal before a copy was submitted reads the held frame on
//! the CPU. One after it (`fence_late`, a `fence` at a signal or its wait)
//! parks what the copy uses until its fence passes, drops the frame, and the
//! next frame's damage reads `Unknown`; no copy starts beside a parked one (N1).
//!
//! ## What lives where
//!
//! A [`Home`] lives on the capture thread, made by the worker for a session
//! whose `cross_adapter` is on, and every DXGI-direct backend the worker builds
//! shares it ([`Shared`]): a `reset`, a fall to GDI and the climb back keep the
//! landing device, so the encoder keeps its GPU input. A moved panel adapter
//! rebuilds the panel's half and the route; a moved NVIDIA adapter, the landing
//! half (a new device, which the encoder follows once) and the route. A new
//! duplication lets its surfaces go and keeps the rest.

#![cfg(all(
    target_os = "windows",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use windows::Win32::Graphics::Direct3D12::{ID3D12Device, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter1, IDXGIFactory1};
use windows::core::Interface;

use super::copy_readback::{FENCE_BOUND, adapter_of, luid_of};
use super::d3d12::{self, D3d11Signal, NotLanded, Refusal, Route, Step};
use super::dxgi_direct::{VP_RETRY_AFTER, VpState};
use crate::capture::gpu_frame::{GpuFrame, TexturePool};
use crate::encode::gpu_cross::{self as verdict, NVIDIA, Seen};

/// How long the CPU waits for each of a frame's two copies: `copy_readback`'s
/// bound. A copy not seen by then drops its frame.
const BOUND: Duration = FENCE_BOUND;

/// How long a home that is dropped waits for a copy still running before it
/// leaves what the copy uses unfreed (N1).
const LET_GO_WAIT: Duration = Duration::from_secs(1);

/// Duplication surfaces kept open in D3D12. A duplication hands out one.
const SURFACES_KEPT: usize = 4;

/// Landing textures made when a size first lands: one being encoded, one
/// landing. More come as a session needs them.
const FILL: usize = 2;

/// The ladder's word for the route.
const ROUTE: &str = "cross_adapter";
/// Why a move up says it moved, when the verdict came.
const PROVEN: &str = "gpu_cross:proven";
/// ... and when a refusal's wait ran out.
const RETRY: &str = "retry";

/// The class (AC25): the panel's vendor has no proven GPU-input cell, and NVENC
/// has one. The caller finds a hardware NVIDIA adapter that is not the panel's.
pub(crate) fn class(panel_vendor: u32, cells: &[String]) -> bool {
    use crate::capture::gpu_frame::cell_vendor;
    !cells.iter().any(|c| cell_vendor(c) == Some(panel_vendor))
        && cells.iter().any(|c| cell_vendor(c) == Some(NVIDIA))
}

/// [`class`] over one enumeration, for the panel whose LUID is `panel`: the
/// NVIDIA adapter's LUID when the host is in class. That adapter is the first
/// hardware NVIDIA one, the one the `gpu` phase proves NVENC on and the key's
/// pair names (`encode::gpu_cross::pair_at`), and it must not be the panel's.
fn class_in(seen: &[Seen], panel: i64, cells: &[String]) -> Option<i64> {
    let panel = seen.iter().find(|s| s.luid == panel && !s.software)?;
    let nvidia = seen
        .iter()
        .find(|s| s.vendor == NVIDIA && !s.software)
        .filter(|s| s.luid != panel.luid)?;
    class(panel.vendor, cells).then_some(nvidia.luid)
}

/// The class now, by a walk of the adapters, for a session's pace before its
/// capture opens (`capture::pace::lands`). `Err` when the walk failed.
pub(crate) fn class_now() -> Result<bool, String> {
    let adapters = super::gpu_cross::adapters()?;
    let (panel, _) = verdict::pair_at(&adapters.seen)
        .ok_or_else(|| "no hardware adapter owns the panel".to_string())?;
    let cells = crate::capture::gpu_input_cells();
    Ok(class_in(&adapters.seen, adapters.seen[panel].luid, &cells).is_some())
}

/// The class seam's live form: walk the adapters now.
fn class_at(panel: i64) -> Result<Option<i64>, String> {
    let adapters = super::gpu_cross::adapters()?;
    Ok(class_in(
        &adapters.seen,
        panel,
        &crate::capture::gpu_input_cells(),
    ))
}

/// FR-135 R17 PR 3, T1 — whether a frame may go out on the GPU on the panel's
/// adapter: the capture-hold rule (`gpu_frames`, which is `wait_ms == 0`), and
/// never in a session the route claims.
pub(crate) fn panel_gpu(gpu_frames: bool, claimed: bool) -> bool {
    gpu_frames && !claimed
}

/// Where a claimed session's frames go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// Read to the CPU on the panel's adapter (`Map`, or `copy_readback`).
    Cpu,
    /// Landed on NVENC's adapter.
    Landed,
}

/// A move of a claimed session's frames: one ladder entry and one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Move {
    pub(crate) to: Form,
    /// `gpu_cross:proven`, `retry`, `gpu_cross:<why not>` (an open that reads
    /// no proof), or `cross_adapter:<step>`.
    pub(crate) why: String,
}

/// Which form a claimed session's next frame takes. No GPU and no file here:
/// the verdict and the count of verdicts written come in as calls.
#[derive(Debug)]
struct Gate {
    /// `None` until the first read: where a session starts is no move.
    form: Option<Form>,
    /// What the last read said: the key's digest when proven.
    proof: Result<String, String>,
    /// `encode::gpu_cross::stored` at the last read.
    seen: u64,
    /// When a step was last refused: CPU frames until `VP_RETRY_AFTER` passed.
    refused_at: Option<Instant>,
}

impl Gate {
    fn new() -> Self {
        Self {
            form: None,
            proof: Err("not_read".into()),
            seen: 0,
            refused_at: None,
        }
    }

    fn form(&self) -> Form {
        self.form.unwrap_or(Form::Cpu)
    }

    fn why(&self) -> &str {
        match &self.proof {
            Ok(_) => "proven",
            Err(why) => why,
        }
    }

    fn digest(&self) -> Option<&str> {
        self.proof.as_deref().ok()
    }

    /// At an open, each `reset`'s included. `stored` is the count before the
    /// read, so a verdict written during it is read again at the next frame.
    fn read(
        &mut self,
        stored: u64,
        proof: impl FnOnce() -> Result<String, String>,
        now: Instant,
    ) -> Option<Move> {
        self.seen = stored;
        self.proof = proof();
        self.settle(now, PROVEN)
    }

    /// Before each frame. On CPU frames, a verdict this process wrote since the
    /// last read is read again (the move), and a refusal's retry comes round.
    /// Landed, nothing is read.
    fn frame(
        &mut self,
        stored: impl FnOnce() -> u64,
        proof: impl FnOnce() -> Result<String, String>,
        now: Instant,
    ) -> Option<Move> {
        if self.form() == Form::Landed {
            return None;
        }
        let count = stored();
        if count != self.seen {
            self.seen = count;
            self.proof = proof();
            return self.settle(now, PROVEN);
        }
        self.settle(now, RETRY)
    }

    /// A step was refused: CPU frames, for `VP_RETRY_AFTER`.
    fn refused(&mut self, step: Step, now: Instant) -> Move {
        self.refused_at = Some(now);
        self.form = Some(Form::Cpu);
        Move {
            to: Form::Cpu,
            why: format!("{ROUTE}:{}", step.wire()),
        }
    }

    fn settle(&mut self, now: Instant, why_up: &str) -> Option<Move> {
        if self
            .refused_at
            .is_some_and(|at| now.saturating_duration_since(at) >= VP_RETRY_AFTER)
        {
            self.refused_at = None;
        }
        let to = if self.proof.is_ok() && self.refused_at.is_none() {
            Form::Landed
        } else {
            Form::Cpu
        };
        let from = self.form.replace(to)?;
        (from != to).then(|| Move {
            to,
            why: match to {
                Form::Landed => why_up.to_string(),
                Form::Cpu => format!("gpu_cross:{}", self.why()),
            },
        })
    }
}

/// The last open's adapters, when the host is in class.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct At {
    /// The panel's: the adapter the arm's device is on.
    panel: i64,
    /// NVENC's: the first hardware NVIDIA adapter.
    nvidia: i64,
}

/// Which halves are made, and for what. The objects are the work's.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct Made {
    /// The panel's half, on the adapter of this LUID.
    panel: Option<i64>,
    /// The landing half, on the NVIDIA adapter of this LUID, its device marked
    /// with this digest.
    landing: Option<(i64, String)>,
    /// The route between the two.
    route: bool,
}

/// What a test replaces: the verdict's read for the panel's adapter (its
/// LUID), the count of verdicts written, and the class for the panel's
/// adapter: the NVIDIA adapter's LUID when in class.
#[derive(Clone, Copy)]
pub(crate) struct Seams {
    pub(crate) proof: fn(i64) -> Result<String, String>,
    pub(crate) stored: fn() -> u64,
    pub(crate) class: fn(i64) -> Result<Option<i64>, String>,
}

impl Seams {
    const LIVE: Seams = Seams {
        proof: super::gpu_cross::cross_adapter_proof,
        stored: verdict::stored,
        class: class_at,
    };
}

/// The route's D3D12 and D3D11 work, by half ([`Live`]); a test's stand-in
/// records it.
pub(crate) trait Work {
    /// What a landing hands out.
    type Frame;
    /// The panel's half, on the adapter whose LUID is `luid`.
    fn build_panel(&mut self, luid: i64) -> Result<(), Refusal>;
    /// The landing half, on the NVIDIA adapter whose LUID is `luid`, its D3D11
    /// device marked with `digest`.
    fn build_landing(&mut self, luid: i64, digest: &str) -> Result<(), Refusal>;
    /// The route between the two halves.
    fn build_route(&mut self) -> Result<(), Refusal>;
    fn drop_panel(&mut self);
    fn drop_landing(&mut self);
    fn drop_route(&mut self);
    /// Let everything made go: nothing it holds runs.
    fn drop_all(&mut self);
    /// A new duplication: the surfaces opened from the old one go.
    fn new_duplication(&mut self);
    /// Cross the frame `device` acquired into `src`: the panel's copy, seen.
    fn cross(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        dims: (u32, u32),
    ) -> Result<(), Refusal>;
    /// Land the frame crossed last, scaled to `scaled` when that is `Some`.
    fn land(
        &mut self,
        dims: (u32, u32),
        scaled: Option<(u32, u32)>,
    ) -> Result<Self::Frame, Refusal>;
    /// Park everything made: a refused copy may still use it.
    fn park(&mut self);
    /// `Some(idle)` while something is parked.
    fn parked(&self) -> Option<bool>;
    /// Let the park go: freed once its copies finished, waited for at most
    /// [`LET_GO_WAIT`]; past that it is left unfreed.
    fn let_go(&mut self);
}

/// What [`Home::cross`] did with a held frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Crossing {
    /// Not crossed: the frame is read on the CPU, as without the route.
    Cpu,
    /// Crossed: its damage is read while it is held, and [`Home::land`] lands
    /// it after the release.
    Crossed,
    /// A copy may still run: the frame is released and dropped.
    Dropped,
}

/// A session's home for the route, on the capture thread.
pub(crate) type Shared = Rc<RefCell<Home>>;

/// The session's home for the route, when its `cross_adapter` is on. `None`
/// otherwise, which is all of this module with the switch off.
pub(crate) fn home_for(open: &crate::capture::pace::Open) -> Option<Shared> {
    open.cross_adapter.then(|| {
        Rc::new(RefCell::new(Home::new(
            open.session,
            Seams::LIVE,
            Live::default(),
        )))
    })
}

/// The route for one session: its gate, what it made, and its claim.
pub(crate) struct Home<W: Work = Live> {
    gate: Gate,
    /// The session whose `rc:media-plan` the moves go to.
    session: Option<ObjectId>,
    seams: Seams,
    work: W,
    made: Made,
    /// The last open's adapters, when the host was in class there.
    at: Option<At>,
    /// Why the last open found no route to read, when it found none.
    why_not: Option<String>,
    /// The route claimed this session: no GPU frame on the panel's adapter,
    /// for its life.
    claimed: bool,
    /// The size of the frame crossed, until it is landed.
    crossed: Option<(u32, u32)>,
    /// The last frame was dropped with its damage.
    damage_lost: bool,
    /// The first open, for a line's `after_ms`.
    opened: Instant,
}

impl<W: Work> Home<W> {
    pub(crate) fn new(session: Option<ObjectId>, seams: Seams, work: W) -> Self {
        Self {
            gate: Gate::new(),
            session,
            seams,
            work,
            made: Made::default(),
            at: None,
            why_not: None,
            claimed: false,
            crossed: None,
            damage_lost: false,
            opened: Instant::now(),
        }
    }

    #[cfg(test)]
    pub(crate) fn claimed(&self) -> bool {
        self.claimed
    }

    /// Whether frames land now: the route is open and made, nothing parked.
    pub(crate) fn lands(&self) -> bool {
        self.claimed
            && self.gate.form() == Form::Landed
            && self.made.route
            && self.work.parked().is_none()
    }

    /// At each backend open, each `reset`'s included: the class and the
    /// verdict for the adapter `device` is on. Whether the route claims the
    /// session. `cpu`: the arm's CPU form, for a move's ladder entry.
    pub(crate) fn at_open(
        &mut self,
        device: &ID3D11Device,
        zero_copy: bool,
        cpu: &'static str,
    ) -> bool {
        self.at_open_on(luid_of(device), zero_copy, cpu, Instant::now())
    }

    fn at_open_on(
        &mut self,
        panel: Result<i64, String>,
        zero_copy: bool,
        cpu: &'static str,
        now: Instant,
    ) -> bool {
        // A new duplication: the old one's surfaces go, and a frame crossed on
        // it is not landed.
        self.work.new_duplication();
        self.crossed = None;
        let class = match (zero_copy, panel) {
            (false, _) => Ok(None),
            (true, Ok(luid)) => (self.seams.class)(luid).map(|nvidia| {
                nvidia.map(|nvidia| At {
                    panel: luid,
                    nvidia,
                })
            }),
            (true, Err(why)) => Err(why),
        };
        if zero_copy {
            crate::capture::pace::note_class(matches!(class, Ok(Some(_))));
        }
        self.why_not = match &class {
            Ok(Some(_)) => None,
            Ok(None) if !zero_copy => Some("zero_copy_off".into()),
            Ok(None) => Some("no_class".into()),
            Err(why) => Some(format!("no_class:{why}")),
        };
        self.at = class.ok().flatten();
        self.claimed |= self.at.is_some();
        if !self.claimed {
            return false;
        }
        let first = self.gate.form.is_none();
        let seams = self.seams;
        let (at, why_not) = (self.at, self.why_not.as_deref());
        let moved = self
            .gate
            .read((seams.stored)(), || proof_now(&seams, at, why_not), now);
        if first {
            tracing::info!(
                form = form_wire(self.gate.form(), cpu),
                why = self.gate.why(),
                "DXGI-direct: cross_adapter claims this session (FR-135 R17): no GPU frame on the panel's adapter, and its frames land on NVENC's once the route is proven"
            );
        }
        if let Some(m) = moved {
            self.said(&m, cpu);
        }
        true
    }

    /// One held frame: cross it, or say why not. `plain`: BGRA8 on an output
    /// that is not rotated (an FP16 desktop and a rotated one keep the CPU).
    pub(crate) fn cross(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        dims: (u32, u32),
        plain: bool,
        cpu: &'static str,
    ) -> Crossing {
        self.cross_at(device, src, dims, plain, cpu, Instant::now())
    }

    fn cross_at(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        dims: (u32, u32),
        plain: bool,
        cpu: &'static str,
        now: Instant,
    ) -> Crossing {
        self.crossed = None;
        if !self.claimed {
            return Crossing::Cpu;
        }
        if self.work.parked() == Some(true) {
            // The refused copy has finished, or its device is gone.
            self.work.let_go();
        }
        let seams = self.seams;
        let (at, why_not) = (self.at, self.why_not.as_deref());
        let moved = self
            .gate
            .frame(seams.stored, || proof_now(&seams, at, why_not), now);
        if let Some(m) = moved {
            self.said(&m, cpu);
        }
        if self.gate.form() != Form::Landed {
            return Crossing::Cpu;
        }
        if self.work.parked().is_some() {
            // No copy starts beside one that may still run.
            let still = Refusal::new(Step::FenceLate, "the copy refused before still runs");
            return self.refused(still.after_submit(), now, cpu, false);
        }
        if !plain {
            return Crossing::Cpu;
        }
        if let Err(refusal) = self.made_for() {
            return self.refused(refusal, now, cpu, true);
        }
        match self.work.cross(device, src, dims) {
            Ok(()) => {
                self.crossed = Some(dims);
                Crossing::Crossed
            }
            Err(refusal) => self.refused(refusal, now, cpu, true),
        }
    }

    /// After the release: land the frame [`Self::cross`] crossed, in a box of
    /// `scaled` when that is `Some`. `None`: refused, and the frame is dropped
    /// with its damage, since it went back at its release.
    pub(crate) fn land(
        &mut self,
        scaled: Option<(u32, u32)>,
        cpu: &'static str,
    ) -> Option<W::Frame> {
        self.land_at(scaled, cpu, Instant::now())
    }

    fn land_at(
        &mut self,
        scaled: Option<(u32, u32)>,
        cpu: &'static str,
        now: Instant,
    ) -> Option<W::Frame> {
        let dims = self.crossed.take()?;
        match self.work.land(dims, scaled) {
            Ok(frame) => Some(frame),
            Err(refusal) => {
                self.refused(refusal, now, cpu, true);
                self.damage_lost = true;
                None
            }
        }
    }

    /// Whether the last frame was dropped with its damage. Once: the next
    /// frame's damage says every pixel may have changed.
    pub(crate) fn take_damage_lost(&mut self) -> bool {
        std::mem::take(&mut self.damage_lost)
    }

    /// Make what this open's adapters and the verdict's digest need: a half
    /// whose adapter moved is made again, and the route with it.
    fn made_for(&mut self) -> Result<(), Refusal> {
        let Some(at) = self.at else {
            return Err(Refusal::new(
                Step::EncoderDevice,
                "no NVIDIA adapter in class",
            ));
        };
        let Some(digest) = self.gate.digest().map(str::to_owned) else {
            return Err(Refusal::new(Step::Landing, "no proof"));
        };
        if self.made.panel != Some(at.panel) {
            self.drop_route();
            if self.made.panel.take().is_some() {
                self.work.drop_panel();
            }
            self.work.build_panel(at.panel)?;
            self.made.panel = Some(at.panel);
        }
        let landing = (at.nvidia, digest);
        if self.made.landing.as_ref() != Some(&landing) {
            self.drop_route();
            if self.made.landing.take().is_some() {
                self.work.drop_landing();
            }
            self.work.build_landing(landing.0, &landing.1)?;
            self.made.landing = Some(landing);
        }
        if !self.made.route {
            self.work.build_route()?;
            self.made.route = true;
        }
        Ok(())
    }

    fn drop_route(&mut self) {
        if std::mem::take(&mut self.made.route) {
            self.work.drop_route();
        }
    }

    /// A refused step: its line, its ladder entry, and CPU frames until the
    /// retry. One after a submission parks what was made and drops the frame;
    /// `fresh` is false for one the park already stands for.
    fn refused(
        &mut self,
        refusal: Refusal,
        now: Instant,
        cpu: &'static str,
        fresh: bool,
    ) -> Crossing {
        let in_flight = refusal.in_flight();
        tracing::warn!(
            step = refusal.step.wire(),
            %refusal,
            in_flight,
            retry_s = VP_RETRY_AFTER.as_secs(),
            "DXGI-direct: cross_adapter refused at a step: CPU frames until the retry"
        );
        let m = self.gate.refused(refusal.step, now);
        self.said(&m, cpu);
        self.crossed = None;
        self.made = Made::default();
        if !in_flight {
            // Nothing was submitted, and every earlier copy was seen: what was
            // made can go, and the halves are made again at the retry.
            self.work.drop_all();
            return Crossing::Cpu;
        }
        if fresh {
            self.work.park();
            self.damage_lost = true;
            Crossing::Dropped
        } else {
            Crossing::Cpu
        }
    }

    /// A move's line, and its ladder entry in the session's plan.
    fn said(&self, m: &Move, cpu: &'static str) {
        let (from, to) = match m.to {
            Form::Landed => (cpu, ROUTE),
            Form::Cpu => (ROUTE, cpu),
        };
        let after_ms = self.opened.elapsed().as_millis() as u64;
        tracing::info!(
            from,
            to,
            why = %m.why,
            after_ms,
            "DXGI-direct: cross_adapter moved this session's frames"
        );
        if let Some(session) = self.session {
            crate::media_plan::capture_step(session, from, to, &m.why);
        }
    }
}

impl<W: Work> Drop for Home<W> {
    fn drop(&mut self) {
        self.work.let_go();
    }
}

/// The verdict now, for the last open's adapters, or why there is none to read.
fn proof_now(seams: &Seams, at: Option<At>, why_not: Option<&str>) -> Result<String, String> {
    match at {
        Some(at) => (seams.proof)(at.panel),
        None => Err(why_not.unwrap_or("no_class").to_string()),
    }
}

/// A form's word in a line: the route's, or the arm's CPU form.
fn form_wire(form: Form, cpu: &'static str) -> &'static str {
    match form {
        Form::Landed => ROUTE,
        Form::Cpu => cpu,
    }
}

/// A frame landed by [`Live`]: on the landing device, in its box.
pub(crate) struct LandedFrame {
    pub(crate) frame: GpuFrame,
    pub(crate) dims: (u32, u32),
    /// The native size, when the frame was scaled to a smaller box.
    pub(crate) source: Option<(u32, u32)>,
}

/// The route's objects.
#[derive(Default)]
pub(crate) struct Live {
    panel: Option<PanelHalf>,
    landing: Option<LandingHalf>,
    route: Option<Route>,
    /// The texture a landing copy refused after its submission may still write.
    in_flight: Option<ID3D11Texture2D>,
    parked: Option<Parked>,
}

/// The panel's half: D3D12 on the panel's adapter.
struct PanelHalf {
    device12: ID3D12Device,
    /// The arm's D3D11 device's `ready`, made at its first frame on that
    /// device, and the value it last reached.
    ready: Option<(ID3D11Device, D3d11Signal, u64)>,
    /// Duplication surfaces opened in D3D12, with the texture each came from.
    surfaces: Vec<(ID3D11Texture2D, ID3D12Resource)>,
}

impl PanelHalf {
    fn build(luid: i64) -> Result<Self, Refusal> {
        let adapter = adapter_by_luid(luid, Step::PanelDevice)?;
        Ok(Self {
            device12: d3d12::device_on(&adapter, Step::PanelDevice)?,
            ready: None,
            surfaces: Vec::new(),
        })
    }

    /// `device`'s `ready`: made again for a device the arm made since.
    fn ready(
        &mut self,
        device: &ID3D11Device,
    ) -> Result<&mut (ID3D11Device, D3d11Signal, u64), Refusal> {
        if self
            .ready
            .as_ref()
            .is_none_or(|(made_for, _, _)| made_for.as_raw() != device.as_raw())
        {
            self.ready = None;
            let signal = D3d11Signal::new(&self.device12, device)?;
            self.ready = Some((device.clone(), signal, 0));
        }
        self.ready
            .as_mut()
            .ok_or_else(|| Refusal::new(Step::Fence, "no ready signal"))
    }

    /// The duplication's surface `src`, opened in D3D12 once.
    fn surface(&mut self, src: &ID3D11Texture2D) -> Result<ID3D12Resource, Refusal> {
        if let Some((_, opened)) = self
            .surfaces
            .iter()
            .find(|(texture, _)| texture.as_raw() == src.as_raw())
        {
            return Ok(opened.clone());
        }
        let opened = d3d12::open_surface(&self.device12, src)?;
        if self.surfaces.len() >= SURFACES_KEPT {
            // Idle: every copy that read it was seen.
            self.surfaces.remove(0);
        }
        self.surfaces.push((src.clone(), opened.clone()));
        Ok(opened)
    }
}

/// The landing half: D3D12 and a marked D3D11 device on NVENC's adapter.
struct LandingHalf {
    device12: ID3D12Device,
    device11: ID3D11Device,
    context: ID3D11DeviceContext,
    released: D3d11Signal,
    released_at: u64,
    /// Landing textures, each opened in D3D12 as it is made.
    pool: TexturePool,
    /// The size the pool was last filled at.
    filled: Option<(u32, u32)>,
    /// The box scale: a VideoProcessor for (native → box), and the plain
    /// textures its frames go out in.
    vp: Option<VpState>,
    box_pool: Option<TexturePool>,
    /// The box scale failed: native landed frames until `VP_RETRY_AFTER`.
    vp_failed_at: Option<Instant>,
}

impl LandingHalf {
    fn build(luid: i64, digest: &str) -> Result<Self, Refusal> {
        // The device the `gpu` phase proved NVENC's forms on.
        let device11 = crate::capture::gpu_frame::device_on_vendor(NVIDIA).ok_or_else(|| {
            Refusal::new(Step::EncoderDevice, "no D3D11 device on the NVIDIA adapter")
        })?;
        let on = luid_of(&device11).map_err(|e| Refusal::new(Step::EncoderDevice, e))?;
        if on != luid {
            return Err(Refusal::new(
                Step::EncoderDevice,
                "the first NVIDIA adapter is not the one the class named",
            ));
        }
        let adapter = adapter_of(&device11).map_err(|e| Refusal::new(Step::EncoderDevice, e))?;
        let device12 = d3d12::device_on(&adapter, Step::EncoderDevice)?;
        let pool = TexturePool::with_maker(&device11, d3d12::landing_maker(device12.clone()))
            .map_err(|e| Refusal::new(Step::Landing, e))?;
        let released = D3d11Signal::new(&device12, &device11)?;
        // SAFETY: a new reference to the device's immediate context.
        let context = unsafe { device11.GetImmediateContext() }
            .map_err(|e| Refusal::new(Step::Landing, e))?;
        crate::capture::gpu_frame::mark_landed(&device11, digest)
            .map_err(|e| Refusal::new(Step::Landing, e))?;
        Ok(Self {
            device12,
            device11,
            context,
            released,
            released_at: 0,
            pool,
            filled: None,
            vp: None,
            box_pool: None,
            vp_failed_at: None,
        })
    }

    /// `src`, a landed texture of `native` size, scaled into a frame of
    /// `scaled`; `None` keeps the native frame (a failure is contained, and
    /// retried after `VP_RETRY_AFTER`).
    fn scaled(
        &mut self,
        src: &ID3D11Texture2D,
        native: (u32, u32),
        scaled: (u32, u32),
    ) -> Option<GpuFrame> {
        if self
            .vp_failed_at
            .is_some_and(|at| at.elapsed() < VP_RETRY_AFTER)
        {
            return None;
        }
        self.vp_failed_at = None;
        match self.blt(src, native, scaled) {
            Ok(frame) => Some(frame),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    retry_s = VP_RETRY_AFTER.as_secs(),
                    "DXGI-direct: cross_adapter's box scale on NVENC's adapter failed: native landed frames until the retry"
                );
                self.vp = None;
                self.vp_failed_at = Some(Instant::now());
                None
            }
        }
    }

    fn blt(
        &mut self,
        src: &ID3D11Texture2D,
        native: (u32, u32),
        (width, height): (u32, u32),
    ) -> Result<GpuFrame, String> {
        if self.vp.as_ref().map(VpState::key) != Some((native, (width, height))) {
            self.vp = None;
            self.vp = Some(VpState::create(&self.device11, native, (width, height))?);
        }
        if self.box_pool.is_none() {
            self.box_pool = Some(TexturePool::new(&self.device11).map_err(|e| e.to_string())?);
        }
        let (Some(vp), Some(pool)) = (self.vp.as_ref(), self.box_pool.as_ref()) else {
            return Err("no VideoProcessor".into());
        };
        let out = pool.take(width, height).map_err(|e| e.to_string())?;
        // The encoder's thread uses this context too: one call at a time.
        d3d12::locked(&self.context, || -> Result<(), String> {
            let blt = vp.blt(src)?;
            // SAFETY: two BGRA8 textures of the box on this device.
            unsafe { self.context.CopyResource(&out, &blt) };
            Ok(())
        })
        .map_err(|refusal| refusal.to_string())??;
        Ok(pool.frame(out, width, height))
    }
}

/// What a refused copy may still use, kept until its fences pass.
struct Parked {
    route: Option<Route>,
    _panel: Option<PanelHalf>,
    _landing: Option<LandingHalf>,
    _texture: Option<ID3D11Texture2D>,
}

impl Parked {
    fn idle(&self) -> bool {
        self.route.as_ref().is_none_or(Route::idle)
    }

    fn let_go(self) {
        if self.idle()
            || self
                .route
                .as_ref()
                .is_some_and(|route| route.wait_idle(LET_GO_WAIT))
            || self.idle()
        {
            return;
        }
        tracing::warn!(
            wait_ms = LET_GO_WAIT.as_millis() as u64,
            "DXGI-direct: cross_adapter's refused copy still runs; what it uses is left unfreed"
        );
        std::mem::forget(self);
    }
}

impl Work for Live {
    type Frame = LandedFrame;

    fn build_panel(&mut self, luid: i64) -> Result<(), Refusal> {
        self.panel = Some(PanelHalf::build(luid)?);
        Ok(())
    }

    fn build_landing(&mut self, luid: i64, digest: &str) -> Result<(), Refusal> {
        self.landing = Some(LandingHalf::build(luid, digest)?);
        tracing::info!(
            "DXGI-direct: cross_adapter made its landing device on NVENC's adapter, marked with the route's key"
        );
        Ok(())
    }

    fn build_route(&mut self) -> Result<(), Refusal> {
        let (Some(panel), Some(landing)) = (self.panel.as_ref(), self.landing.as_ref()) else {
            return Err(Refusal::new(Step::Queue, "a half is missing"));
        };
        self.route = Some(Route::new(&panel.device12, &landing.device12)?);
        Ok(())
    }

    fn drop_panel(&mut self) {
        self.panel = None;
    }

    fn drop_landing(&mut self) {
        self.landing = None;
    }

    fn drop_route(&mut self) {
        self.route = None;
    }

    fn drop_all(&mut self) {
        self.route = None;
        self.panel = None;
        self.landing = None;
        self.in_flight = None;
    }

    fn new_duplication(&mut self) {
        if let Some(panel) = self.panel.as_mut() {
            // Idle: every copy that read them was seen.
            panel.surfaces.clear();
        }
    }

    fn cross(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        dims: (u32, u32),
    ) -> Result<(), Refusal> {
        let (Some(panel), Some(route)) = (self.panel.as_mut(), self.route.as_mut()) else {
            return Err(Refusal::new(Step::Queue, "the route is not made"));
        };
        let surface = panel.surface(src)?;
        let (_, ready, at) = panel.ready(device)?;
        let value = *at + 1;
        ready.signal(value)?;
        *at = value;
        route.cross((ready.fence(), value), &surface, dims, BOUND)
    }

    fn land(
        &mut self,
        dims: (u32, u32),
        scaled: Option<(u32, u32)>,
    ) -> Result<LandedFrame, Refusal> {
        let (Some(landing), Some(route)) = (self.landing.as_mut(), self.route.as_mut()) else {
            return Err(Refusal::new(Step::Landing, "the route is not made"));
        };
        if landing.filled != Some(dims) {
            landing
                .pool
                .fill(dims.0, dims.1, FILL)
                .map_err(|e| Refusal::new(Step::Landing, e))?;
            landing.filled = Some(dims);
        }
        let landed = d3d12::Landed {
            route,
            pool: &landing.pool,
            released: &landing.released,
            released_at: &mut landing.released_at,
            dims,
            within: BOUND,
        }
        .land();
        let texture = match landed {
            Ok(texture) => texture,
            Err(NotLanded { refusal, texture }) => {
                self.in_flight = texture;
                return Err(refusal);
            }
        };
        if let Some(scaled) = scaled
            && let Some(frame) = landing.scaled(&texture, dims, scaled)
        {
            // Read by the box scale on the landing context: back to the pool,
            // where `released` orders its next copy after that read.
            drop(landing.pool.frame(texture, dims.0, dims.1));
            return Ok(LandedFrame {
                frame,
                dims: scaled,
                source: Some(dims),
            });
        }
        Ok(LandedFrame {
            frame: landing.pool.frame(texture, dims.0, dims.1),
            dims,
            source: None,
        })
    }

    fn park(&mut self) {
        self.parked = Some(Parked {
            route: self.route.take(),
            _panel: self.panel.take(),
            _landing: self.landing.take(),
            _texture: self.in_flight.take(),
        });
    }

    fn parked(&self) -> Option<bool> {
        self.parked.as_ref().map(Parked::idle)
    }

    fn let_go(&mut self) {
        if let Some(parked) = self.parked.take() {
            parked.let_go();
        }
    }
}

/// The adapter whose LUID is `luid` now.
fn adapter_by_luid(luid: i64, step: Step) -> Result<IDXGIAdapter1, Refusal> {
    // SAFETY: DXGI's factory and adapter enumeration; every out-value is owned
    // by the interfaces returned.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(|e| Refusal::new(step, e))?;
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            if adapter
                .GetDesc1()
                .is_ok_and(|d| super::gpu_cross::luid(d.AdapterLuid) == luid)
            {
                return Ok(adapter);
            }
        }
    }
    Err(Refusal::new(step, "no adapter has that LUID now"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    thread_local! {
        static STORED: Cell<u64> = const { Cell::new(0) };
        static PROOF: RefCell<Result<String, String>> = RefCell::new(Err("no_verdict".into()));
        static NVIDIA_LUID: Cell<Option<i64>> = const { Cell::new(Some(2)) };
        static SEAM_CALLS: Cell<u32> = const { Cell::new(0) };
    }

    fn stored() -> u64 {
        SEAM_CALLS.with(|n| n.set(n.get() + 1));
        STORED.with(Cell::get)
    }

    fn proof(_panel: i64) -> Result<String, String> {
        SEAM_CALLS.with(|n| n.set(n.get() + 1));
        PROOF.with(|p| p.borrow().clone())
    }

    fn class_seam(_panel: i64) -> Result<Option<i64>, String> {
        SEAM_CALLS.with(|n| n.set(n.get() + 1));
        Ok(NVIDIA_LUID.with(Cell::get))
    }

    const SEAMS: Seams = Seams {
        proof,
        stored,
        class: class_seam,
    };

    fn set_proof(p: Result<String, String>) {
        PROOF.with(|cell| *cell.borrow_mut() = p);
    }

    /// A test's work: every call written down; one method refuses at a step,
    /// before or after its submission.
    #[derive(Default)]
    struct Fake {
        log: Vec<String>,
        fail: Option<(&'static str, Step, bool)>,
        parked: Option<bool>,
    }

    impl Fake {
        fn call(&mut self, what: &'static str, line: String) -> Result<(), Refusal> {
            self.log.push(line);
            match self.fail {
                Some((at, step, submitted)) if at == what => {
                    let refusal = Refusal::new(step, "planted");
                    Err(if submitted {
                        refusal.after_submit()
                    } else {
                        refusal
                    })
                }
                _ => Ok(()),
            }
        }

        fn builds(&self) -> Vec<&str> {
            self.log
                .iter()
                .filter(|l| l.starts_with("build") || l.starts_with("drop"))
                .map(String::as_str)
                .collect()
        }
    }

    impl Work for Fake {
        type Frame = (u32, u32);

        fn build_panel(&mut self, luid: i64) -> Result<(), Refusal> {
            self.call("build_panel", format!("build_panel {luid}"))
        }
        fn build_landing(&mut self, luid: i64, digest: &str) -> Result<(), Refusal> {
            self.call("build_landing", format!("build_landing {luid} {digest}"))
        }
        fn build_route(&mut self) -> Result<(), Refusal> {
            self.call("build_route", "build_route".into())
        }
        fn drop_panel(&mut self) {
            self.log.push("drop_panel".into());
        }
        fn drop_landing(&mut self) {
            self.log.push("drop_landing".into());
        }
        fn drop_route(&mut self) {
            self.log.push("drop_route".into());
        }
        fn drop_all(&mut self) {
            self.log.push("drop_all".into());
        }
        fn new_duplication(&mut self) {
            self.log.push("new_duplication".into());
        }
        fn cross(
            &mut self,
            _: &ID3D11Device,
            _: &ID3D11Texture2D,
            (w, h): (u32, u32),
        ) -> Result<(), Refusal> {
            self.call("cross", format!("cross {w}x{h}"))
        }
        fn land(
            &mut self,
            dims: (u32, u32),
            scaled: Option<(u32, u32)>,
        ) -> Result<(u32, u32), Refusal> {
            self.call("land", format!("land {}x{}", dims.0, dims.1))?;
            Ok(scaled.unwrap_or(dims))
        }
        fn park(&mut self) {
            self.log.push("park".into());
            self.parked = Some(false);
        }
        fn parked(&self) -> Option<bool> {
            self.parked
        }
        fn let_go(&mut self) {
            if self.parked.take().is_some() {
                self.log.push("let_go".into());
            }
        }
    }

    /// What one frame did, cross and land.
    #[derive(Debug, PartialEq, Eq)]
    enum Out {
        Cpu,
        Dropped,
        Landed((u32, u32)),
    }

    fn frame(
        home: &mut Home<Fake>,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        now: Instant,
    ) -> Out {
        frame_as(home, device, src, now, "map")
    }

    /// [`frame`], with the arm's CPU form `cpu`, as each frame of a backend
    /// passes it.
    fn frame_as(
        home: &mut Home<Fake>,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        now: Instant,
        cpu: &'static str,
    ) -> Out {
        match home.cross_at(device, src, (8, 8), true, cpu, now) {
            Crossing::Cpu => Out::Cpu,
            Crossing::Dropped => Out::Dropped,
            Crossing::Crossed => match home.land_at(None, cpu, now) {
                Some(dims) => Out::Landed(dims),
                None => Out::Dropped,
            },
        }
    }

    fn home(session: Option<ObjectId>) -> Home<Fake> {
        STORED.with(|s| s.set(0));
        NVIDIA_LUID.with(|n| n.set(Some(2)));
        SEAM_CALLS.with(|n| n.set(0));
        Home::new(session, SEAMS, Fake::default())
    }

    fn digest() -> String {
        verdict::key_digest(&verdict::tests::key())
    }

    /// T9, red first: the class, one case per class.
    #[test]
    fn the_class_is_a_panel_without_a_cell_beside_a_proven_nvenc() {
        let adapter = |vendor: u32, luid: i64, owns_panel: bool| Seen {
            vendor,
            device: 1,
            subsys: 1,
            driver: 1,
            luid,
            software: false,
            owns_panel,
        };
        let cells = |names: &[&str]| names.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        let amd = adapter(0x1002, 1, true);
        let intel = adapter(0x8086, 1, true);
        let nvidia = adapter(NVIDIA, 2, false);
        let nvenc = cells(&["hevc_nvenc", "h264_nvenc"]);
        assert_eq!(
            class_in(&[amd.clone(), nvidia.clone()], 1, &nvenc),
            Some(2),
            "AMD + NVIDIA"
        );
        assert_eq!(
            class_in(
                &[intel.clone(), nvidia.clone()],
                1,
                &cells(&["h264_qsv", "hevc_nvenc"])
            ),
            None,
            "Intel with its own QSV cell"
        );
        assert_eq!(
            class_in(&[intel, nvidia.clone()], 1, &nvenc),
            Some(2),
            "Intel without one"
        );
        let nvidia_panel = adapter(NVIDIA, 2, true);
        assert_eq!(
            class_in(&[nvidia_panel, amd.clone()], 2, &nvenc),
            None,
            "NVIDIA's panel"
        );
        assert_eq!(
            class_in(std::slice::from_ref(&amd), 1, &nvenc),
            None,
            "AMD alone"
        );
        assert_eq!(
            class_in(&[amd.clone(), nvidia.clone()], 1, &cells(&["hevc_amf"])),
            None,
            "no NVENC cell, and the panel's own"
        );
        assert_eq!(class_in(&[amd, nvidia], 1, &[]), None, "no proven cell");
    }

    /// T1, red first, the pure half: a claimed session's frames never go out
    /// on the panel's adapter, whatever the capture-hold rule says.
    #[test]
    fn with_the_switch_on_and_no_verdict_a_class_host_hands_out_no_panel_gpu_frame() {
        assert!(
            panel_gpu(true, false),
            "unclaimed: the hold rule, as before"
        );
        assert!(!panel_gpu(false, false));
        assert!(!panel_gpu(true, true), "claimed: never");
        assert!(!panel_gpu(false, true));
        let device = warp();
        let src = texture(&device);
        let t0 = Instant::now();
        let mut home = home(None);
        set_proof(Err("no_verdict".into()));
        assert!(home.at_open_on(Ok(1), true, "map", t0));
        for s in 0..20 {
            assert_eq!(frame(&mut home, &device, &src, at(t0, s)), Out::Cpu);
        }
        assert!(!home.lands());
        assert!(
            home.work.builds().is_empty(),
            "nothing made without a verdict"
        );
    }

    /// T10, red first: off is today's path. No home with the switch off, and a
    /// home whose open has `zero_copy` off reads no seam and claims nothing.
    #[test]
    fn off_makes_no_home_and_reads_no_seam() {
        use crate::capture::pace::Open;
        assert!(home_for(&Open::from(true)).is_none());
        assert!(home_for(&Open::from(false)).is_none());
        let copy_only = Open {
            copy_readback: true,
            ..Open::default()
        };
        assert!(home_for(&copy_only).is_none());
        let on = Open {
            cross_adapter: true,
            ..Open::default()
        };
        assert!(home_for(&on).is_some_and(|h| !h.borrow().claimed()));
        let device = warp();
        let src = texture(&device);
        let t0 = Instant::now();
        let mut home = home(None);
        assert!(!home.at_open_on(Ok(1), false, "map", t0));
        for s in 0..5 {
            assert_eq!(frame(&mut home, &device, &src, at(t0, s)), Out::Cpu);
        }
        assert_eq!(SEAM_CALLS.with(Cell::get), 0, "zero_copy off reads no seam");
        assert!(home.work.builds().is_empty());
        assert!(!home.lands());
    }

    /// T4, red first: the first landed frame goes out only once the verdict is
    /// written and its count moved, and the device it lands on is marked with
    /// the very key an encoder's gate reads its cell under.
    #[test]
    fn the_first_landed_frame_goes_out_only_after_the_verdict_is_cached() {
        let device = warp();
        let src = texture(&device);
        let t0 = Instant::now();
        let mut home = home(None);
        set_proof(Err("no_verdict".into()));
        assert!(home.at_open_on(Ok(1), true, "map", t0));
        assert_eq!(frame(&mut home, &device, &src, t0), Out::Cpu);
        // The child's lines say proven, and the file is written, but this
        // process has not counted the store yet: nothing reads it.
        set_proof(Ok(digest()));
        for s in 1..4 {
            assert_eq!(frame(&mut home, &device, &src, at(t0, s)), Out::Cpu);
        }
        assert!(home.work.builds().is_empty());
        STORED.with(|s| s.set(1));
        assert_eq!(
            frame(&mut home, &device, &src, at(t0, 4)),
            Out::Landed((8, 8))
        );
        let marked = home
            .work
            .log
            .iter()
            .find_map(|l| l.strip_prefix("build_landing 2 "))
            .expect("a landing half")
            .to_string();
        let file = verdict::tests::route_file(&[("hevc_nvenc", verdict::Verdict::Proven)]);
        assert_eq!(
            verdict::cross_adapter_cell_proven(Some(&file), &marked, "hevc_nvenc"),
            Ok(()),
            "an encoder's gate finds its cell under the device's mark"
        );
    }

    /// T5, red first: every refused step takes CPU frames for 60 s with one
    /// warn line and one ladder entry naming it, drops the frame when the copy
    /// was submitted, and the retry makes the halves again. An access lost
    /// (a `reset`) keeps the halves, lets the surfaces go, writes no entry, and
    /// the next frame lands.
    #[test]
    fn every_refused_step_takes_cpu_frames_until_the_retry() {
        let device = warp();
        let src = texture(&device);
        let cases: [(&str, Step, bool); 9] = [
            ("build_panel", Step::PanelDevice, false),
            ("build_landing", Step::EncoderDevice, false),
            ("build_landing", Step::Landing, false),
            ("build_route", Step::Queue, false),
            ("build_route", Step::Heap, false),
            ("cross", Step::SurfaceOpen, false),
            ("cross", Step::Fence, false),
            ("cross", Step::FenceLate, true),
            ("land", Step::FenceLate, true),
        ];
        for (method, step, submitted) in cases {
            let session = ObjectId::new();
            let log = roomler_log_capture::Captured::default();
            let subscriber = roomler_log_capture::fmt(log.clone())
                .with_target(false)
                .finish();
            let t0 = Instant::now();
            let ladder = crate::media_plan::test_ladder(session, || {
                roomler_log_capture::with_default(subscriber, || {
                    let mut home = home(Some(session));
                    set_proof(Ok(digest()));
                    assert!(home.at_open_on(Ok(1), true, "map", t0));
                    home.work.fail = Some((method, step, submitted));
                    let first = frame(&mut home, &device, &src, t0);
                    let dropped = submitted || method == "land";
                    assert_eq!(
                        first,
                        if dropped { Out::Dropped } else { Out::Cpu },
                        "{method} {step:?}"
                    );
                    assert_eq!(home.take_damage_lost(), dropped, "{method} {step:?}");
                    let made = home.work.log.len();
                    for s in 1..60 {
                        assert_eq!(frame(&mut home, &device, &src, at(t0, s)), Out::Cpu);
                    }
                    assert_eq!(
                        home.work.log.len(),
                        made,
                        "{method} {step:?}: nothing built before the retry"
                    );
                    // The fault is gone, and a submitted copy has finished.
                    home.work.fail = None;
                    if submitted {
                        home.work.parked = Some(true);
                    }
                    home.work.log.clear();
                    assert_eq!(
                        frame(&mut home, &device, &src, at(t0, 60)),
                        Out::Landed((8, 8))
                    );
                    let builds = home.work.builds();
                    assert!(
                        builds.contains(&"build_panel 1") && builds.contains(&"build_route"),
                        "{method} {step:?}: {builds:?}"
                    );
                    // An access lost: the reset's open keeps what is made.
                    home.work.log.clear();
                    assert!(home.at_open_on(Ok(1), true, "map", at(t0, 61)));
                    assert_eq!(
                        frame(&mut home, &device, &src, at(t0, 61)),
                        Out::Landed((8, 8))
                    );
                    assert_eq!(home.work.log, ["new_duplication", "cross 8x8", "land 8x8"]);
                })
            });
            let text = log.saw("cross_adapter refused at a step");
            let warns: Vec<&str> = text
                .lines()
                .filter(|l| l.contains("cross_adapter refused at a step"))
                .collect();
            assert_eq!(warns.len(), 1, "{method} {step:?}: {text}");
            assert!(warns[0].contains(step.wire()), "{text}");
            let why = format!("cross_adapter:{}", step.wire());
            let steps: Vec<(&str, &str, &str)> = ladder
                .iter()
                .map(|s| (s.from.as_str(), s.to.as_str(), s.why.as_str()))
                .collect();
            assert_eq!(
                steps,
                [
                    ("cross_adapter", "map", why.as_str()),
                    ("map", "cross_adapter", "retry")
                ],
                "{method} {step:?}"
            );
        }
    }

    /// T6, red first, the session's half: a copy refused after its
    /// submission drops its frame, parks, and the next frame's damage reads
    /// `Unknown`, once; no copy starts beside the parked one, and it goes once
    /// its fence passed.
    #[test]
    fn a_late_fence_drops_its_frame_and_parks_until_it_passes() {
        let device = warp();
        let src = texture(&device);
        let t0 = Instant::now();
        let mut home = home(None);
        set_proof(Ok(digest()));
        assert!(home.at_open_on(Ok(1), true, "map", t0));
        assert_eq!(frame(&mut home, &device, &src, t0), Out::Landed((8, 8)));
        home.work.fail = Some(("cross", Step::FenceLate, true));
        assert_eq!(frame(&mut home, &device, &src, at(t0, 1)), Out::Dropped);
        assert!(home.take_damage_lost());
        assert!(!home.take_damage_lost(), "once");
        home.work.fail = None;
        home.work.log.clear();
        // The retry, with the copy still running: refused again, not made.
        assert_eq!(frame(&mut home, &device, &src, at(t0, 61)), Out::Cpu);
        assert!(home.work.builds().is_empty(), "{:?}", home.work.log);
        assert!(
            !home.take_damage_lost(),
            "a frame read on the CPU keeps its damage"
        );
        home.work.parked = Some(true);
        assert_eq!(
            frame(&mut home, &device, &src, at(t0, 122)),
            Out::Landed((8, 8))
        );
        assert!(home.work.log.contains(&"let_go".to_string()));
    }

    /// T6, red first, the bound: a copy whose `ready` never comes is late
    /// within the route's bound, 100 ms, on WARP's D3D12 device.
    #[test]
    fn the_route_waits_one_hundred_ms_for_a_copy() {
        assert_eq!(BOUND, Duration::from_millis(100));
        let device = warp();
        let Some((device12, mut route)) = warp_route(&device) else {
            return;
        };
        let src = shared_texture(&device, 8, 8, &[0x40; 8 * 8 * 4]);
        let surface = d3d12::open_surface(&device12, &src).expect("the surface's open");
        let ready = D3d11Signal::new(&device12, &device).expect("a ready signal");
        let started = Instant::now();
        let refusal = route
            .cross((ready.fence(), 1), &surface, (8, 8), BOUND)
            .expect_err("ready never came");
        let waited = started.elapsed();
        assert_eq!(refusal.step, Step::FenceLate, "{refusal}");
        assert!(refusal.in_flight());
        assert!(waited >= BOUND, "{waited:?}");
        assert!(waited < BOUND * 5, "{waited:?}");
        // Let the copy run, so what it uses can go.
        ready.signal(1).expect("the ready signal");
        assert!(route.wait_idle(Duration::from_secs(5)));
    }

    /// T7, red first: a moved panel adapter makes the panel's half and the
    /// route again, and keeps the landing device; a moved NVIDIA adapter makes
    /// the landing half (a new marked device) and the route again.
    #[test]
    fn a_moved_adapter_makes_its_own_half_again() {
        let device = warp();
        let src = texture(&device);
        let t0 = Instant::now();
        let mut home = home(None);
        set_proof(Ok(digest()));
        let d = digest();
        assert!(home.at_open_on(Ok(1), true, "map", t0));
        assert_eq!(frame(&mut home, &device, &src, t0), Out::Landed((8, 8)));
        assert_eq!(
            home.work.builds(),
            [
                "build_panel 1".to_string(),
                format!("build_landing 2 {d}"),
                "build_route".into()
            ]
        );
        home.work.log.clear();
        assert!(home.at_open_on(Ok(3), true, "map", at(t0, 1)));
        assert_eq!(
            frame(&mut home, &device, &src, at(t0, 1)),
            Out::Landed((8, 8))
        );
        assert_eq!(
            home.work.builds(),
            ["drop_route", "drop_panel", "build_panel 3", "build_route"],
            "the panel moved"
        );
        home.work.log.clear();
        NVIDIA_LUID.with(|n| n.set(Some(4)));
        assert!(home.at_open_on(Ok(3), true, "map", at(t0, 2)));
        assert_eq!(
            frame(&mut home, &device, &src, at(t0, 2)),
            Out::Landed((8, 8))
        );
        assert_eq!(
            home.work.builds(),
            [
                "drop_route".to_string(),
                "drop_landing".into(),
                format!("build_landing 4 {d}"),
                "build_route".into()
            ],
            "NVENC's adapter moved"
        );
        // The class is gone at a reset: CPU frames, and still claimed.
        NVIDIA_LUID.with(|n| n.set(None));
        assert!(
            home.at_open_on(Ok(3), true, "map", at(t0, 3)),
            "a claim holds"
        );
        assert_eq!(frame(&mut home, &device, &src, at(t0, 3)), Out::Cpu);
    }

    /// T12, red first: a session's ladder takes one entry per move (the
    /// verdict's, a refusal's, the retry's), never one per frame, and the
    /// capture's cap bounds a step refused at every retry.
    #[test]
    fn the_ladder_takes_moves_not_frames() {
        let device = warp();
        let src = texture(&device);
        let session = ObjectId::new();
        let t0 = Instant::now();
        let ladder = crate::media_plan::test_ladder(session, || {
            let mut home = home(Some(session));
            let cpu = "copy_readback";
            set_proof(Err("no_verdict".into()));
            assert!(home.at_open_on(Ok(1), true, cpu, t0));
            for s in 0..5 {
                assert_eq!(frame_as(&mut home, &device, &src, at(t0, s), cpu), Out::Cpu);
            }
            set_proof(Ok(digest()));
            STORED.with(|s| s.set(1));
            for s in 5..30 {
                assert_eq!(
                    frame_as(&mut home, &device, &src, at(t0, s), cpu),
                    Out::Landed((8, 8))
                );
            }
            home.work.fail = Some(("build_route", Step::Queue, false));
            home.made = Made::default();
            let mut now = at(t0, 30);
            for _ in 0..10 {
                assert_eq!(frame_as(&mut home, &device, &src, now, cpu), Out::Cpu);
                now += VP_RETRY_AFTER;
            }
        });
        let steps: Vec<(&str, &str, &str)> = ladder
            .iter()
            .map(|s| (s.from.as_str(), s.to.as_str(), s.why.as_str()))
            .collect();
        assert_eq!(
            steps,
            [
                ("copy_readback", "cross_adapter", "gpu_cross:proven"),
                ("cross_adapter", "copy_readback", "cross_adapter:queue"),
                ("copy_readback", "cross_adapter", "retry"),
                ("cross_adapter", "copy_readback", "cross_adapter:queue"),
            ],
            "bounded at the capture's four"
        );
        assert!(ladder.iter().all(|s| s.kind == Some("capture")));
    }

    /// T8, red first, the D3D12 half, on WARP: the route carries a frame's
    /// bytes to a landing texture unchanged; each landing texture is opened in
    /// D3D12 once, when it is made, and never at a take; and the buffer follows
    /// a size change.
    #[test]
    fn the_route_lands_the_frame_and_follows_its_size() {
        let device = warp();
        let Some((device12, mut route)) = warp_route(&device) else {
            return;
        };
        let pool = TexturePool::with_maker(&device, d3d12::landing_maker(device12.clone()))
            .expect("a landing pool");
        let released = D3d11Signal::new(&device12, &device).expect("released");
        let ready = D3d11Signal::new(&device12, &device).expect("ready");
        let mut released_at = 0;
        let mut ready_at = 0;
        let mut one = |w: u32, h: u32, route: &mut Route| -> Option<ID3D11Texture2D> {
            let pattern: Vec<u8> = (0..h)
                .flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8, 0xff]))
                .collect();
            let src = shared_texture(&device, w, h, &pattern);
            let surface = d3d12::open_surface(&device12, &src).expect("the surface's open");
            ready_at += 1;
            ready.signal(ready_at).expect("ready");
            if let Err(refusal) = route.cross((ready.fence(), ready_at), &surface, (w, h), BOUND) {
                eprintln!("WARP refused the copy in ({refusal}): skipped");
                return None;
            }
            let landed = d3d12::Landed {
                route,
                pool: &pool,
                released: &released,
                released_at: &mut released_at,
                dims: (w, h),
                within: BOUND,
            }
            .land();
            let texture = match landed {
                Ok(texture) => texture,
                Err(not) => {
                    eprintln!("WARP refused the copy out ({}): skipped", not.refusal);
                    return None;
                }
            };
            let bytes = crate::capture::gpu_frame::read_texture(&device, &texture, w, h)
                .expect("the landed frame's readback");
            assert_eq!(bytes, pattern, "{w}x{h}");
            Some(texture)
        };
        let opened = d3d12::landings_opened();
        let Some(first) = one(37, 21, &mut route) else {
            return;
        };
        assert_eq!(d3d12::landings_opened(), opened + 1, "made and opened once");
        assert_eq!(route.buffer_dims(), Some((37, 21)));
        let raw = first.as_raw();
        drop(pool.frame(first, 37, 21));
        let again = one(37, 21, &mut route).expect("the second frame");
        assert_eq!(again.as_raw(), raw, "the same texture, back from the pool");
        assert_eq!(d3d12::landings_opened(), opened + 1, "a take opens nothing");
        drop(pool.frame(again, 37, 21));
        let other = one(64, 48, &mut route).expect("a new size");
        assert_eq!(route.buffer_dims(), Some((64, 48)), "the buffer follows");
        assert_eq!(
            d3d12::landings_opened(),
            opened + 2,
            "a new size: a new texture, opened once"
        );
        // Not by its address: the pool let the old size's texture go, and a
        // new one may sit where it was.
        let mut desc = windows::Win32::Graphics::Direct3D11::D3D11_TEXTURE2D_DESC::default();
        // SAFETY: a valid texture and an out-param.
        unsafe { other.GetDesc(&mut desc) };
        assert_eq!((desc.Width, desc.Height), (64, 48));
    }

    // ── The real pair ──────────────────────────────────────────────────────
    //
    // `cargo test -p roomlerd --lib --features full-hw,system-context,ffmpeg-encoder -- --ignored cross_adapter_on_the_pair --test-threads=1`

    /// The panel's adapter and the NVIDIA one beside it, by LUID, with a D3D11
    /// device on the panel's.
    fn the_pair() -> (i64, i64, ID3D11Device) {
        let adapters = super::super::gpu_cross::adapters().expect("the adapters");
        let (panel, _) = verdict::pair_at(&adapters.seen).expect("an adapter owns the panel");
        let panel = &adapters.seen[panel];
        let nvidia = adapters
            .seen
            .iter()
            .find(|s| s.vendor == NVIDIA && !s.software && s.luid != panel.luid)
            .expect("an NVIDIA adapter beside the panel's");
        let device = crate::capture::gpu_frame::device_on_vendor(panel.vendor)
            .expect("a D3D11 device on the panel's adapter");
        assert_eq!(
            luid_of(&device),
            Ok(panel.luid),
            "the panel's vendor's first adapter is the panel's"
        );
        (panel.luid, nvidia.luid, device)
    }

    /// The real pair, the stand-in form (no desktop): a frame-sized texture on
    /// the panel's adapter goes through the live route (`Live`, as a session's
    /// home runs it) to NVENC's adapter byte for byte, on a device marked with
    /// the route's key; then a second frame in a smaller box, scaled there.
    #[test]
    #[ignore = "needs the panel's adapter and an NVIDIA one beside it: neo16"]
    fn cross_adapter_on_the_pair_lands_a_stand_in_frame_byte_for_byte() {
        let (panel, nvidia, device) = the_pair();
        let digest = digest();
        let mut live = Live::default();
        live.build_panel(panel).expect("the panel's half");
        live.build_landing(nvidia, &digest)
            .expect("the landing half");
        live.build_route().expect("the route");
        let (w, h) = (2560, 1600);
        let pattern = |seed: u8| -> Vec<u8> {
            (0..h)
                .flat_map(|y: u32| {
                    (0..w).flat_map(move |x: u32| {
                        [
                            x as u8 ^ seed,
                            y as u8,
                            (x >> 8) as u8 ^ (y >> 8) as u8,
                            0xff,
                        ]
                    })
                })
                .collect()
        };
        let first = pattern(0);
        let src = shared_texture(&device, w, h, &first);
        let started = Instant::now();
        live.cross(&device, &src, (w, h)).expect("crossed");
        let crossed_us = started.elapsed().as_micros();
        let landed = live.land((w, h), None).expect("landed");
        let both_us = started.elapsed().as_micros();
        assert_eq!((landed.dims, landed.source), ((w, h), None));
        let on = landed.frame.device();
        assert_eq!(luid_of(on), Ok(nvidia), "on NVENC's adapter");
        assert_eq!(
            crate::capture::gpu_frame::landed_mark(on).as_deref(),
            Some(digest.as_str()),
            "marked with the route's key"
        );
        let bytes = landed.frame.cpu();
        assert_eq!(bytes.len(), first.len());
        assert_eq!(
            bytes.iter().zip(&first).position(|(a, b)| a != b),
            None,
            "{w}x{h}: the landed bytes differ"
        );
        drop(landed);
        // A second frame, in a smaller box: scaled on the landing device.
        let second = pattern(0x5a);
        let src = shared_texture(&device, w, h, &second);
        live.cross(&device, &src, (w, h)).expect("crossed again");
        let boxed = live
            .land((w, h), Some((1280, 800)))
            .expect("landed in a box");
        assert_eq!((boxed.dims, boxed.source), ((1280, 800), Some((w, h))));
        assert_eq!(luid_of(boxed.frame.device()), Ok(nvidia));
        assert_eq!(boxed.frame.dims(), (1280, 800));
        drop(boxed);
        // Frames in a row, each landed texture given back as an encoder gives
        // its frame back, so the pool hands the same textures out again and
        // `released` orders each copy after the reads before it: every tenth
        // frame read back whole.
        let (mut cross_us, mut land_us) = (Vec::new(), Vec::new());
        let sources = [
            shared_texture(&device, w, h, &first),
            shared_texture(&device, w, h, &second),
        ];
        for n in 0..120 {
            let started = Instant::now();
            live.cross(&device, &sources[n % 2], (w, h))
                .unwrap_or_else(|r| panic!("frame {n}: crossed: {r}"));
            cross_us.push(started.elapsed().as_micros() as u64);
            let started = Instant::now();
            let landed = live
                .land((w, h), None)
                .unwrap_or_else(|r| panic!("frame {n}: landed: {r}"));
            land_us.push(started.elapsed().as_micros() as u64);
            if n % 10 == 9 {
                let want = if n % 2 == 0 { &first } else { &second };
                assert!(
                    landed.frame.cpu() == want.as_slice(),
                    "frame {n}: the landed bytes differ"
                );
            }
        }
        assert!(live.parked().is_none(), "nothing parked");
        let pct = |v: &mut Vec<u64>, p: usize| {
            v.sort_unstable();
            v[(v.len() - 1) * p / 100]
        };
        println!(
            "FR-135 R17 PR 3, the pair (stand-in): {w}x{h} landed byte for byte, the first crossed in {crossed_us} us and landed in {both_us} us (its buffer and the landing pool made at it); a 1280x800 box scaled on NVENC's adapter; 120 frames in a row: cross p50/p90 {}/{} us, land p50/p90 {}/{} us",
            pct(&mut cross_us, 50),
            pct(&mut cross_us, 90),
            pct(&mut land_us, 50),
            pct(&mut land_us, 90),
        );
    }

    /// A D3D12 device on WARP and a route from it to itself, or `None` (and a
    /// line) where WARP refuses a step these tests do not test.
    fn warp_route(device: &ID3D11Device) -> Option<(ID3D12Device, Route)> {
        let adapter = adapter_of(device).expect("WARP's adapter");
        let Ok(device12) = d3d12::device_on(&adapter, Step::PanelDevice) else {
            eprintln!("no D3D12 on WARP here: skipped");
            return None;
        };
        match Route::new(&device12, &device12) {
            Ok(route) => Some((device12, route)),
            Err(refusal) => {
                eprintln!("WARP refused the route ({refusal}): skipped");
                None
            }
        }
    }

    /// WARP: the software rasterizer every Windows has, so these need no GPU.
    fn warp() -> ID3D11Device {
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
        };
        let mut device: Option<ID3D11Device> = None;
        // SAFETY: valid out-params; WARP needs no adapter.
        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_WARP,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[D3D_FEATURE_LEVEL_11_0]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                None,
            )
        }
        .expect("a WARP device");
        device.expect("a WARP device")
    }

    fn texture(device: &ID3D11Device) -> ID3D11Texture2D {
        shared_texture(device, 8, 8, &[0u8; 8 * 8 * 4])
    }

    /// A BGRA texture holding `pixels`, shared by an NT handle as a
    /// duplication's surface is, so D3D12 opens it.
    fn shared_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        pixels: &[u8],
    ) -> ID3D11Texture2D {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED,
            D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC,
            D3D11_USAGE_DEFAULT,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        // SAFETY: a valid desc, `pixels` of `height` rows of `width * 4` bytes,
        // an out-param.
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }
            .expect("a shared texture");
        texture.expect("a shared texture")
    }
}
