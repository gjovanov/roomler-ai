// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17 PR 2 — `copy_readback`: the DXGI-direct arm reads its native
//! frames to the CPU through the panel adapter's D3D12 COPY queue, where the
//! `gpu-cross` child proved that on this host.
//!
//! ## Each frame
//!
//! 1. The arm's D3D11 context signals a fence, which the COPY queue waits on
//!    before it reads the surface the D3D11 device acquired.
//! 2. The COPY queue copies the duplication's surface into a READBACK buffer and
//!    signals a fence of its own.
//! 3. The CPU sees that fence, within [`FENCE_BOUND`].
//! 4. The arm reads the frame's damage and releases it (`ReleaseFrame`).
//! 5. The rows are copied out of the buffer into a buffer of the backend's pool
//!    (`capture::cpu_pool`), which goes back to the pool when the frame drops.
//!
//! None of it runs on the panel adapter's 3D engine, which D3D11's
//! `CopyResource` into a staging texture and its `Map` use (S2b part 2b on
//! neo16's Radeon: 2.59 / 4.33 ms p50 / p90 at 119.9/s, against `Map`'s 5.81 /
//! 9.46 at 111/s). A scaled box (the VideoProcessor's own readback), an FP16
//! desktop (the LUT), GPU frames, the scrap rung and GDI keep their own paths.
//!
//! ## The gate ([`Gate`])
//!
//! | The session's `copy_readback` | `copy_readback`'s verdict for the arm's adapter, under this boot's key | Native BGRA8 frames |
//! |---|---|---|
//! | off: the default, or sent back by `rc_media_legacy` | never read | `Map`: today's calls, in today's order, into today's buffer |
//! | on | none yet, another key's, refused, a stand-in's, or the panel moved to another adapter | `Map` |
//! | on | proven | the COPY queue |
//!
//! The verdict is read when the arm opens, each `reset` included, and again
//! when this process writes one (`encode::gpu_cross::stored`). So a session that
//! started on `Map` because its own child was still running moves to the COPY
//! queue at its next frame once the child's verdict is written, with no reopen
//! (D19's C1). The move is one entry in the session's `rc:media-plan` ladder and
//! one line here.
//!
//! ## A refused step
//!
//! Any step can be refused: the D3D12 device, the queue, a fence, the surface's
//! open, the READBACK buffer. Every refusal writes one line naming the step, one
//! ladder entry, and takes `Map` for `VP_RETRY_AFTER`, after which the COPY queue
//! is tried again (a ladder entry too, `retry`). A session's capture writes at
//! most four ladder entries, each marked `capture` so a viewer names no cell for
//! it ([`crate::media_plan::capture_step`]): a step refused at every retry cannot
//! fill the ladder, and its lines still name every refusal.
//!
//! - **Before the copy was submitted** (the D3D11 signal, the queue's wait on
//!   it, the surface's open, a buffer): nothing runs on the GPU, and this frame
//!   is read by `Map`.
//! - **After it** (`fence_late`, the fence not seen within [`FENCE_BOUND`]; a
//!   `fence` at its signal or wait): the copy may still run, so the frame is
//!   released and dropped, and the next frame's damage reads `Unknown` (the
//!   dropped frame's went with it). What the copy uses is kept until its fence
//!   passes, and no copy starts beside it. D3D12 leaves those lifetimes to the
//!   application: freed under a running copy, they can fault the device (N1).
//!
//! ## What lives where
//!
//! The D3D12 objects are made at the first native BGRA8 frame with the gate
//! proven: never at an open, a `reset`, or a GDI re-climb that hands out no
//! frame. They are the backend's, and live across `reset` with it on the device
//! `reset` then keeps (`Kept`); each new duplication's surface is opened again.
//! A fall to GDI drops the backend and them with it, and the next DXGI backend
//! makes them again at its first frame.

#![cfg(all(
    target_os = "windows",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]

use std::time::{Duration, Instant};

use bson::oid::ObjectId;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11Texture2D};
use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12Device, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter1, IDXGIDevice};
use windows::core::Interface;

use super::d3d12::{self, CopyQueue, D3d11Signal, Fence, Layout, Refusal, Step};
use super::dxgi_direct::VP_RETRY_AFTER;
use crate::capture::FrameData;
use crate::capture::cpu_pool::BytePool;
use crate::encode::gpu_cross as verdict;

/// How long the CPU waits for a frame's copy: about ten times the worst p90 S2b
/// read, 8.98 ms. A copy not seen by then releases its frame and drops it.
pub(crate) const FENCE_BOUND: Duration = Duration::from_millis(100);

/// How long a backend that is dropped waits for a copy still running before it
/// leaves what the copy uses unfreed (N1).
const LET_GO_WAIT: Duration = Duration::from_secs(1);

/// Duplication surfaces kept open in D3D12. A duplication hands out one.
const SURFACES_KEPT: usize = 4;

/// Where the arm reads its native CPU frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Form {
    /// D3D11's `CopyResource` into a staging texture, and `Map`.
    Map,
    /// The COPY queue, into a READBACK buffer.
    CopyReadback,
}

