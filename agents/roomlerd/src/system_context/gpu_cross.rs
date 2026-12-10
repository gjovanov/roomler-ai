// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17 — the `gpu-cross` child: one frame the panel's output hands out,
//! through the D3D12 copies ([`super::d3d12`]), each compared with D3D11's copy
//! and `Map` of the same frame. The verdict, its key and what a run leaves are
//! in `encode::gpu_cross`.
//!
//! What the child does, step by step (`ROOMLER_CAPS_PROGRESS:gpu-cross:<step>`):
//!
//! | Step | What | A failure |
//! |---|---|---|
//! | (before) | binds `WinSta0` and the input desktop, which must be `Default`; reads the pair | could not try: `desktop`, a wait, when the desktop is not `Default`; `bind` when binding failed |
//! | `duplicate` | a D3D11 device on the panel's adapter, `DuplicateOutput`, a first frame within 5 s | could not try: `no frame in 5 s` |
//! | `reference` | from the first frame on, within the same 5 s, frames until one can tell a copy (`encode::gpu_cross::pick`, #4921): D3D11's `CopyResource` and `Map` of each frame read, which must hold two colours, as a frame of one tells no copy from none. A later frame that only the pointer moved goes back unread | could not try, naming the frames seen; or the call that failed, D3D11's readback, or `AcquireNextFrame` once the duplication is lost |
//! | `readback` | `copy_readback`: the panel adapter's COPY queue copies the frame to a READBACK buffer, after the D3D11 context's signal, and the bytes are compared | `copy_readback` refused, naming the D3D12 step. At `fence` or `fence_late` the copy may still run: no `carry`, every cell takes that refusal, and what the copy uses is kept until the child exits |
//! | `carry` | with a second, NVIDIA adapter and NVENC cells to prove: the panel's COPY queue copies the frame into a buffer in a cross-adapter heap; the frame goes back once the CPU sees that fence; the NVIDIA adapter's COPY queue copies the buffer into a landing texture; the bytes are compared | every cell's `cross_adapter` refused, naming the step |
//! | `encode:<cell>` | that cell, opened at even sides on the landing texture's device, takes landed frames as its GPU input and encodes two | that cell's `cross_adapter` refused |
//!
//! The frame stays in this process's memory, is compared there, and is never
//! stored or sent. A fault inside any step ends this process, which is the
//! child's whole point: the parent caches `refused` at that step and goes on.
//!
//! A `could_not_try` names its step and, where Windows returned one, the
//! HRESULT: `could_not_try:duplicate:0x887A0022 (DuplicateOutput)`. The steps
//! before `duplicate` are `desktop` (a wait, never counted), `bind` and `pair`.
//!
//! The session's trigger ([`at_session_start`]) and the host it runs on
//! ([`Worker`]) are here too: the rules are `encode::gpu_cross::trigger`'s.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::LUID;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED, D3D11_RESOURCE_MISC_SHARED_NTHANDLE,
    D3D11_SUBRESOURCE_DATA, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{D3D12_FENCE_FLAG_NONE, ID3D12Device, ID3D12Resource};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use super::d3d12::{
    self, CopyQueue, D3d11Signal, Fence, Layout, NotLanded, Readback, Refusal, Route, Step,
};
use crate::encode::gpu_cross::trigger::{self, Host};
use crate::encode::gpu_cross::{
    self as verdict, ChildRun, CrossFile, CrossKey, Form, Line, Out, Pair, Seen, Source, pick,
};
use crate::media_paths::MediaPaths;

/// How long the CPU waits on one copy's fence. A session's readback allows 100 ms
/// a frame (`super::copy_readback::FENCE_BOUND`); a proof run once allows more.
const FENCE_WAIT: Duration = Duration::from_secs(1);
/// One `AcquireNextFrame` wait: the pick's 5 s are read between two.
const ACQUIRE_WAIT_MS: u32 = 100;
/// The stand-in texture's size: even, as NVENC needs.
const STAND_IN: (u32, u32) = (1280, 720);

/// The adapters this boot lists, in `EnumAdapters1`'s order, as the key reads
/// them, and the panel's output.
pub(crate) struct Adapters {
    pub(crate) seen: Vec<Seen>,
    list: Vec<IDXGIAdapter1>,
    panel_output: Option<IDXGIOutput>,
}

/// Enumerate the adapters. The panel's is the one the DXGI-direct arm binds
/// to, found by the arm's own rule (`dxgi_direct::find_primary_output`).
pub(crate) fn adapters() -> Result<Adapters, String> {
    // SAFETY: DXGI's factory and adapter enumeration; every out-value is owned
    // by the interfaces returned.
    unsafe {
        let factory: IDXGIFactory1 =
            CreateDXGIFactory1().map_err(|e| format!("{} (CreateDXGIFactory1)", hresult(&e)))?;
        let panel = super::dxgi_direct::find_primary_output(&factory);
        let panel_luid = panel
            .as_ref()
            .and_then(|(adapter, _, _)| adapter.GetDesc1().ok())
            .map(|d| luid(d.AdapterLuid));
        let mut seen = Vec::new();
        let mut list = Vec::new();
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let id = luid(desc.AdapterLuid);
            seen.push(Seen {
                vendor: desc.VendorId,
                device: desc.DeviceId,
                subsys: desc.SubSysId,
                driver: adapter
                    .CheckInterfaceSupport(&IDXGIDevice::IID)
                    .unwrap_or(0),
                luid: id,
                software: desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0,
                owns_panel: Some(id) == panel_luid,
            });
            list.push(adapter);
        }
        Ok(Adapters {
            seen,
            list,
            panel_output: panel.map(|(_, output, _)| output),
        })
    }
}

