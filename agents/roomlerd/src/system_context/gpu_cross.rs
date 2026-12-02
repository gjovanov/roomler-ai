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
//! | (before) | binds `WinSta0` and the input desktop, which must be `Default`; reads the pair | could not try |
//! | `duplicate` | a D3D11 device on the panel's adapter, `DuplicateOutput`, one frame within 5 s | could not try |
//! | `reference` | D3D11's `CopyResource` and `Map` of that frame | could not try |
//! | `readback` | `copy_readback`: the panel adapter's COPY queue copies the frame to a READBACK buffer, after the D3D11 context's signal, and the bytes are compared | `copy_readback` refused, naming the D3D12 step |
//! | `carry` | with a second, NVIDIA adapter and NVENC cells to prove: the panel's COPY queue copies the frame into a buffer in a cross-adapter heap; the frame goes back once the CPU sees that fence; the NVIDIA adapter's COPY queue copies the buffer into a landing texture; the bytes are compared | every cell's `cross_adapter` refused, naming the step |
//! | `encode:<cell>` | that cell, opened on the landing texture's device, takes landed frames as its GPU input and encodes two | that cell's `cross_adapter` refused |
//!
//! The frame stays in this process's memory, is compared there, and is never
//! stored or sent. A fault inside any step ends this process, which is the
//! child's whole point: the parent caches `refused` at that step and goes on.
//!
//! A `could_not_try` names its step and, where Windows returned one, the
//! HRESULT: `could_not_try:duplicate:0x887A0022 (DuplicateOutput)`. The steps
//! before `duplicate` are `desktop` (a wait, never counted) and `pair`.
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
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_FENCE_FLAG_SHARED, D3D12_FENCE_FLAG_SHARED_CROSS_ADAPTER,
    ID3D12Device, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_WAIT_TIMEOUT,
    DXGI_OUTDUPL_FRAME_INFO, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
};
use windows::core::Interface;

use super::d3d12::{
    self, CopyQueue, CrossBuffer, D3d11Signal, Fence, Landing, Layout, Readback, Refusal, Step,
};
use crate::encode::gpu_cross::trigger::{self, Host};
use crate::encode::gpu_cross::{
    self as verdict, ChildRun, CrossFile, CrossKey, Form, Line, Out, Pair, Seen, Source,
};
use crate::media_paths::MediaPaths;

/// How long the CPU waits on one copy's fence. The route's own rule, in PR 3,
/// is 100 ms a frame; a proof run once at a session's start allows more.
const FENCE_WAIT: Duration = Duration::from_secs(1);
/// How long the child waits for the duplication's first frame.
const FRAME_WAIT: Duration = Duration::from_secs(5);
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