impl Form {
    /// The ladder's word for it.
    pub(crate) fn wire(self) -> &'static str {
        match self {
            Form::Map => "map",
            Form::CopyReadback => "copy_readback",
        }
    }
}

/// A change of form during a session: one ladder entry and one line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Move {
    pub(crate) from: Form,
    pub(crate) to: Form,
    /// `gpu_cross:proven` (the verdict came, D19's C1), `retry` (a refusal's
    /// `VP_RETRY_AFTER` passed), `gpu_cross:<why not>` (a `reset`'s read no
    /// longer proves it), or the name of the step refused.
    pub(crate) why: String,
}

/// Why a move up says it moved, when the verdict came.
const PROVEN: &str = "gpu_cross:proven";
/// ... and when a refusal's wait ran out.
const RETRY: &str = "retry";

/// Which form the next native BGRA8 frame takes. No GPU and no file here: the
/// verdict and the count of verdicts written come in as calls.
#[derive(Debug)]
pub(crate) struct Gate {
    on: bool,
    /// `None` until the first read: where a session starts is no move.
    form: Option<Form>,
    /// What the last read said: `Ok` when proven.
    proof: Result<(), String>,
    /// `encode::gpu_cross::stored` at the last read.
    seen: u64,
    /// When a step was last refused: `Map` until `VP_RETRY_AFTER` has passed.
    refused_at: Option<Instant>,
}

impl Gate {
    pub(crate) fn new(on: bool) -> Self {
        Self {
            on,
            form: None,
            proof: Err("not_read".into()),
            seen: 0,
            refused_at: None,
        }
    }

    pub(crate) fn on(&self) -> bool {
        self.on
    }

    pub(crate) fn form(&self) -> Form {
        self.form.unwrap_or(Form::Map)
    }

    /// The last read's answer: `proven`, or why not.
    pub(crate) fn why(&self) -> &str {
        match &self.proof {
            Ok(()) => "proven",
            Err(why) => why,
        }
    }

    /// At an open, each `reset`'s included: read the verdict. Off reads
    /// nothing. `stored` is the count before the read, so a verdict written
    /// during it is read again at the next frame.
    pub(crate) fn read(
        &mut self,
        stored: u64,
        proof: impl FnOnce() -> Result<(), String>,
        now: Instant,
    ) -> Option<Move> {
        if !self.on {
            return None;
        }
        self.seen = stored;
        self.proof = proof();
        self.settle(now, PROVEN)
    }

    /// Before each native BGRA8 frame is read. On `Map`, a verdict this
    /// process wrote since the last read is read again (the move), and a
    /// refusal's retry comes round. On the COPY queue, or off, nothing is read.
    pub(crate) fn frame(
        &mut self,
        stored: impl FnOnce() -> u64,
        proof: impl FnOnce() -> Result<(), String>,
        now: Instant,
    ) -> Option<Move> {
        if !self.on || self.form() == Form::CopyReadback {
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

    /// A step was refused: `Map`, for `VP_RETRY_AFTER`.
    pub(crate) fn refused(&mut self, step: Step, now: Instant) -> Move {
        self.refused_at = Some(now);
        self.form = Some(Form::Map);
        Move {
            from: Form::CopyReadback,
            to: Form::Map,
            why: step.wire().to_string(),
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
            Form::CopyReadback
        } else {
            Form::Map
        };
        let from = self.form.replace(to)?;
        (from != to).then(|| Move {
            from,
            to,
            why: match to {
                Form::CopyReadback => why_up.to_string(),
                Form::Map => format!("gpu_cross:{}", self.why()),
            },
        })
    }
}

/// What one frame's readback did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    /// Read this frame by `Map`: the switch is off, the gate says `Map`, or a
    /// step was refused before its copy was submitted.
    Map,
    /// The copy is done, and its rows wait in the READBACK buffer for
    /// [`CopyReadback::rows_out`], after the release.
    Copied,
    /// The copy may still run: the frame is released and dropped.
    Dropped,
}

/// What a test replaces: the verdict's read for an adapter's LUID, the count of
/// verdicts written, and the making of the D3D12 objects.
#[derive(Clone, Copy)]
pub(crate) struct Seams {
    pub(crate) proof: fn(i64) -> Result<(), String>,
    pub(crate) stored: fn() -> u64,
    pub(crate) build: fn(&ID3D11Device) -> Result<Path, Refusal>,
}

impl Seams {
    const LIVE: Seams = Seams {
        proof: super::gpu_cross::copy_readback_proof,
        stored: verdict::stored,
        build: Path::build,
    };
}

/// The arm's `copy_readback`: its gate, its D3D12 objects once made, and the
/// pool its frames' buffers come from and go back to.
pub(crate) struct CopyReadback {
    gate: Gate,
    /// The session whose `rc:media-plan` the moves go to.
    session: Option<ObjectId>,
    /// Made at the first native BGRA8 frame the gate lets through.
    path: Option<Path>,
    /// A path whose copy was refused after it was submitted, and may still run:
    /// kept until its fence passes, then let go.
    parked: Option<Path>,
    pool: BytePool,
    /// The last frame was dropped with its damage: the next one says `Unknown`.
    damage_lost: bool,
    /// The first open, for a line's `after_ms`.
    opened: Instant,
    seams: Seams,
}

impl Default for CopyReadback {
    /// Off: what every open starts with, and the whole of it with the switch
    /// off. Nothing is read or made.
    fn default() -> Self {
        Self::new(false, None)
    }
}

impl CopyReadback {
    pub(crate) fn new(on: bool, session: Option<ObjectId>) -> Self {
        Self::with_seams(on, session, Seams::LIVE)
    }