/// The key this boot: `None` when no hardware adapter owns the panel.
pub(crate) fn key_now() -> Result<Option<CrossKey>, String> {
    Ok(verdict::pair_from(&adapters()?.seen).map(CrossKey::for_pair))
}

pub(crate) fn luid(l: LUID) -> i64 {
    (i64::from(l.HighPart) << 32) | i64::from(l.LowPart)
}

/// An HRESULT as the field reads it: `0x887A0022`.
fn hresult(e: &windows::core::Error) -> String {
    format!("0x{:08X}", e.code().0 as u32)
}

/// Why the child could not try, at which step ([`Line::CouldNotTry`]).
struct NotTried {
    step: &'static str,
    why: String,
}

impl NotTried {
    fn at(step: &'static str, why: impl Into<String>) -> Self {
        Self {
            step,
            why: why.into(),
        }
    }

    /// A Windows call that failed: its HRESULT, then the call.
    fn call(step: &'static str, call: &str, e: &windows::core::Error) -> Self {
        Self::at(step, format!("{} ({call})", hresult(e)))
    }

    /// An error that may carry a Windows call's HRESULT.
    fn any(step: &'static str, call: &str, e: &anyhow::Error) -> Self {
        match e.downcast_ref::<windows::core::Error>() {
            Some(e) => Self::call(step, call, e),
            None => Self::at(step, format!("{call}: {e}")),
        }
    }
}

/// The child's whole run: every line said as it goes, then `done`.
pub(crate) fn prove(out: &Out, cells: &[String], source: Source) {
    if let Err(not) = prove_on(out, cells, source) {
        out.line(&Line::could_not_try(not.step, not.why));
    }
    out.line(&Line::Done);
}

fn prove_on(out: &Out, cells: &[String], source: Source) -> Result<(), NotTried> {
    if source == Source::Duplicate {
        bind_to_default().map_err(|unbound| {
            let (step, why) = unbound.could_not_try(is_system());
            NotTried::at(step, why)
        })?;
    }
    let adapters = adapters().map_err(|why| NotTried::at("pair", why))?;
    let (panel_at, encoder_at) = verdict::pair_at(&adapters.seen)
        .ok_or_else(|| NotTried::at("pair", "no hardware adapter owns the panel"))?;
    out.line(&Line::Pair(Pair {
        panel: adapters.seen[panel_at].ids(),
        encoder: encoder_at.map(|i| adapters.seen[i].ids()),
    }));
    let panel_adapter = &adapters.list[panel_at];

    out.step("duplicate");
    // SAFETY: a live adapter from the enumeration above.
    let (device11, context) = unsafe { super::dxgi_direct::create_device_on(panel_adapter) }
        .map_err(|e| NotTried::call("duplicate", "D3D11CreateDevice", &e))?;
    // From the first frame on, the step is `reference` (`reference_step`).
    let (mut held, reference) = match source {
        Source::Duplicate => {
            let output = adapters
                .panel_output
                .as_ref()
                .ok_or_else(|| NotTried::at("duplicate", "no output at the desktop's origin"))?;
            let mut duplicated = Duplicated::open(output, &device11, out)?;
            let picked = take_one(out, &mut duplicated)?;
            (
                Held::kept(picked.frame, Some(duplicated.duplication)),
                picked.reference,
            )
        }
        Source::StandIn => {
            let picked = take_one(out, &mut StandIn::new(&device11, out)?)?;
            (Held::kept(picked.frame, None), picked.reference)
        }
    };
    let (width, height) = held.dims;
    out.step_done();

    out.step("readback");
    let started = Instant::now();
    let panel = Panel::open(panel_adapter, &device11, &held.texture);
    let readback = panel
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|p| p.readback(&reference, width, height));
    let mut in_flight = readback.as_ref().is_err_and(Refusal::in_flight);
    let for_carry = carry_after(&readback).and_then(|()| panel.as_ref().map_err(Clone::clone));
    out.line(&Line::Form {
        form: Form::CopyReadback,
        verdict: verdict_of(readback),
        ms: ms(started),
    });
    out.step_done();

    if let (Some(encoder_at), false) = (encoder_at, cells.is_empty()) {
        let (landed, carry_ms) = match for_carry {
            Ok(panel) => {
                out.step("carry");
                let started = Instant::now();
                let landed = carry(
                    panel,
                    &adapters.list[encoder_at],
                    &mut held,
                    &reference,
                    width,
                    height,
                );
                let carry_ms = ms(started);
                out.step_done();
                (landed, carry_ms)
            }
            // The readback's copy may still run, or the panel never opened:
            // no carry on that device (N1).
            Err(refusal) => (Err(refusal), 0),
        };
        match landed {
            Err(refusal) => {
                in_flight |= refusal.in_flight();
                for cell in cells {
                    out.line(&Line::Form {
                        form: Form::CrossAdapter(cell.clone()),
                        verdict: verdict_of(Err(refusal.clone())),
                        ms: carry_ms,
                    });
                }
            }
            Ok(landed) => {
                // Even sides for NVENC's GPU input (N3): no odd native size is proven.
                let (fed_width, fed_height) = verdict::even_dims(width, height);
                for cell in cells {
                    out.step(&format!("encode:{cell}"));
                    let started = Instant::now();
                    let fed = feed(cell, &landed, fed_width, fed_height);
                    out.line(&Line::Form {
                        form: Form::CrossAdapter(cell.clone()),
                        verdict: match fed {
                            Ok(()) => verdict::Verdict::Proven,
                            Err(e) => verdict::Verdict::Refused(format!("encode: {e}")),
                        },
                        ms: carry_ms + ms(started),
                    });
                    out.step_done();
                }
            }
        }
    }
    if in_flight {
        // A copy may still read the frame or write what the panel's device
        // opened: all of it goes with the process (N1).
        keep_until_exit((panel, held, context, device11));
    } else {
        drop(held);
    }
    Ok(())
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