fn luid(l: LUID) -> i64 {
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
        on_default_desktop().map_err(|why| NotTried::at(verdict::DESKTOP_STEP, why))?;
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
    let (device11, _context) = unsafe { super::dxgi_direct::create_device_on(panel_adapter) }
        .map_err(|e| NotTried::call("duplicate", "D3D11CreateDevice", &e))?;
    let mut held = match source {
        Source::Duplicate => Held::duplicate(
            adapters
                .panel_output
                .as_ref()
                .ok_or_else(|| NotTried::at("duplicate", "no output at the desktop's origin"))?,
            &device11,
        )?,
        Source::StandIn => Held::stand_in(&device11)?,
    };
    let (width, height) = held.dims;
    out.step_done();

    out.step("reference");
    let reference =
        crate::capture::gpu_frame::read_texture(&device11, &held.texture, width, height)
            .map_err(|e| NotTried::any("reference", "D3D11's readback", &e))?;
    out.step_done();

    out.step("readback");
    let started = Instant::now();
    let panel = Panel::open(panel_adapter, &device11, &held.texture);
    let readback = panel
        .as_ref()
        .map_err(Clone::clone)
        .and_then(|p| p.readback(&reference, width, height));
    out.line(&Line::Form {
        form: Form::CopyReadback,
        verdict: verdict_of(readback),
        ms: ms(started),
    });
    out.step_done();

    if let (Some(encoder_at), false) = (encoder_at, cells.is_empty()) {
        out.step("carry");
        let started = Instant::now();
        let landed = panel.and_then(|p| {
            carry(
                &p,
                &adapters.list[encoder_at],
                &mut held,
                &reference,
                width,
                height,
            )
        });
        let carry_ms = ms(started);
        out.step_done();
        match landed {
            Err(refusal) => {
                for cell in cells {
                    out.line(&Line::Form {
                        form: Form::CrossAdapter(cell.clone()),
                        verdict: verdict_of(Err(refusal.clone())),
                        ms: carry_ms,
                    });
                }
            }
            Ok(landed) => {
                for cell in cells {
                    out.step(&format!("encode:{cell}"));
                    let started = Instant::now();
                    let fed = feed(cell, &landed, width, height);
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
    drop(held);
    Ok(())
}

fn ms(since: Instant) -> u64 {
    u64::try_from(since.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn verdict_of(result: Result<(), Refusal>) -> verdict::Verdict {
    match result {
        Ok(()) => verdict::Verdict::Proven,
        Err(refusal) => verdict::Verdict::Refused(refusal.to_string()),
    }
}

/// Bind this thread to the input desktop, as the SYSTEM capture's own thread
/// does, and go on only if it is `Default` (`verdict::desktop_allows`). The
/// child is one thread here, so its window station is its own to set.
fn on_default_desktop() -> Result<(), String> {
    super::desktop_rebind::attach_to_winsta0().map_err(|e| format!("WinSta0: {e}"))?;
    super::desktop_rebind::try_change_desktop().map_err(|e| format!("the input desktop: {e}"))?;
    let name = crate::win_service::desktop::current_thread_desktop_name()
        .map_err(|e| format!("the input desktop's name: {e}"))?;
    verdict::desktop_allows(&name)
}

/// The host's one child (D19: one child at a time per host).
static ONE_CHILD: AtomicBool = AtomicBool::new(false);

/// The SYSTEM worker, as the trigger sees it.
pub(crate) struct Worker;

impl Host for Worker {
    fn on_default(&self) -> bool {
        console_on_default()
    }

    fn key(&self) -> Result<CrossKey, String> {
        key_now()?.ok_or_else(|| "no hardware adapter owns the panel".to_string())
    }

    fn cells(&self) -> Vec<String> {
        proven_nvenc()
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

/// Whether the console's input desktop is `Default` now, read without binding
/// anything (A3 item 2): `OpenInputDesktop`, its name, `CloseDesktop`.
///
/// Until the session's capture or input thread attaches this process to
/// `WinSta0`, the worker sits on the service's window station, whose own
/// `Default` that read returns whatever the console shows (`lock_state.rs`,
/// FR-34 P3b). So a lock WTS reports, which holds from any station, also
/// reads as a wait. The child reads its own desktop again before it tries.
fn console_on_default() -> bool {
    if crate::lock_state::probe_lock_state_service() == Some(crate::lock_state::LockState::Locked) {
        return false;
    }
    input_desktop_name().is_ok_and(|name| verdict::desktop_allows(&name).is_ok())
}

fn input_desktop_name() -> Result<String, String> {
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, DESKTOP_READOBJECTS, OpenInputDesktop,
    };
    // SAFETY: no flags, no inheritance, read access only; the handle is
    // checked, and closed below.
    let desktop = unsafe { OpenInputDesktop(0, 0, DESKTOP_READOBJECTS) };
    if desktop.is_null() {
        return Err(format!(
            "OpenInputDesktop: {}",
            std::io::Error::last_os_error()
        ));
    }
    let name = crate::win_service::desktop::desktop_name_of(desktop).map_err(|e| e.to_string());
    // SAFETY: the handle opened above. No thread is bound to it, so the close
    // cannot fail with ERROR_BUSY.
    unsafe { CloseDesktop(desktop) };
    name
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

/// The frame the child proves on, held until both copies have read it.
struct Held {
    texture: ID3D11Texture2D,
    dims: (u32, u32),
    /// The duplication whose frame this is, released by [`Held::release`].
    duplication: Option<IDXGIOutputDuplication>,
}

impl Held {
    /// One frame of `output`, duplicated on `device`, which must be on the
    /// output's adapter.
    fn duplicate(output: &IDXGIOutput, device: &ID3D11Device) -> Result<Self, NotTried> {
        let output: IDXGIOutput1 = output
            .cast()
            .map_err(|e| NotTried::call("duplicate", "IDXGIOutput1", &e))?;
        // SAFETY: a live output and a device on its adapter.
        let duplication = unsafe { output.DuplicateOutput(device) }
            .map_err(|e| NotTried::call("duplicate", "DuplicateOutput", &e))?;
        let deadline = Instant::now() + FRAME_WAIT;
        loop {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            // SAFETY: valid out-params; a frame acquired here is released by
            // `release`.
            match unsafe { duplication.AcquireNextFrame(100, &mut info, &mut resource) } {
                Ok(()) => {
                    let mut held = Self {
                        texture: match resource.map(|r| r.cast::<ID3D11Texture2D>()) {
                            Some(Ok(texture)) => texture,
                            _ => {
                                // SAFETY: pairs with the acquire above.
                                let _ = unsafe { duplication.ReleaseFrame() };
                                return Err(NotTried::at(
                                    "duplicate",
                                    "the frame is not a D3D11 texture",
                                ));
                            }
                        },
                        dims: (0, 0),
                        duplication: Some(duplication),
                    };
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    // SAFETY: a live texture and a valid out-param.
                    unsafe { held.texture.GetDesc(&mut desc) };
                    if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
                        return Err(NotTried::at(
                            "duplicate",
                            format!("the desktop is not BGRA8 (format {})", desc.Format.0),
                        ));
                    }
                    held.dims = (desc.Width, desc.Height);
                    return Ok(held);
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if Instant::now() >= deadline {
                        return Err(NotTried::at(
                            "duplicate",
                            format!("no frame in {} s", FRAME_WAIT.as_secs()),
                        ));
                    }
                }
                Err(e) => return Err(NotTried::call("duplicate", "AcquireNextFrame", &e)),
            }
        }
    }

    /// A texture of the child's own on `device`, shared as the duplication's
    /// surface is, holding a pattern no two rows of which are alike.
    fn stand_in(device: &ID3D11Device) -> Result<Self, NotTried> {
        let (width, height) = STAND_IN;
        let bytes: Vec<u8> = (0..height)
            .flat_map(|y| {
                (0..width).flat_map(move |x| {
                    let v = (x ^ y.wrapping_mul(7)) as u8;
                    [v, y as u8, (x >> 3) as u8, 0xff]
                })
            })
            .collect();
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
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: a full desc, initial data of `height` rows of `width * 4`
        // bytes that outlives the call, and a valid out-param.
        unsafe { device.CreateTexture2D(&desc, Some(&data), Some(&mut texture)) }
            .map_err(|e| NotTried::call("duplicate", "CreateTexture2D, the stand-in", &e))?;
        Ok(Self {
            texture: texture
                .ok_or_else(|| NotTried::at("duplicate", "the stand-in texture: none made"))?,
            dims: STAND_IN,
            duplication: None,
        })
    }

    /// Give the frame back to the duplication, and the duplication up.
    fn release(&mut self) {
        if let Some(duplication) = self.duplication.take() {
            // SAFETY: the frame acquired in `duplicate`, released once.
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
        queue.run(
            Some((self.ready.fence(), READY)),
            |list| readback.record(list, &self.surface),
            (done.fence(), 1),
        )?;
        done.wait(1, FENCE_WAIT)?;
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
    landing: Landing,
}

/// `cross_adapter`'s copies: the panel's COPY queue copies the frame into a
/// buffer in a cross-adapter heap; once the CPU sees that, the frame goes
/// back; then the encoder adapter's COPY queue copies the buffer into the
/// landing texture, which is compared with D3D11's `reference`.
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
    // capture would hand its frames on: the first NVIDIA adapter, as the
    // pair's own.
    let device = crate::capture::gpu_frame::device_on_vendor(verdict::NVIDIA)
        .ok_or_else(|| Refusal::new(Step::Landing, "no D3D11 device on the NVIDIA adapter"))?;
    let pool = crate::capture::gpu_frame::TexturePool::new(&device)
        .map_err(|e| Refusal::new(Step::Landing, e))?;
    let layout = Layout::bgra(&panel.device, width, height);
    let buffer = CrossBuffer::new(&panel.device, &encoder, layout)?;
    let crossed = Fence::new(
        &panel.device,
        D3D12_FENCE_FLAG_SHARED | D3D12_FENCE_FLAG_SHARED_CROSS_ADAPTER,
    )?;
    let crossed_there = Fence::wrap(d3d12::open_fence(&panel.device, crossed.fence(), &encoder)?)?;
    let landing = Landing::new(&device, &encoder, width, height)?;
    let panel_queue = CopyQueue::new(&panel.device)?;
    let encoder_queue = CopyQueue::new(&encoder)?;
    let landed = Fence::new(&encoder, D3D12_FENCE_FLAG_NONE)?;
    panel_queue.run(
        Some((panel.ready.fence(), READY)),
        |list| buffer.record_in(list, &panel.surface),
        (crossed.fence(), 1),
    )?;
    crossed.wait(1, FENCE_WAIT)?;
    // The CPU has seen the panel's copy: the frame can go back now.
    held.release();
    encoder_queue.run(
        Some((crossed_there.fence(), 1)),
        |list| buffer.record_out(list, &landing),
        (landed.fence(), 1),
    )?;
    landed.wait(1, FENCE_WAIT)?;
    let bytes = crate::capture::gpu_frame::read_texture(&device, landing.texture(), width, height)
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
            data: FrameData::Gpu(landed.pool.frame(
                landed.landing.texture().clone(),
                width,
                height,
            )),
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