    pub(crate) fn with_seams(on: bool, session: Option<ObjectId>, seams: Seams) -> Self {
        Self {
            gate: Gate::new(on),
            session,
            path: None,
            parked: None,
            pool: BytePool::default(),
            damage_lost: false,
            opened: Instant::now(),
            seams,
        }
    }

    /// Whether this session's `copy_readback` is on. Off, nothing of this runs.
    pub(crate) fn on(&self) -> bool {
        self.gate.on()
    }

    /// FR-135 R17 PR 3 — the ladder's word for how the arm reads a frame on
    /// the CPU now (`map`, or `copy_readback`): `cross_adapter`'s moves go
    /// from it and to it. Off, `map`.
    pub(crate) fn cpu_form(&self) -> &'static str {
        self.gate.form().wire()
    }

    /// Whether D3D12 objects exist, made on this backend's device: `reset`
    /// keeps that device for them.
    pub(crate) fn has_path(&self) -> bool {
        self.path.is_some() || self.parked.is_some()
    }

    /// At an open, each `reset`'s included: read the gate for the adapter
    /// `device` is on. Off, nothing at all. Nothing is made here.
    pub(crate) fn at_open(&mut self, device: &ID3D11Device) {
        if !self.gate.on() {
            return;
        }
        let first = self.gate.form.is_none();
        let seams = self.seams;
        let moved = self.gate.read(
            (seams.stored)(),
            || luid_of(device).and_then(seams.proof),
            Instant::now(),
        );
        if first {
            tracing::info!(
                form = self.gate.form().wire(),
                why = self.gate.why(),
                "DXGI-direct: copy_readback is on for this session (FR-135 R17): its CPU frames are read by this form"
            );
        }
        if let Some(m) = moved {
            self.said(&m);
        }
    }

    /// Across a `reset`: what the rebuilt backend takes over. `same_device`:
    /// the rebuild kept the device the D3D12 objects were made on; else they
    /// go, and are made again at the next frame. The old duplication's surfaces
    /// go either way. A parked path stays parked.
    pub(crate) fn carried(mut self, same_device: bool) -> Self {
        if same_device {
            if let Some(path) = self.path.as_mut() {
                // Idle: every copy's fence was seen before its frame went out.
                path.surfaces.clear();
                tracing::info!(
                    "DXGI-direct: copy_readback's objects live across the rebuild, on the device it kept"
                );
            }
        } else {
            self.path = None;
        }
        self
    }

    /// One native frame's readback, while the frame is held. `src` is the
    /// duplication's surface, `width` × `height` its size, and `bgra` whether it
    /// is BGRA8 (an FP16 desktop keeps `Map`).
    pub(crate) fn read(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        width: u32,
        height: u32,
        bgra: bool,
    ) -> Outcome {
        if !self.gate.on() || !bgra {
            return Outcome::Map;
        }
        self.read_at(device, src, (width, height), Instant::now())
    }

    /// [`Self::read`] at `now`, for a native BGRA8 frame with the switch on.
    fn read_at(
        &mut self,
        device: &ID3D11Device,
        src: &ID3D11Texture2D,
        (width, height): (u32, u32),
        now: Instant,
    ) -> Outcome {
        if self.parked.as_ref().is_some_and(Path::idle) {
            // The refused copy has finished, or its device is gone.
            self.parked = None;
        }
        let seams = self.seams;
        if let Some(m) =
            self.gate
                .frame(seams.stored, || luid_of(device).and_then(seams.proof), now)
        {
            self.said(&m);
        }
        if self.gate.form() != Form::CopyReadback {
            return Outcome::Map;
        }
        if self.parked.is_some() {
            // No copy starts beside one that may still run.
            let still = Refusal::new(Step::FenceLate, "the copy refused before still runs");
            return self.refused(still.after_submit(), now, false);
        }
        if self.path.is_none() {
            match (seams.build)(device) {
                Ok(path) => {
                    tracing::info!(
                        width,
                        height,
                        "DXGI-direct: copy_readback made its COPY queue on the panel's adapter"
                    );
                    self.path = Some(path);
                }
                Err(refusal) => return self.refused(refusal, now, true),
            }
        }
        let Some(path) = self.path.as_mut() else {
            return Outcome::Map;
        };
        match path.copy(src, width, height) {
            Ok(()) => Outcome::Copied,
            Err(refusal) => self.refused(refusal, now, true),
        }
    }