/// N1: `carry` is skipped after a refusal that came once the readback's copy was
/// submitted ([`Refusal::in_flight`]: `fence_late`, or a `fence` at `done`'s
/// signal or its wait), and every cell takes that refusal: nothing more goes on
/// that device. A `fence` refused before the submission (the D3D11 signal, the
/// queue's wait on it) leaves the device idle, and `carry` runs, as after any other.
fn carry_after(readback: &Result<(), Refusal>) -> Result<(), Refusal> {
    match readback {
        Err(refusal) if refusal.in_flight() => Err(refusal.clone()),
        _ => Ok(()),
    }
}

/// Keep `objects` until this process exits (N1). After a refusal that came once
/// a copy was submitted ([`Refusal::in_flight`]) the copy may still read or write
/// them, and D3D12 leaves their lifetimes to us: freed under the copy, they can
/// fault the GPU, an engine reset beside the live session. The child prints its
/// verdicts and exits right after, so the leak lasts that long.
fn keep_until_exit<T>(objects: T) {
    std::mem::forget(objects);
}

fn verdict_of(result: Result<(), Refusal>) -> verdict::Verdict {
    match result {
        Ok(()) => verdict::Verdict::Proven,
        Err(refusal) => verdict::Verdict::Refused(refusal.to_string()),
    }
}

/// Bind this thread to the input desktop, as the SYSTEM capture's own thread
/// does (`WinSta0`, then `OpenInputDesktop` with the rights it asks), and go
/// on only if it is `Default`. Which failure is a wait and which a try is
/// [`verdict::Unbound::could_not_try`]'s (F1). The child is one thread here,
/// so its window station is its own to set.
fn bind_to_default() -> Result<(), verdict::Unbound> {
    use verdict::Unbound::{Denied, Failed};
    super::desktop_rebind::attach_to_winsta0().map_err(|e| Failed(format!("WinSta0: {e}")))?;
    let desktop = crate::win_service::desktop::open_input_desktop_for_injection()
        .map_err(|e| Failed(format!("the input desktop: {e}")))?
        .ok_or(Denied)?;
    super::desktop_rebind::set_thread_desktop(&desktop)
        .map_err(|e| Failed(format!("the input desktop: {e}")))?;
    // A handle a thread is bound to cannot close (`ERROR_BUSY`): it goes with
    // the process.
    std::mem::forget(desktop);
    let name = crate::win_service::desktop::current_thread_desktop_name()
        .map_err(|e| Failed(format!("the input desktop's name: {e}")))?;
    verdict::bound_to(&name)
}

/// Whether this process runs as SYSTEM. Unknown reads as SYSTEM: only a
/// process known not to be one may take a refusal as a wait.
fn is_system() -> bool {
    !matches!(
        super::worker_role::probe_self(),
        Ok(super::worker_role::WorkerRole::User)
    )
}

/// This worker process's one child (D19: one child at a time per worker
/// process; two workers that overlap at a session switch can each run one).
static ONE_CHILD: AtomicBool = AtomicBool::new(false);

/// The SYSTEM worker, as the trigger sees it.
pub(crate) struct Worker;

impl Host for Worker {
    fn on_default(&self) -> Result<(), String> {
        console_on_default()
    }

    fn key(&self) -> Result<CrossKey, String> {
        key_now()?.ok_or_else(|| "no hardware adapter owns the panel".to_string())
    }

    fn cells(&self) -> Vec<String> {
        verdict::cells_to_prove(proven_nvenc(), &crate::encode::cells::learned())
    }

    fn load(&self) -> Option<CrossFile> {
        verdict::path().and_then(|path| verdict::load(&path))
    }

    fn store(&self, file: &CrossFile) -> Result<(), String> {
        let path = verdict::path().ok_or_else(|| "no directory for the verdict".to_string())?;
        verdict::store(&path, file).map_err(|e| e.to_string())
    }

    fn run(&self, cells: &[String], stop: &dyn Fn() -> bool) -> ChildRun {
        crate::encode::caps::run_gpu_cross(
            cells,
            &crate::encode::caps::GpuCrossKnobs::default(),
            stop,
        )
    }

    fn now_unix(&self) -> u64 {
        crate::encode::caps_cache::now_unix()
    }

    fn one_child(&self) -> &AtomicBool {
        &ONE_CHILD
    }

    fn tick(&self) -> Duration {
        Duration::from_secs(1)
    }
}

/// The NVENC cells whose GPU-input form the `gpu` phase proved.
#[cfg(feature = "ffmpeg-encoder")]
fn proven_nvenc() -> Vec<String> {
    crate::encode::ffmpeg::gpu_input::proven_nvenc()
}

#[cfg(not(feature = "ffmpeg-encoder"))]
fn proven_nvenc() -> Vec<String> {
    Vec::new()
}

/// Whether the console's input desktop is `Default` now, and why not, read
/// without binding anything (A3 item 2): `OpenInputDesktop` as the
/// field-proven read opens it (`win_service::desktop::open_input_desktop`,
/// `GENERIC_READ`), its name, and the handle closed.
///
/// Until the session's capture or input thread attaches this process to
/// `WinSta0`, the worker sits on the service's window station, whose own
/// `Default` that read returns whatever the console shows (`lock_state.rs`,
/// FR-34 P3b). So the console's lock is asked first, as every caller asks it
/// (FR-164, `lock_state::console_lock`: WTS, which holds from any station,
/// then the desktop's name where WTS cannot answer): a lock reads as a wait,
/// and so does a lock neither can read. The child reads its own desktop
/// again before it tries.
fn console_on_default() -> Result<(), String> {
    let lock = crate::lock_state::console_lock(crate::lock_state::Caller::GpuCross);
    if lock.is_locked() {
        return Err(format!(
            "the console is locked (source={})",
            lock.source_word()
        ));
    }
    if lock.neither() {
        return Err("the console's lock cannot be read (source=none)".into());
    }
    // No thread is bound to this handle, so it closes when it drops.
    let desktop = crate::win_service::desktop::open_input_desktop()
        .map_err(|e| format!("the input desktop: {e}"))?
        .ok_or_else(|| "the input desktop: OpenInputDesktop refused".to_string())?;
    let name = crate::win_service::desktop::desktop_name_of(desktop.raw())
        .map_err(|e| format!("the input desktop's name: {e}"))?;
    verdict::desktop_allows(&name)
}

/// D19 = C: at a consented session's start (`peer.rs`, right after its
/// `rc:media-plan` starts), the proof on a thread of its own, if the session's
/// switches ask for it and this process is the SYSTEM worker. Q3's answer A:
/// the build's DXGI-direct arm (this module's gate) and the worker's role
/// stand for the capture arm; the child's own duplication decides the rest.
pub(crate) fn at_session_start(
    session_id: bson::oid::ObjectId,
    paths: &MediaPaths,
    end: tokio_util::sync::CancellationToken,
) {
    if !trigger::wanted(paths) {
        return;
    }
    if !matches!(
        super::worker_role::probe_self(),
        Ok(super::worker_role::WorkerRole::SystemContext)
    ) {
        return;
    }
    trigger::start(
        paths,
        Arc::new(Worker),
        move || end.is_cancelled(),
        move |state| crate::media_plan::gpu_cross(session_id, state),
    );
}

/// A frame's texture and its size.
struct Surface {
    texture: ID3D11Texture2D,
    dims: (u32, u32),
}

/// The frame to prove on, from `source` (#4921, `encode::gpu_cross::pick`):
/// within 5 s of its start, the first that can tell a copy, with D3D11's copy
/// of it. The frames taken are said either way ([`Line::Frames`]).
fn take_one<D>(out: &Out, source: &mut D) -> Result<pick::Picked<Surface>, NotTried>
where
    D: pick::Duplication<Frame = Surface, Error = NotTried>,
{
    let (picked, frames) = pick::pick(source, pick::FRAME_WAIT);
    out.line(&Line::Frames(frames.clone()));
    picked?.ok_or_else(|| not_picked(&frames))
}

/// No frame kept in 5 s: could not try at `duplicate` when none came, at
/// `reference`, naming them, when none could tell a copy. Either is counted,
/// and a still desktop of one colour (a blank lock screen) reads so too.
fn not_picked(frames: &pick::Frames) -> NotTried {
    let (step, why) = frames.could_not_try(pick::FRAME_WAIT);
    NotTried::at(step, why)
}

/// The first frame came: the step moves from `duplicate` to `reference`, so
/// that a death from here on names `reference`, as before #4921.
fn reference_step(out: &Out) {
    out.step_done();
    out.step("reference");
}

/// D3D11's `CopyResource` and `Map` of `frame`: what every copy is compared
/// with.
fn read_reference(device: &ID3D11Device, frame: &Surface) -> Result<Vec<u8>, NotTried> {
    let (width, height) = frame.dims;
    crate::capture::gpu_frame::read_texture(device, &frame.texture, width, height)
        .map_err(|e| NotTried::any("reference", "D3D11's readback", &e))
}

/// The panel's output, duplicated on the child's D3D11 device: the frames
/// [`take_one`] picks from.
struct Duplicated<'a> {
    duplication: IDXGIOutputDuplication,
    device: &'a ID3D11Device,
    out: &'a Out,
    started: Instant,
    /// The step `take`'s failures name, as `PROGRESS` names it: `duplicate`
    /// until the first frame came, then `reference`, so that a duplication
    /// lost mid-pick (a lock, a mode change) does not read as no frame came.
    step: &'static str,
}

impl<'a> Duplicated<'a> {
    /// `output` duplicated on `device`, which must be on the output's adapter.
    fn open(
        output: &IDXGIOutput,
        device: &'a ID3D11Device,
        out: &'a Out,
    ) -> Result<Self, NotTried> {
        let output: IDXGIOutput1 = output
            .cast()
            .map_err(|e| NotTried::call("duplicate", "IDXGIOutput1", &e))?;
        // SAFETY: a live output and a device on its adapter.
        let duplication = unsafe { output.DuplicateOutput(device) }
            .map_err(|e| NotTried::call("duplicate", "DuplicateOutput", &e))?;
        Ok(Self {
            duplication,
            device,
            out,
            started: Instant::now(),
            step: "duplicate",
        })
    }
}