    /// A refused step: its line, its ladder entry, and `Map` until the retry.
    /// A refusal after the submission parks the path and drops the frame;
    /// `fresh` is false for one the parked path already stands for.
    fn refused(&mut self, refusal: Refusal, now: Instant, fresh: bool) -> Outcome {
        let in_flight = refusal.in_flight();
        tracing::warn!(
            step = refusal.step.wire(),
            %refusal,
            in_flight,
            retry_s = VP_RETRY_AFTER.as_secs(),
            "DXGI-direct: copy_readback refused at a step: Map until the retry"
        );
        let m = self.gate.refused(refusal.step, now);
        self.said(&m);
        if !in_flight {
            // Nothing was submitted, and every earlier copy was seen: nothing
            // runs, so what this path holds can go.
            self.path = None;
            return Outcome::Map;
        }
        if fresh {
            self.parked = self.path.take();
            self.damage_lost = true;
            Outcome::Dropped
        } else {
            Outcome::Map
        }
    }

    /// After the release: the rows of the frame [`Self::read`] copied, out of
    /// the READBACK buffer into a buffer of the pool. `None` only if no frame
    /// was copied.
    pub(crate) fn rows_out(&self, width: u32, height: u32) -> Option<FrameData> {
        let (dims, buffer) = self.path.as_ref()?.buffer.as_ref()?;
        if *dims != (width, height) {
            return None;
        }
        let mut bytes = self.pool.take(width as usize * 4 * height as usize);
        buffer.copy_rows(width, height, &mut bytes);
        Some(FrameData::Pooled(self.pool.frame(bytes)))
    }

    /// Whether the last frame was dropped with its damage. Once: the next
    /// frame's damage says every pixel may have changed.
    pub(crate) fn take_damage_lost(&mut self) -> bool {
        std::mem::take(&mut self.damage_lost)
    }

    /// A move's line, and its ladder entry in the session's plan.
    fn said(&self, m: &Move) {
        let after_ms = self.opened.elapsed().as_millis() as u64;
        tracing::info!(
            from = m.from.wire(),
            to = m.to.wire(),
            why = %m.why,
            after_ms,
            "DXGI-direct: copy_readback moved this session's CPU frames"
        );
        if let Some(session) = self.session {
            crate::media_plan::capture_step(session, m.from.wire(), m.to.wire(), &m.why);
        }
    }

    #[cfg(test)]
    pub(crate) fn gate(&self) -> &Gate {
        &self.gate
    }
}

impl Drop for CopyReadback {
    fn drop(&mut self) {
        if let Some(path) = self.parked.take() {
            path.let_go();
        }
    }
}

/// The D3D12 objects the COPY queue reads frames with, on the adapter of the
/// arm's D3D11 device.
pub(crate) struct Path {
    device: ID3D12Device,
    queue: CopyQueue,
    /// Signalled by the arm's D3D11 context, waited on by the queue.
    ready: D3d11Signal,
    /// Signalled by the queue after the copy, waited on by the CPU.
    done: Fence,
    /// The value both fences were last given, one per frame.
    value: u64,
    /// Duplication surfaces opened in D3D12, with the texture each came from.
    surfaces: Vec<(ID3D11Texture2D, ID3D12Resource)>,
    /// The READBACK buffer, and the size it was laid out for.
    buffer: Option<((u32, u32), d3d12::Readback)>,
}

impl Path {
    /// The objects, on the adapter `device11` is on. The D3D12 runtime is
    /// loaded here, the first time a process asks.
    pub(crate) fn build(device11: &ID3D11Device) -> Result<Self, Refusal> {
        let adapter = adapter_of(device11).map_err(|e| Refusal::new(Step::PanelDevice, e))?;
        let device = d3d12::device_on(&adapter, Step::PanelDevice)?;
        let queue = CopyQueue::new(&device)?;
        let ready = D3d11Signal::new(&device, device11)?;
        let done = Fence::new(&device, D3D12_FENCE_FLAG_NONE)?;
        Ok(Self {
            device,
            queue,
            ready,
            done,
            value: 0,
            surfaces: Vec::new(),
            buffer: None,
        })
    }

    /// Copy `src` into the READBACK buffer, after the D3D11 context's signal,
    /// and wait for the copy's fence for at most [`FENCE_BOUND`].
    fn copy(&mut self, src: &ID3D11Texture2D, width: u32, height: u32) -> Result<(), Refusal> {
        let surface = self.surface(src)?;
        if self.buffer.as_ref().map(|(dims, _)| *dims) != Some((width, height)) {
            // Idle: the last copy's fence was seen before its frame went out.
            self.buffer = None;
            let layout = Layout::bgra(&self.device, width, height);
            self.buffer = Some(((width, height), d3d12::Readback::new(&self.device, layout)?));
        }
        self.value += 1;
        let value = self.value;
        let Some((_, buffer)) = self.buffer.as_ref() else {
            return Err(Refusal::new(Step::ReadbackBuffer, "no buffer"));
        };
        self.ready.signal(value)?;
        self.queue.run(
            &[(self.ready.fence(), value)],
            |list| buffer.record(list, &surface),
            (self.done.fence(), value),
        )?;
        self.done.wait(value, FENCE_BOUND)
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
        let opened = d3d12::open_surface(&self.device, src)?;
        if self.surfaces.len() >= SURFACES_KEPT {
            // Idle, as above: no copy reads it.
            self.surfaces.remove(0);
        }
        self.surfaces.push((src.clone(), opened.clone()));
        Ok(opened)
    }