impl pick::Duplication for Duplicated<'_> {
    type Frame = Surface;
    type Error = NotTried;

    fn take(&mut self) -> Result<Option<(Surface, pick::Offered)>, NotTried> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: valid out-params; a frame acquired here goes back through
        // `give_back`, or through `Held::release` once kept.
        let acquired = unsafe {
            self.duplication
                .AcquireNextFrame(ACQUIRE_WAIT_MS, &mut info, &mut resource)
        };
        match acquired {
            Ok(()) => {}
            Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(e) => return Err(NotTried::call(self.step, "AcquireNextFrame", &e)),
        }
        let offered = pick::Offered {
            presented: info.LastPresentTime != 0,
            accumulated: info.AccumulatedFrames,
        };
        match surface_of(resource, self.step) {
            Ok(surface) => Ok(Some((surface, offered))),
            Err(not) => {
                // SAFETY: pairs with the acquire above.
                let _ = unsafe { self.duplication.ReleaseFrame() };
                Err(not)
            }
        }
    }

    fn read(&mut self, frame: &Surface) -> Result<Vec<u8>, NotTried> {
        read_reference(self.device, frame)
    }

    /// The frame goes back before its surface's reference does, as the
    /// session's capture gives back a pointer-only frame and as [`Held`] does.
    fn give_back(&mut self, _frame: Surface) {
        // SAFETY: pairs with the acquire in `take`, once per frame.
        let _ = unsafe { self.duplication.ReleaseFrame() };
    }

    fn first_came(&mut self) {
        reference_step(self.out);
        self.step = "reference";
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn rest(&mut self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// The texture of a frame the duplication handed out, which must be BGRA8.
/// A failure names `step`, the duplication's ([`Duplicated`]'s `step`).
fn surface_of(resource: Option<IDXGIResource>, step: &'static str) -> Result<Surface, NotTried> {
    let texture: ID3D11Texture2D = resource
        .and_then(|r| r.cast().ok())
        .ok_or_else(|| NotTried::at(step, "the frame is not a D3D11 texture"))?;
    let mut desc = D3D11_TEXTURE2D_DESC::default();
    // SAFETY: a live texture and a valid out-param.
    unsafe { texture.GetDesc(&mut desc) };
    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
        return Err(NotTried::at(
            step,
            format!("the desktop is not BGRA8 (format {})", desc.Format.0),
        ));
    }
    Ok(Surface {
        texture,
        dims: (desc.Width, desc.Height),
    })
}

/// The diagnostic's source: a texture of the child's own, handed out once, as
/// a presented frame, through the same pick as the duplication's frames.
struct StandIn<'a> {
    surface: Option<Surface>,
    device: &'a ID3D11Device,
    out: &'a Out,
    started: Instant,
}

impl<'a> StandIn<'a> {
    fn new(device: &'a ID3D11Device, out: &'a Out) -> Result<Self, NotTried> {
        Ok(Self {
            surface: Some(stand_in(device)?),
            device,
            out,
            started: Instant::now(),
        })
    }
}

impl pick::Duplication for StandIn<'_> {
    type Frame = Surface;
    type Error = NotTried;

    /// The stand-in, once; after it, no frame within a wait, as a still
    /// desktop.
    fn take(&mut self) -> Result<Option<(Surface, pick::Offered)>, NotTried> {
        match self.surface.take() {
            Some(surface) => Ok(Some((
                surface,
                pick::Offered {
                    presented: true,
                    accumulated: 1,
                },
            ))),
            None => {
                std::thread::sleep(Duration::from_millis(ACQUIRE_WAIT_MS.into()));
                Ok(None)
            }
        }
    }

    fn read(&mut self, frame: &Surface) -> Result<Vec<u8>, NotTried> {
        read_reference(self.device, frame)
    }

    fn give_back(&mut self, _frame: Surface) {}

    fn first_came(&mut self) {
        reference_step(self.out);
    }

    fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    fn rest(&mut self, pause: Duration) {
        std::thread::sleep(pause);
    }
}

/// A texture of the child's own on `device`, shared as the duplication's
/// surface is, holding a pattern no two rows of which are alike.
fn stand_in(device: &ID3D11Device) -> Result<Surface, NotTried> {
    let (width, height) = STAND_IN;
    let bytes = verdict::stand_in_pattern(width, height);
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
        MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0) as u32,
    };
    let data = D3D11_SUBRESOURCE_DATA {
        pSysMem: bytes.as_ptr().cast(),
        SysMemPitch: width * 4,
        SysMemSlicePitch: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: a full desc, initial data of `height` rows of `width * 4`
    // bytes that outlives the call, and a valid out-param.
    unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }
        .map_err(|e| NotTried::call("duplicate", "CreateTexture2D, the stand-in", &e))?;
    Ok(Surface {
        texture: texture
            .ok_or_else(|| NotTried::at("duplicate", "the stand-in texture: none made"))?,
        dims: STAND_IN,
    })
}

/// The frame the child proves on, held until both copies have read it.
struct Held {
    texture: ID3D11Texture2D,
    dims: (u32, u32),
    /// The duplication whose frame this is, released by [`Held::release`].
    duplication: Option<IDXGIOutputDuplication>,
}

impl Held {
    /// The frame [`take_one`] kept, from `duplication` (`None`: the stand-in).
    fn kept(frame: Surface, duplication: Option<IDXGIOutputDuplication>) -> Self {
        Self {
            texture: frame.texture,
            dims: frame.dims,
            duplication,
        }
    }

    /// Give the frame back to the duplication, and the duplication up.
    fn release(&mut self) {
        if let Some(duplication) = self.duplication.take() {
            // SAFETY: the frame [`take_one`] kept, released once.
            let _ = unsafe { duplication.ReleaseFrame() };
        }
    }
}

impl Drop for Held {
    fn drop(&mut self) {
        self.release();
    }
}

/// The panel adapter's D3D12 side: its device, the frame opened on it, and
/// the fence the D3D11 context signals once the frame is ready, which every
/// copy here waits on.
struct Panel {
    device: ID3D12Device,
    surface: ID3D12Resource,
    ready: D3d11Signal,
}

/// The value [`Panel::ready`] is signalled to.
const READY: u64 = 1;

impl Panel {
    fn open(
        adapter: &IDXGIAdapter1,
        device11: &ID3D11Device,
        texture: &ID3D11Texture2D,
    ) -> Result<Self, Refusal> {
        let device = d3d12::device_on(adapter, Step::PanelDevice)?;
        let surface = d3d12::open_surface(&device, texture)?;
        let ready = D3d11Signal::new(&device, device11)?;
        ready.signal(READY)?;
        Ok(Self {
            device,
            surface,
            ready,
        })
    }

    /// `copy_readback`: the frame through this adapter's COPY queue to a
    /// READBACK buffer, compared with D3D11's `reference`.
    fn readback(&self, reference: &[u8], width: u32, height: u32) -> Result<(), Refusal> {
        let layout = Layout::bgra(&self.device, width, height);
        let readback = Readback::new(&self.device, layout)?;
        let queue = CopyQueue::new(&self.device)?;
        let done = Fence::new(&self.device, D3D12_FENCE_FLAG_NONE)?;
        let copied = queue
            .run(
                &[(self.ready.fence(), READY)],
                |list| readback.record(list, &self.surface),
                (done.fence(), 1),
            )
            .and_then(|()| done.wait(1, FENCE_WAIT));
        if let Err(refusal) = copied {
            if refusal.in_flight() {
                keep_until_exit((readback, queue, done));
            }
            return Err(refusal);
        }
        same_rows(
            readback.bytes(),
            layout.pitch(),
            reference,
            width,
            height,
            "",
        )
    }
}

/// The landed frame, on the NVIDIA adapter's D3D11 device, and the pool a
/// session's capture would hand an encoder its frames from.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
struct Landed {
    device: ID3D11Device,
    pool: crate::capture::gpu_frame::TexturePool,
    landing: ID3D11Texture2D,
}

/// `cross_adapter`'s copies, on the route a session's capture lands its frames
/// by (R17 PR 3, `d3d12::Route` and `d3d12::land`): the panel's COPY queue
/// copies the frame into a buffer in a cross-adapter heap; once the CPU sees
/// that, the frame goes back; then the encoder adapter's COPY queue copies the
/// buffer into a texture of a landing pool, after the landing device's
/// `released` signal. The landed texture is compared with D3D11's `reference`.
fn carry(
    panel: &Panel,
    encoder_adapter: &IDXGIAdapter1,
    held: &mut Held,
    reference: &[u8],
    width: u32,
    height: u32,
) -> Result<Landed, Refusal> {
    let encoder = d3d12::device_on(encoder_adapter, Step::EncoderDevice)?;
    // The device the `gpu` phase proved NVENC's forms on, which a session's
    // capture lands its frames on: the first NVIDIA adapter, as the pair's
    // own.
    let device = crate::capture::gpu_frame::device_on_vendor(verdict::NVIDIA)
        .ok_or_else(|| Refusal::new(Step::Landing, "no D3D11 device on the NVIDIA adapter"))?;
    let pool = crate::capture::gpu_frame::TexturePool::with_maker(
        &device,
        d3d12::landing_maker(encoder.clone()),
    )
    .map_err(|e| Refusal::new(Step::Landing, e))?;
    let released = D3d11Signal::new(&encoder, &device)?;
    let mut released_at = 0;
    let mut route = Route::new(&panel.device, &encoder)?;
    let landed = route
        .cross(
            (panel.ready.fence(), READY),
            &panel.surface,
            (width, height),
            FENCE_WAIT,
        )
        .map_err(|refusal| NotLanded {
            refusal,
            texture: None,
        })
        .and_then(|()| {
            // The CPU has seen the panel's copy: the frame can go back now.
            held.release();
            d3d12::Landed {
                route: &mut route,
                pool: &pool,
                released: &released,
                released_at: &mut released_at,
                dims: (width, height),
                within: FENCE_WAIT,
            }
            .land()
        });
    let landing = match landed {
        Ok(texture) => texture,
        Err(NotLanded { refusal, texture }) => {
            if refusal.in_flight() {
                keep_until_exit((route, texture, released, pool, device, encoder));
            }
            return Err(refusal);
        }
    };
    let bytes = crate::capture::gpu_frame::read_texture(&device, &landing, width, height)
        .map_err(|e| Refusal::new(Step::Bytes, format!("the landed frame's readback: {e}")))?;
    same_rows(
        &bytes,
        width as usize * 4,
        reference,
        width,
        height,
        "landed ",
    )?;
    Ok(Landed {
        device,
        pool,
        landing,
    })
}