    /// Whether the last copy has finished, or its device is gone (D3D12 then
    /// reads every fence as `u64::MAX`).
    fn idle(&self) -> bool {
        // SAFETY: a read of a live fence.
        unsafe { self.done.fence().GetCompletedValue() >= self.value }
    }

    /// Let a path whose copy may still run go: freed once the copy has
    /// finished, waited for at most [`LET_GO_WAIT`]; past that it is left
    /// unfreed, one frame's objects, rather than freed under a running copy.
    fn let_go(self) {
        if self.idle() || self.done.wait(self.value, LET_GO_WAIT).is_ok() || self.idle() {
            return;
        }
        tracing::warn!(
            wait_ms = LET_GO_WAIT.as_millis() as u64,
            "DXGI-direct: copy_readback's refused copy still runs; what it uses is left unfreed"
        );
        std::mem::forget(self);
    }
}

/// The adapter a D3D11 device is on.
pub(super) fn adapter_of(device: &ID3D11Device) -> windows::core::Result<IDXGIAdapter1> {
    let dxgi: IDXGIDevice = device.cast()?;
    // SAFETY: a plain query on a live device.
    unsafe { dxgi.GetAdapter() }?.cast()
}

/// The LUID of the adapter a D3D11 device is on, as the verdict's walk reads
/// it.
pub(super) fn luid_of(device: &ID3D11Device) -> Result<i64, String> {
    let adapter = adapter_of(device).map_err(|e| format!("no_adapter:{e}"))?;
    // SAFETY: a plain query on a live adapter.
    let desc = unsafe { adapter.GetDesc1() }.map_err(|e| format!("no_adapter:{e}"))?;
    Ok(super::gpu_cross::luid(desc.AdapterLuid))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(start: Instant, secs: u64) -> Instant {
        start + Duration::from_secs(secs)
    }

    fn proven() -> Result<(), String> {
        Ok(())
    }

    fn up(why: &str) -> Option<Move> {
        Some(Move {
            from: Form::Map,
            to: Form::CopyReadback,
            why: why.into(),
        })
    }

    fn down(why: &str) -> Move {
        Move {
            from: Form::CopyReadback,
            to: Form::Map,
            why: why.into(),
        }
    }

    /// Red first, "off is `Map` exactly": with the switch off the gate reads
    /// no verdict and no count, ever, and every frame is `Map`.
    #[test]
    fn off_never_reads_the_verdict_and_stays_on_map() {
        let t0 = Instant::now();
        let mut gate = Gate::new(false);
        let asked = std::cell::Cell::new(0);
        let read = || {
            asked.set(asked.get() + 1);
            proven()
        };
        assert_eq!(gate.read(1, read, t0), None);
        for s in 0..120 {
            let count = || {
                asked.set(asked.get() + 1);
                s
            };
            assert_eq!(gate.frame(count, read, at(t0, s)), None);
            assert_eq!(gate.form(), Form::Map);
        }
        assert_eq!(asked.get(), 0, "off reads nothing");
    }

    /// Red first: on, with no proof (none yet, another key's, refused, a moved
    /// adapter), the gate starts and stays on `Map`; with one it starts on the
    /// COPY queue. Where a session starts is no move.
    #[test]
    fn on_takes_the_copy_queue_only_with_a_proof() {
        let t0 = Instant::now();
        for why in [
            "no_verdict",
            "stale_key",
            "refused:fence_late: at 0, waiting for 1",
            "adapter_moved",
        ] {
            let mut gate = Gate::new(true);
            assert_eq!(gate.read(0, || Err(why.into()), t0), None);
            assert_eq!(gate.form(), Form::Map, "{why}");
            assert_eq!(gate.why(), why);
            assert_eq!(gate.frame(|| 0, || unreachable!(), at(t0, 61)), None);
            assert_eq!(gate.form(), Form::Map, "{why}: no retry without a proof");
        }
        let mut gate = Gate::new(true);
        assert_eq!(gate.read(0, proven, t0), None, "the start is no move");
        assert_eq!(gate.form(), Form::CopyReadback);
    }

    /// Red first, D19's C1 move: a session that started on `Map` moves to the
    /// COPY queue at the first frame after this process writes the proven
    /// verdict, with the verdict read again then, and moves once. A count that
    /// does not move reads nothing.
    #[test]
    fn a_verdict_written_mid_session_moves_the_next_frame() {
        let t0 = Instant::now();
        let mut gate = Gate::new(true);
        assert_eq!(gate.read(4, || Err("no_verdict".into()), t0), None);
        let reads = std::cell::Cell::new(0);
        for s in 1..5 {
            let read = || {
                reads.set(reads.get() + 1);
                proven()
            };
            assert_eq!(gate.frame(|| 4, read, at(t0, s)), None);
        }
        assert_eq!(reads.get(), 0, "no verdict written: nothing read");
        assert_eq!(gate.frame(|| 5, proven, at(t0, 5)), up(PROVEN));
        assert_eq!(gate.form(), Form::CopyReadback);
        assert_eq!(gate.frame(|| 6, || unreachable!(), at(t0, 6)), None);
        // A verdict that does not prove it moves nothing.
        let mut other = Gate::new(true);
        other.read(0, || Err("no_verdict".into()), t0);
        assert_eq!(
            other.frame(|| 1, || Err("refused:surface_open: 0x80070057".into()), t0),
            None
        );
        assert_eq!(other.form(), Form::Map);
    }

    /// Red first: a refused step takes `Map` for `VP_RETRY_AFTER`, naming the
    /// step once; the frame after the wait moves back, `retry`.
    #[test]
    fn a_refused_step_takes_map_until_the_retry() {
        let t0 = Instant::now();
        let mut gate = Gate::new(true);
        gate.read(0, proven, t0);
        assert_eq!(gate.refused(Step::SurfaceOpen, t0), down("surface_open"));
        for s in [1, 30, 59] {
            assert_eq!(gate.frame(|| 0, || unreachable!(), at(t0, s)), None);
            assert_eq!(gate.form(), Form::Map);
        }
        assert_eq!(gate.frame(|| 0, || unreachable!(), at(t0, 60)), up(RETRY));
        assert_eq!(gate.form(), Form::CopyReadback);
    }

    /// A `reset`'s read that no longer proves it (a driver update moved the
    /// key) moves back to `Map`, and says why.
    #[test]
    fn a_reset_that_reads_no_proof_moves_back() {
        let t0 = Instant::now();
        let mut gate = Gate::new(true);
        gate.read(0, proven, t0);
        assert_eq!(
            gate.read(0, || Err("stale_key".into()), at(t0, 9)),
            Some(down("gpu_cross:stale_key"))
        );
        assert_eq!(gate.form(), Form::Map);
    }

    /// Red first: a step refused at every retry, ten rounds, climbs and falls
    /// twenty times; the session's ladder takes four of them
    /// (`media_plan::capture_step`).
    #[test]
    fn a_step_refused_at_every_retry_moves_twice_a_round() {
        let t0 = Instant::now();
        let mut gate = Gate::new(true);
        gate.read(0, proven, t0);
        let mut moves = Vec::new();
        let mut now = t0;
        for _ in 0..10 {
            moves.push(gate.refused(Step::FenceLate, now));
            now += VP_RETRY_AFTER;
            moves.extend(gate.frame(|| 0, || unreachable!(), now));
        }
        assert_eq!(moves.len(), 20);
        assert!(
            moves
                .chunks(2)
                .all(|m| m[0] == down("fence_late") && Some(&m[1]) == up(RETRY).as_ref())
        );
    }

    /// Red first: the D3D12 objects are made at the first frame the gate lets
    /// through, never at an open or a `reset` that hands out no frame. With a
    /// builder that counts and refuses, on WARP's D3D11 device.
    #[test]
    fn nothing_is_made_before_a_frame() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static BUILT: AtomicUsize = AtomicUsize::new(0);
        fn counting(_: &ID3D11Device) -> Result<Path, Refusal> {
            BUILT.fetch_add(1, Ordering::SeqCst);
            Err(Refusal::new(Step::PanelDevice, "a stand-in builder"))
        }
        let seams = Seams {
            proof: |_| Ok(()),
            stored: || 0,
            build: counting,
        };
        let device = warp();
        let mut copy = CopyReadback::with_seams(true, None, seams);
        copy.at_open(&device);
        assert_eq!(copy.gate().form(), Form::CopyReadback);
        let mut copy = copy.carried(true);
        copy.at_open(&device);
        let mut copy = copy.carried(false);
        copy.at_open(&device);
        assert_eq!(
            BUILT.load(Ordering::SeqCst),
            0,
            "an open and two resets make nothing"
        );
        let texture = texture(&device);
        assert_eq!(copy.read(&device, &texture, 8, 8, true), Outcome::Map);
        assert_eq!(
            BUILT.load(Ordering::SeqCst),
            1,
            "the first frame makes them"
        );
        assert_eq!(
            copy.gate().form(),
            Form::Map,
            "refused: Map until the retry"
        );
        // An FP16 frame never asks, nor does a session with the switch off.
        let mut fp16 = CopyReadback::with_seams(true, None, seams);
        fp16.at_open(&device);
        assert_eq!(fp16.read(&device, &texture, 8, 8, false), Outcome::Map);
        let mut off = CopyReadback::with_seams(false, None, seams);
        off.at_open(&device);
        assert_eq!(off.read(&device, &texture, 8, 8, true), Outcome::Map);
        assert_eq!(BUILT.load(Ordering::SeqCst), 1);
    }

    /// Red first: a fence not seen within [`FENCE_BOUND`] is `fence_late`,
    /// refused after its copy was submitted, so the frame is dropped and what
    /// the copy uses is kept. On WARP's D3D12 device, a fence nothing signals.
    #[test]
    fn a_fence_not_seen_within_the_bound_is_late_and_in_flight() {
        let device = warp();
        let adapter = adapter_of(&device).expect("WARP's adapter");
        let Ok(device12) = d3d12::device_on(&adapter, Step::PanelDevice) else {
            eprintln!("no D3D12 on WARP here: skipped");
            return;
        };
        let fence = Fence::new(&device12, D3D12_FENCE_FLAG_NONE).unwrap();
        let started = Instant::now();
        let refusal = fence.wait(1, FENCE_BOUND).unwrap_err();
        let waited = started.elapsed();
        assert_eq!(refusal.step, Step::FenceLate);
        assert!(refusal.in_flight());
        assert!(waited >= FENCE_BOUND, "{waited:?}");
        assert!(waited < FENCE_BOUND * 5, "{waited:?}");
        assert_eq!(FENCE_BOUND, Duration::from_millis(100));
    }

    /// Red first, "a fence not seen within 100 ms releases the frame and drops
    /// it": a refusal after the copy was submitted drops this frame, takes
    /// `Map` until the retry, and the next delivered frame's damage reads
    /// `Unknown`, once. A refusal before the submission reads this frame by
    /// `Map`, and loses no damage.
    #[test]
    fn a_copy_refused_after_its_submission_drops_its_frame() {
        let seams = Seams {
            proof: |_| Ok(()),
            stored: || 0,
            build: never,
        };
        let t0 = Instant::now();
        let mut copy = CopyReadback::with_seams(true, None, seams);
        copy.gate.read(0, proven, t0);
        let late = Refusal::new(Step::FenceLate, "at 0, waiting for 1, after 100 ms");
        assert_eq!(
            copy.refused(late.after_submit(), t0, true),
            Outcome::Dropped
        );
        assert_eq!(copy.gate().form(), Form::Map);
        assert!(copy.take_damage_lost());
        assert!(!copy.take_damage_lost(), "once");
        let mut copy = CopyReadback::with_seams(true, None, seams);
        copy.gate.read(0, proven, t0);
        let before = Refusal::new(Step::Fence, "the D3D11 signal");
        assert_eq!(copy.refused(before, t0, true), Outcome::Map);
        assert!(!copy.take_damage_lost());
        assert_eq!(copy.gate().form(), Form::Map);
    }

    /// N1 in a session: what a copy refused after its submission uses is kept
    /// (parked) while the copy may run, a `reset` keeps the device it runs on,
    /// no copy starts beside it, and it goes once its fence passes. On WARP's
    /// D3D12 device, with a fence nothing has signalled.
    #[test]
    fn a_parked_copy_holds_the_queue_until_its_fence_passes() {
        let device = warp();
        let Ok(mut path) = Path::build(&device) else {
            eprintln!("no D3D12 on WARP here: skipped");
            return;
        };
        // A copy was submitted, its fence not reached.
        path.value = 1;
        let seams = Seams {
            proof: |_| Ok(()),
            stored: || 0,
            build: never,
        };
        let t0 = Instant::now();
        let mut copy = CopyReadback::with_seams(true, None, seams);
        copy.gate.read(0, proven, t0);
        copy.path = Some(path);
        let late = Refusal::new(Step::FenceLate, "at 0, waiting for 1, after 100 ms");
        assert_eq!(
            copy.refused(late.after_submit(), t0, true),
            Outcome::Dropped
        );
        assert!(copy.path.is_none() && copy.parked.is_some());
        assert!(copy.has_path(), "a reset keeps the device the copy runs on");
        let texture = texture(&device);
        let retry = t0 + VP_RETRY_AFTER;
        assert_eq!(copy.read_at(&device, &texture, (8, 8), retry), Outcome::Map);
        assert!(
            copy.parked.is_some(),
            "still running: kept, and nothing new made"
        );
        let parked = copy.parked.as_ref().expect("parked");
        // SAFETY: a CPU signal of a live fence.
        unsafe { parked.done.fence().Signal(1) }.expect("a CPU signal");
        let later = retry + Duration::from_secs(1);
        assert_eq!(copy.read_at(&device, &texture, (8, 8), later), Outcome::Map);
        assert!(copy.parked.is_none(), "its fence passed: let go");
        assert!(!copy.has_path());
    }

    /// Red first: a step refused at every retry for ten rounds writes one warn
    /// line per refusal, each naming the step, and four ladder entries in the
    /// session's plan.
    #[test]
    fn every_refusal_names_its_step_and_the_ladder_takes_four() {
        fn refusing(_: &ID3D11Device) -> Result<Path, Refusal> {
            Err(Refusal::new(Step::SurfaceOpen, "0x80070057"))
        }
        let seams = Seams {
            proof: |_| Ok(()),
            stored: || 0,
            build: refusing,
        };
        let device = warp();
        let texture = texture(&device);
        let session = ObjectId::new();
        let log = roomler_log_capture::Captured::default();
        let subscriber = roomler_log_capture::fmt(log.clone())
            .with_target(false)
            .finish();
        let ladder = crate::media_plan::test_ladder(session, || {
            roomler_log_capture::with_default(subscriber, || {
                let mut copy = CopyReadback::with_seams(true, Some(session), seams);
                copy.at_open(&device);
                let mut now = Instant::now();
                for _ in 0..10 {
                    assert_eq!(copy.read_at(&device, &texture, (8, 8), now), Outcome::Map);
                    now += VP_RETRY_AFTER;
                }
            })
        });
        let text = log.saw("copy_readback refused at a step");
        let refusals: Vec<&str> = text
            .lines()
            .filter(|l| l.contains("copy_readback refused at a step"))
            .collect();
        assert_eq!(refusals.len(), 10, "{text}");
        assert!(
            refusals.iter().all(|l| l.contains("surface_open")),
            "{text}"
        );
        assert_eq!(ladder.len(), 4, "{ladder:?}");
        assert!(
            ladder.iter().all(|s| s.kind == Some("capture")),
            "{ladder:?}"
        );
        assert_eq!(
            (
                ladder[0].from.as_str(),
                ladder[0].to.as_str(),
                ladder[0].why.as_str()
            ),
            ("copy_readback", "map", "surface_open")
        );
        assert_eq!(
            (
                ladder[1].from.as_str(),
                ladder[1].to.as_str(),
                ladder[1].why.as_str()
            ),
            ("map", "copy_readback", "retry")
        );
    }

    /// The arm's own readback end to end, on WARP: the COPY queue reads a BGRA
    /// texture shared as the duplication's surface is into the READBACK buffer,
    /// and its rows come out packed, into a buffer of the pool, equal to what
    /// the texture holds. The width is odd, so the buffer's rows are padded and
    /// the copy out must skip the padding. Then a `reset` on the device it keeps:
    /// the same objects, the surface opened again, the same buffer back from
    /// the pool; and a rebuild on another device lets them go.
    #[test]
    fn the_copy_queue_reads_back_what_the_texture_holds() {
        let device = warp();
        let (w, h) = (37u32, 21u32);
        let pattern: Vec<u8> = (0..h)
            .flat_map(|y| (0..w).flat_map(move |x| [x as u8, y as u8, (x ^ y) as u8, 0xff]))
            .collect();
        let src = shared_texture(&device, w, h, &pattern);
        let seams = Seams {
            proof: |_| Ok(()),
            stored: || 0,
            build: Path::build,
        };
        let mut copy = CopyReadback::with_seams(true, None, seams);
        copy.at_open(&device);
        let outcome = copy.read(&device, &src, w, h, true);
        if outcome != Outcome::Copied {
            eprintln!("WARP refused a step of the copy ({outcome:?}): skipped");
            return;
        }
        let Some(FrameData::Pooled(rows)) = copy.rows_out(w, h) else {
            panic!("no pooled rows");
        };
        assert_eq!(rows.bytes(), pattern.as_slice());
        let at = rows.bytes().as_ptr();
        let mut copy = copy.carried(true);
        assert!(copy.path.as_ref().is_some_and(|p| p.surfaces.is_empty()));
        copy.at_open(&device);
        drop(rows);
        assert_eq!(copy.read(&device, &src, w, h, true), Outcome::Copied);
        let Some(FrameData::Pooled(again)) = copy.rows_out(w, h) else {
            panic!("no pooled rows after the reset");
        };
        assert_eq!(again.bytes(), pattern.as_slice());
        assert_eq!(
            again.bytes().as_ptr(),
            at,
            "the same buffer, back from the pool"
        );
        let copy = copy.carried(false);
        assert!(
            !copy.has_path(),
            "another device: made again at its first frame"
        );
    }

    /// A BGRA texture holding `bytes`, shared as the duplication's surface is
    /// (an NT handle), as the `gpu-cross` child's stand-in.
    fn shared_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
        bytes: &[u8],
    ) -> ID3D11Texture2D {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED,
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
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: width * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        // SAFETY: a full desc, initial data of `height` rows of `width * 4`
        // bytes that outlives the call, and a valid out-param.
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }
            .expect("a shared texture");
        texture.expect("a shared texture")
    }

    fn never(_: &ID3D11Device) -> Result<Path, Refusal> {
        unreachable!("no D3D12 objects are made here")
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
        use windows::Win32::Graphics::Direct3D11::{D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT};
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
        };
        let desc = D3D11_TEXTURE2D_DESC {
            Width: 8,
            Height: 8,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: 0,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture = None;
        // SAFETY: a valid desc, no initial data, an out-param.
        unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }.expect("a texture");
        texture.expect("a texture")
    }

    impl CopyReadback {
        /// The tests' stand-in for a buffer an earlier frame left in the pool:
        /// `len` bytes, each `byte`, so the next frame's rows land on it and a
        /// byte the copy leaves unwritten shows.
        pub(crate) fn prime_pool(&self, len: usize, byte: u8) {
            let mut bytes = self.pool.take(len);
            bytes.fill(byte);
            drop(self.pool.frame(bytes));
        }
    }
}