/// [`Step::Bytes`] naming the first row of `bytes` that differs from D3D11's
/// `reference`.
fn same_rows(
    bytes: &[u8],
    pitch: usize,
    reference: &[u8],
    width: u32,
    height: u32,
    what: &str,
) -> Result<(), Refusal> {
    let row = width as usize * 4;
    match d3d12::first_difference(bytes, pitch, reference, row, row, height as usize) {
        None => Ok(()),
        Some(y) => Err(Refusal::new(
            Step::Bytes,
            format!("{what}row {y} of {height} differs from D3D11's"),
        )),
    }
}

/// One NVENC cell on landed frames, as the `gpu` phase proves a cell on its
/// own frames: opened on the landing texture's device, with the GPU input
/// taken, and two frames encoded to something.
#[cfg(feature = "ffmpeg-encoder")]
fn feed(cell: &str, landed: &Landed, width: u32, height: u32) -> anyhow::Result<()> {
    use crate::capture::{Damage, Frame, FrameData, PixelFormat};
    use crate::encode::ffmpeg::FfmpegEncoder;
    if !crate::encode::ffmpeg::available() {
        anyhow::bail!("FFmpeg is not available");
    }
    let name = FfmpegEncoder::static_name(cell)
        .ok_or_else(|| anyhow::anyhow!("this build does not carry {cell}"))?;
    let mut encoder =
        crate::encode::ffmpeg::gpu_hint::opening_on(Some(landed.device.clone()), || {
            FfmpegEncoder::new_named_probe(name, width, height, false)
        })?;
    let input = encoder.rate_stats().input;
    if !input.gpu {
        anyhow::bail!("it opened on CPU frames ({})", input.reason);
    }
    let mut bytes = 0usize;
    for i in 0..2u64 {
        let frame = Frame {
            width,
            height,
            stride: width * 4,
            pixel_format: PixelFormat::Bgra,
            data: FrameData::Gpu(landed.pool.frame(landed.landing.clone(), width, height)),
            monotonic_us: i * 16_667,
            monitor: 0,
            damage: Damage::Unknown,
            source: None,
        };
        bytes += encoder
            .encode_sync(&frame)?
            .iter()
            .map(|p| p.data.len())
            .sum::<usize>();
    }
    if bytes == 0 {
        anyhow::bail!("two landed frames encoded to nothing");
    }
    Ok(())
}

#[cfg(not(feature = "ffmpeg-encoder"))]
fn feed(_cell: &str, _landed: &Landed, _width: u32, _height: u32) -> anyhow::Result<()> {
    anyhow::bail!("this build has no FFmpeg encoders")
}

/// R17 PR 2, the DXGI-direct arm's gate: whether `copy_readback` is proven
/// for the adapter the arm is bound to (`panel_luid`), under this boot's key
/// read now. The adapters are walked again, so a panel that moved to another
/// adapter since the arm opened, or a key that changed, reads as unproven.
/// `Err` says why not (`encode::gpu_cross::copy_readback_proven`'s words, or
/// `no_pair:<why>`, `adapter_moved`).
pub(crate) fn copy_readback_proof(panel_luid: i64) -> Result<(), String> {
    let adapters = adapters().map_err(|why| format!("no_pair:{why}"))?;
    let Some(pair) = verdict::pair_from(&adapters.seen) else {
        return Err("no_pair:no hardware adapter owns the panel".into());
    };
    if !adapters
        .seen
        .iter()
        .any(|s| s.owns_panel && s.luid == panel_luid)
    {
        return Err("adapter_moved".into());
    }
    let file = verdict::path().and_then(|p| verdict::load(&p));
    verdict::copy_readback_proven(file.as_ref(), &CrossKey::for_pair(pair))
}

/// R17 PR 3, the route's gate: whether `cross_adapter` is proven for the pair
/// whose panel is the adapter the arm is bound to (`panel_luid`), under this
/// boot's key read now, as [`copy_readback_proof`] reads its own. `Ok` with the
/// key's digest, the mark the landing device gets; `Err` says why not
/// (`encode::gpu_cross::cross_adapter_route`'s words, `no_pair:<why>`,
/// `adapter_moved`).
pub(crate) fn cross_adapter_proof(panel_luid: i64) -> Result<String, String> {
    let adapters = adapters().map_err(|why| format!("no_pair:{why}"))?;
    let Some(pair) = verdict::pair_from(&adapters.seen) else {
        return Err("no_pair:no hardware adapter owns the panel".into());
    };
    if !adapters
        .seen
        .iter()
        .any(|s| s.owns_panel && s.luid == panel_luid)
    {
        return Err("adapter_moved".into());
    }
    verdict::cross_adapter_route(verdict::load_current().as_ref(), &CrossKey::for_pair(pair))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A readback's refusals, by class (N1): the steps refused once its copy
    /// was submitted, after which it may still run, and those that are always
    /// refused before, which leave the panel's device idle.
    const IN_FLIGHT: [Step; 2] = [Step::FenceLate, Step::Fence];
    const IDLE: [Step; 9] = [
        Step::Runtime,
        Step::PanelDevice,
        Step::EncoderDevice,
        Step::Queue,
        Step::SurfaceOpen,
        Step::ReadbackBuffer,
        Step::Heap,
        Step::Landing,
        Step::Bytes,
    ];

    fn refused(step: Step) -> Refusal {
        Refusal::new(step, "at 0, waiting for 1, after 1000 ms")
    }

    /// `step` refused once the copy was submitted.
    fn submitted(step: Step) -> Refusal {
        refused(step).after_submit()
    }

    /// PR 1's review, nit 1, red first: a `fence` refused before the readback's
    /// copy was submitted leaves the panel's device idle, so `carry` runs.
    /// Before, a `fence` refusal skipped it wherever it was raised.
    #[test]
    fn carry_runs_after_a_fence_refused_before_submission() {
        let before = refused(Step::Fence);
        assert_eq!(carry_after(&Err(before.clone())), Ok(()));
        let after = before.after_submit();
        assert_eq!(carry_after(&Err(after.clone())), Err(after));
    }

    /// N1, red first: `carry` is skipped after a `fence_late` or a `fence`
    /// refused once the readback's copy was submitted, and every cell takes that
    /// refusal. After any refusal before the submission, `fence` and `bytes`
    /// included, `carry` runs.
    #[test]
    fn carry_is_skipped_only_while_the_readback_may_still_run() {
        assert_eq!(
            IN_FLIGHT.len() + IDLE.len(),
            Step::ALL.len(),
            "every step has a class"
        );
        for step in IN_FLIGHT {
            assert_eq!(
                carry_after(&Err(submitted(step))),
                Err(submitted(step)),
                "{}",
                step.wire()
            );
        }
        assert_eq!(carry_after(&Ok(())), Ok(()), "proven");
        for step in IDLE.into_iter().chain(IN_FLIGHT) {
            assert_eq!(carry_after(&Err(refused(step))), Ok(()), "{}", step.wire());
        }
    }

    /// N1, red first: what a copy uses is kept until the child exits only
    /// after a fence refused or late once the copy was submitted, the
    /// readback's and `carry`'s alike (`keep_until_exit`); on every other
    /// refusal nothing is in flight.
    #[test]
    fn only_a_fence_refused_or_late_keeps_what_the_copy_uses() {
        for step in IN_FLIGHT {
            assert!(submitted(step).in_flight(), "{}", step.wire());
        }
        for step in IDLE.into_iter().chain(IN_FLIGHT) {
            assert!(!refused(step).in_flight(), "{}", step.wire());
        }
    }

    /// F2 and #4921: with no frame kept in 5 s, no form is decided. With no
    /// frame at all the child could not try at `duplicate`, in the words it
    /// had before; with frames, none of two colours, at `reference`, naming
    /// them: a still desktop of one colour reads so. The fold counts both.
    #[test]
    fn no_frame_kept_in_5_s_could_not_try_naming_the_frames() {
        let none = not_picked(&pick::Frames::default());
        assert_eq!(
            (none.step, none.why.as_str()),
            ("duplicate", "no frame in 5 s")
        );
        let still = pick::Frames {
            seen: 1,
            pointer_only: 0,
            uniform: 1,
            kept: false,
            first: Some(pick::Offered {
                presented: false,
                accumulated: 0,
            }),
            last: Some(pick::Offered {
                presented: false,
                accumulated: 0,
            }),
        };
        let not = not_picked(&still);
        assert_eq!(
            (not.step, not.why.as_str()),
            (
                "reference",
                "no frame in 5 s could tell a copy: 1 seen, 0 pointer-only, 1 uniform; last: \
                 LastPresentTime=0, AccumulatedFrames=0"
            )
        );
    }

    thread_local! {
        /// What a cell's [`recording`] `Out` said, on the cell's own thread.
        static SAID: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    fn record(line: &str) {
        SAID.with(|said| said.borrow_mut().push(line.to_string()));
    }

    /// The lines said since the last call.
    fn said() -> Vec<String> {
        SAID.with(|said| std::mem::take(&mut *said.borrow_mut()))
    }

    /// An `Out` whose lines a cell reads back ([`said`]).
    fn recording() -> Out {
        Out {
            emit: record,
            progress: "P:",
            no_open: "-",
            fault: None,
        }
    }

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

    /// `result`'s value, or a panic naming the step and why it could not try.
    fn tried<T>(result: Result<T, NotTried>) -> T {
        result.unwrap_or_else(|not| panic!("{}: {}", not.step, not.why))
    }

    /// #4921, on WARP: the stand-in goes through the duplication's own pick,
    /// and is kept as it comes, with D3D11's copy of it, its pattern, as the
    /// reference. The step moves to `reference` as it comes, and the frames
    /// line says one frame seen and kept.
    #[test]
    fn the_stand_in_is_kept_through_the_pick_on_warp() {
        let device = warp();
        let out = recording();
        let mut stand_in = tried(StandIn::new(&device, &out));
        let picked = tried(take_one(&out, &mut stand_in));
        assert_eq!(picked.frame.dims, STAND_IN);
        assert!(
            picked.reference == verdict::stand_in_pattern(STAND_IN.0, STAND_IN.1),
            "D3D11's copy is the stand-in's pattern"
        );
        let lines = said();
        assert_eq!(lines[..2], ["P:-", "P:gpu-cross:reference"], "{lines:?}");
        let frames = verdict::parse(&lines.join("\n")).frames;
        assert_eq!(
            frames.map(|f| f.words()).as_deref(),
            Some(
                "1 seen, 0 pointer-only, 0 uniform; kept the last: LastPresentTime!=0, \
                 AccumulatedFrames=1"
            )
        );
    }
}
