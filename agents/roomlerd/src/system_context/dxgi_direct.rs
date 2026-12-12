// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! Direct (adapter-bound) DXGI Desktop Duplication backend for the
//! SYSTEM-context capture path.
//!
//! ## Why this exists (rc.108, Phase 1 of the hybrid-GPU fix)
//!
//! The existing [`super::dxgi_dup::DxgiDupBackend`] wraps `scrap-0.5.0`,
//! which creates its D3D11 device on the *default* adapter and gives the
//! caller no say in adapter / output selection. On a single-GPU box that
//! is fine. On a hybrid "Optimus" laptop — Intel iGPU drives the display,
//! NVIDIA dGPU is render-only with **zero attached outputs** — `scrap`
//! can bind Desktop Duplication to the render-only dGPU; `DuplicateOutput`
//! then fails (the dGPU owns no output to duplicate) and the capture pump
//! falls through to the slow GDI BitBlt path (~85 ms/frame ⇒ ~12 fps).
//! Field host WINHOST-B (rc.105 telemetry: `backend=gdi`, Intel owns the
//! primary output, NVIDIA reports 0 outputs, `scrap::Capturer::new:
//! permission denied`) is the motivating case.
//!
//! This backend talks the `windows` crate's DXGI/D3D11 API directly so we
//! can:
//!   1. enumerate adapters + their outputs (reusing the same logic the
//!      rc.105 [`super::dxgi_util`] diagnostic already proved correct),
//!   2. pick the adapter that **owns the primary output** (its top-left is
//!      the virtual-desktop origin 0,0), and
//!   3. create the D3D11 device on *that* adapter and `DuplicateOutput`
//!      the primary output — so on Optimus we bind to the iGPU, exactly
//!      where the display lives, and DXGI stays on the fast path.
//!
//! On an Intel-only host (WINHOST-E, already 62 fps via the scrap path) the
//! primary-output adapter IS the only adapter, so this backend binds to
//! the same GPU `scrap` would have — no behaviour change, just an explicit
//! adapter handle.
//!
//! ## Same `BackendBail` contract as the scrap backend
//!
//! Implements [`super::dxgi_dup::DxgiCapture`] so the capture pump consumes
//! either backend through one trait object. HRESULT → `BackendBail`:
//!
//! | HRESULT | `BackendBail` | Pump action |
//! |---|---|---|
//! | `DXGI_ERROR_WAIT_TIMEOUT` | `Transient` | retry next tick (static desktop) |
//! | `DXGI_ERROR_ACCESS_LOST` | `AccessLost` | `reset()` (desktop transition / device-lost) |
//! | `E_ACCESSDENIED` | `DesktopMismatch` | `try_change_desktop` then retry |
//! | (other) | `HardError` | fall to scrap → GDI |
//!
//! ## Threading
//!
//! D3D11 device/context + the duplication object have thread affinity at
//! runtime. The capture pump owns one of these on its dedicated
//! `roomlerd-system-capture` thread and drives it synchronously;
//! nobody else touches it. We never send it across threads.
//!
//! ## Feature gating
//!
//! Compiled only when BOTH `mf-encoder` (pulls in the `windows` crate) and
//! `scrap-capture` (the [`DxgiFrame`] / [`DxgiCapture`] surface lives under
//! that flag, and we keep the scrap backend as the fallback) are enabled —
//! i.e. the production `full-hw,system-context` MSI. Builds without
//! `mf-encoder` keep the scrap-only path unchanged.

#![cfg(all(
    target_os = "windows",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]

use std::io;

use windows::Win32::Foundation::{E_ACCESSDENIED, E_FAIL, E_INVALIDARG, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0, D3D_FEATURE_LEVEL_10_1,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION,
    D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
    D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT,
    DXGI_MODE_ROTATION_IDENTITY, DXGI_MODE_ROTATION_UNSPECIFIED, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_ACCESS_LOST,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTDUPL_MOVE_RECT, IDXGIAdapter,
    IDXGIAdapter1, IDXGIDevice, IDXGIFactory1, IDXGIOutput, IDXGIOutput1, IDXGIOutputDuplication,
    IDXGIResource,
};
use windows::core::Interface;

use super::copy_readback::{CopyReadback, Outcome};
use super::cross_adapter::{self, Crossing, Shared};
use super::dxgi_dup::{BackendBail, DxgiCapture, DxgiFrame};
use crate::capture::gpu_frame::{self, TexturePool};
use crate::capture::{Damage, DirtyRect, FrameData};
use crate::fp16;

/// Phase B — kill switch for the GPU scale-before-readback path.
/// `ROOMLERD_GPU_SCALE=0` (config key `gpu_scale`) reverts to the
/// Phase-A CPU resample per session — a field A/B is one env flip.
fn gpu_scale_enabled() -> bool {
    !matches!(
        tunnel_core::env::node_env("GPU_SCALE").as_deref(),
        Some("0") | Some("false")
    )
}

/// Map a `windows::core::Error` HRESULT to the capture pump's typed bail.
/// Mirrors the scrap backend's `io::ErrorKind`-based table so both DXGI
/// backends route identically through the pump.
fn map_dxgi_err(e: windows::core::Error) -> BackendBail {
    let code = e.code();
    if code == DXGI_ERROR_WAIT_TIMEOUT {
        // No new frame since the last AcquireNextFrame — the desktop is
        // static. Fires constantly on an idle screen; never log it.
        BackendBail::Transient
    } else if code == DXGI_ERROR_ACCESS_LOST {
        // Desktop transition (lock/unlock) or GPU device-lost. Caller
        // rebuilds via reset().
        BackendBail::AccessLost
    } else if code == E_ACCESSDENIED {
        // Thread's desktop binding doesn't match the input desktop.
        BackendBail::DesktopMismatch
    } else {
        BackendBail::HardError(io::Error::other(format!("DXGI-direct: {e}")))
    }
}

/// #3272 — [`map_dxgi_err`] for `DuplicateOutput` alone: there, `E_INVALIDARG`
/// is the output's seat being taken ([`BackendBail::SeatBusy`]). Anywhere else it
/// means what it says, so this must not move into `map_dxgi_err`.
fn map_duplicate_output_err(e: windows::core::Error) -> BackendBail {
    if e.code() == E_INVALIDARG {
        BackendBail::SeatBusy
    } else {
        map_dxgi_err(e)
    }
}

/// Adapter-bound DXGI Desktop Duplication. Owns the D3D11 device/context,
/// the duplication object, and a lazily-(re)created CPU-readable staging
/// texture. Not driven from more than one thread.
pub struct DxgiDirectBackend {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    duplication: IDXGIOutputDuplication,
    width: u32,
    height: u32,
    /// CPU-readable copy target. `CopyResource` the acquired (GPU-only)
    /// desktop texture into this, then `Map` it for readback. Recreated
    /// when the source dimensions / format change (resolution swap).
    staging: Option<ID3D11Texture2D>,
    staging_w: u32,
    staging_h: u32,
    staging_fmt: DXGI_FORMAT,
    /// rc.207 — half-bits → sRGB-u8 table for FP16 (scRGB) desktops (ACM /
    /// HDR). Built lazily on the first FP16 frame; None on plain BGRA8
    /// desktops. See [`crate::fp16`] for the field incident that motivated
    /// accepting FP16 here instead of bailing to the scrap path (which reads
    /// FP16 surfaces as BGRA8 → purple 2×-zoomed garbage).
    lut: Option<Box<[u8; 65536]>>,
    /// P8a — whether duplication metadata rects can be trusted for this
    /// output. False on rotated panels: this backend copies the surface
    /// RAW (never re-orients), and the metadata's coordinate space vs a
    /// rotated raw surface is ambiguous enough that damage degrades to
    /// `Unknown` there instead of risking wrong-region truth.
    rects_trustworthy: bool,
    /// P8a — at least one image-carrying frame was delivered since the
    /// duplication was (re)created. Guards the pointer-only fast-path:
    /// the FIRST acquire after (re)creation can report
    /// `LastPresentTime == 0` while carrying the current desktop image —
    /// skipping it on a static desktop would black-screen the session
    /// until the first real change.
    delivered_any: bool,
    /// P8a — reused metadata buffers (byte-sized per the API contract:
    /// move rects are 24 B, dirty RECTs 16 B).
    meta_moves: Vec<DXGI_OUTDUPL_MOVE_RECT>,
    meta_dirty: Vec<RECT>,
    /// Phase B — the pump's effective encode box, refreshed on every
    /// `frame()` call from the capture request. `None` = deliver native.
    output_cap: Option<(u32, u32)>,
    /// Phase B — cached VideoProcessor state for the CURRENT
    /// (native → cap) pair. Deliberately KEPT while the cap is `None`
    /// (a refine Up passes native through without touching it), so the
    /// Down↔Up flip cadence never churns creates; rebuilt only when the
    /// dims pair actually changes. Dropped wholesale by `reset()`'s
    /// `*self = Self::primary()?`.
    vp: Option<VpState>,
    /// Phase B — VP failure latch. VP-layer errors are CONTAINED here,
    /// never routed into [`BackendBail`] (three HardErrors would demote
    /// this healthy DXGI backend to the 12 fps GDI path): log once, drop
    /// the state, deliver native, retry no sooner than [`VP_RETRY_AFTER`].
    vp_failed_at: Option<std::time::Instant>,
    /// Phase B — some drivers reject a VP input view created directly on
    /// the duplication surface (E_INVALIDARG). Latched per session: route
    /// through an intermediate GPU copy instead (one native GPU-GPU copy,
    /// still eliminates the big CPU readback).
    vp_input_needs_copy: bool,
    /// The intermediate native-size RENDER_TARGET texture for the
    /// `vp_input_needs_copy` route (lazy).
    vp_mid_tex: Option<ID3D11Texture2D>,
    /// FR-118 P2 — GPU frames, decided once when this backend opens
    /// (`gpu_frame::gpu_frames_at_open`: the switch, FR-132 P2's list): a frame
    /// is copied into a texture of [`Self::gpu_pool`] and delivered on the GPU,
    /// and read back only if a consumer asks for its bytes.
    zero_copy: bool,
    /// FR-118 P2 — the textures GPU frames are copied into, on this backend's
    /// device. Built with the first GPU frame.
    gpu_pool: Option<TexturePool>,
    /// FR-118 P2 — the GPU frame path failed: CPU frames, like a switched-off
    /// host, until [`VP_RETRY_AFTER`] has passed. Contained like a VP failure,
    /// never a [`BackendBail`].
    gpu_failed_at: Option<std::time::Instant>,
    /// FR-135 R17 PR 2 — `copy_readback`: whether a native BGRA8 frame read to
    /// the CPU goes through the COPY queue or `Map`, and its D3D12 objects once
    /// made. Off, the default and all of it with the switch off, it reads
    /// nothing and makes nothing.
    copy: CopyReadback,
    /// FR-135 R17 PR 3 — `cross_adapter`: the session's route, shared by every
    /// backend its capture worker builds. `None` with the switch off, and then
    /// nothing of it is read or made.
    cross: Option<Shared>,
    /// FR-135 R17 PR 3 — the route claimed the session at this open: no GPU
    /// frame on the panel's adapter ([`cross_adapter::panel_gpu`]).
    claimed: bool,
}

/// Retry cadence for a failed VideoProcessor path — long enough that a
/// persistently broken driver costs one attempt a minute, short enough
/// that a transient (device reset mid-session) recovers. `copy_readback`'s
/// refused steps wait as long.
pub(super) const VP_RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(60);

/// FR-118 P2-2 — what `reset` keeps across a rebuild while GPU frames are on:
/// the device, its immediate context, and the texture pool GPU frames are
/// copied into.
struct Kept {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    gpu_pool: Option<TexturePool>,
}

impl Kept {
    /// The device is still the one to keep: alive (no driver reset removed
    /// it), and on the adapter that owns the primary output now. Anything the
    /// check cannot read is a no.
    fn fits(&self, adapter: &IDXGIAdapter1) -> bool {
        // SAFETY: plain COM queries on live objects.
        unsafe {
            if self.device.GetDeviceRemovedReason().is_err() {
                return false;
            }
            let Ok(dxgi) = self.device.cast::<IDXGIDevice>() else {
                return false;
            };
            let (Ok(ours), Ok(theirs)) = (
                dxgi.GetAdapter().and_then(|a| a.GetDesc()),
                adapter.GetDesc1(),
            ) else {
                return false;
            };
            ours.AdapterLuid.LowPart == theirs.AdapterLuid.LowPart
                && ours.AdapterLuid.HighPart == theirs.AdapterLuid.HighPart
        }
    }
}

/// Phase B — cached D3D11 VideoProcessor objects for one
/// (input dims → output dims) pair. See the plan's D3D11 recipe; every
/// interface here is compiled under the already-enabled
/// `Win32_Graphics_Direct3D11` feature. FR-135 R17 PR 3: `cross_adapter`
/// scales its landed frames with one on the landing device.
pub(super) struct VpState {
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    venum: ID3D11VideoProcessorEnumerator,
    vp: ID3D11VideoProcessor,
    key: ((u32, u32), (u32, u32)),
    /// BGRA8 DEFAULT + BIND_RENDER_TARGET output target of the Blt.
    out_tex: ID3D11Texture2D,
    out_view: ID3D11VideoProcessorOutputView,
    /// CPU-readable staging at OUTPUT dims — the readback shrinks with
    /// the scale (~3.5× fewer bytes at the 1024 rung on a 1920×1200
    /// panel), which is half the win.
    small_staging: ID3D11Texture2D,
}

impl VpState {
    /// `(in_dims, out_dims)`: what this processor scales.
    pub(super) fn key(&self) -> ((u32, u32), (u32, u32)) {
        self.key
    }

    /// FR-135 R17 PR 3 — one Blt of `src` into the output texture, through an
    /// input view on `src` itself: a landed texture, which this route made
    /// with the binds a view needs. The output texture is returned.
    pub(super) fn blt(&self, src: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: valid resource/enumerator/desc + out-param.
        unsafe {
            self.vdev
                .CreateVideoProcessorInputView(src, &self.venum, &iv_desc, Some(&mut in_view))
        }
        .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
        let in_view = in_view.ok_or("CreateVideoProcessorInputView returned None")?;
        blt_into(&self.vctx, &self.vp, &self.out_view, in_view)?;
        Ok(self.out_tex.clone())
    }

    /// Build the whole processor chain for `(in_dims → out_dims)`.
    /// String errors — the caller latches + logs; nothing here may
    /// escape into the BackendBail taxonomy.
    pub(super) fn create(
        device: &ID3D11Device,
        in_dims: (u32, u32),
        out_dims: (u32, u32),
    ) -> Result<Self, String> {
        let vdev: ID3D11VideoDevice = device
            .cast()
            .map_err(|e| format!("ID3D11VideoDevice cast: {e}"))?;
        let context = unsafe { device.GetImmediateContext() }
            .map_err(|e| format!("GetImmediateContext: {e}"))?;
        let vctx: ID3D11VideoContext = context
            .cast()
            .map_err(|e| format!("ID3D11VideoContext cast: {e}"))?;
        let cd = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            },
            InputWidth: in_dims.0,
            InputHeight: in_dims.1,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 30,
                Denominator: 1,
            },
            OutputWidth: out_dims.0,
            OutputHeight: out_dims.1,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let venum = unsafe { vdev.CreateVideoProcessorEnumerator(&cd) }
            .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
        // BGRA8 must be legal on BOTH sides (input 0x1 | output 0x2) —
        // required plumbing on every fleet driver, but not spec-
        // guaranteed, so gate rather than assume.
        let fmt = unsafe { venum.CheckVideoProcessorFormat(DXGI_FORMAT_B8G8R8A8_UNORM) }
            .map_err(|e| format!("CheckVideoProcessorFormat: {e}"))?;
        if fmt & 0x3 != 0x3 {
            return Err(format!("B8G8R8A8 not supported both ways (flags {fmt:#x})"));
        }
        let vp = unsafe { vdev.CreateVideoProcessor(&venum, 0) }
            .map_err(|e| format!("CreateVideoProcessor: {e}"))?;
        // One-time processor state: no driver "enhancement" (Intel's
        // adaptive contrast/denoise mangles screen content), progressive
        // frames, IDENTICAL zeroed colour space on stream + output so no
        // conversion runs (same-space RGB→RGB), source = full input,
        // dest/target = full output (the scale).
        let cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE::default();
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: in_dims.0 as i32,
            bottom: in_dims.1 as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: out_dims.0 as i32,
            bottom: out_dims.1 as i32,
        };
        unsafe {
            vctx.VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
            vctx.VideoProcessorSetStreamFrameFormat(&vp, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            vctx.VideoProcessorSetStreamColorSpace(&vp, 0, &cs);
            vctx.VideoProcessorSetOutputColorSpace(&vp, &cs);
            vctx.VideoProcessorSetStreamSourceRect(&vp, 0, true, Some(&src_rect));
            vctx.VideoProcessorSetStreamDestRect(&vp, 0, true, Some(&dst_rect));
            vctx.VideoProcessorSetOutputTargetRect(&vp, true, Some(&dst_rect));
        }
        // Blt output: BGRA8, DEFAULT usage, RENDER_TARGET bind (documented
        // requirement for VP output view resources).
        let out_desc = D3D11_TEXTURE2D_DESC {
            Width: out_dims.0,
            Height: out_dims.1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut out_tex: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&out_desc, None, Some(&mut out_tex)) }
            .map_err(|e| format!("CreateTexture2D(out): {e}"))?;
        let out_tex = out_tex.ok_or("CreateTexture2D(out) returned None")?;
        let ov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut out_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            vdev.CreateVideoProcessorOutputView(&out_tex, &venum, &ov_desc, Some(&mut out_view))
        }
        .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
        let out_view = out_view.ok_or("CreateVideoProcessorOutputView returned None")?;
        // Small CPU staging at output dims.
        let staging_desc = D3D11_TEXTURE2D_DESC {
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
            ..out_desc
        };
        let mut small_staging: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut small_staging)) }
            .map_err(|e| format!("CreateTexture2D(small staging): {e}"))?;
        let small_staging = small_staging.ok_or("CreateTexture2D(small staging) returned None")?;
        Ok(Self {
            vdev,
            vctx,
            venum,
            vp,
            key: (in_dims, out_dims),
            out_tex,
            out_view,
            small_staging,
        })
    }
}

/// Phase B — one VideoProcessor Blt of the stream `in_view` names into
/// `out_view`. FR-135 R17 PR 3 moved it here from `vp_blt`, unchanged, so the
/// landed frames' box scale runs the same calls.
fn blt_into(
    vctx: &ID3D11VideoContext,
    vp: &ID3D11VideoProcessor,
    out_view: &ID3D11VideoProcessorOutputView,
    in_view: ID3D11VideoProcessorInputView,
) -> Result<(), String> {
    // ⚠ windows-rs 0.58 footgun: `pInputSurface` is
    // `ManuallyDrop<Option<…>>` — reclaim the COM ref after the call
    // (win or lose) or leak one reference per frame.
    let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
        Enable: true.into(),
        OutputIndex: 0,
        InputFrameOrField: 0,
        PastFrames: 0,
        FutureFrames: 0,
        ppPastSurfaces: std::ptr::null_mut(),
        pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
        ppFutureSurfaces: std::ptr::null_mut(),
        ppPastSurfacesRight: std::ptr::null_mut(),
        pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
        ppFutureSurfacesRight: std::ptr::null_mut(),
    }];
    // SAFETY: processor/view/streams all valid for the call.
    let blt = unsafe { vctx.VideoProcessorBlt(vp, out_view, 0, &streams) };
    // SAFETY: reclaiming the ref we placed above, exactly once.
    unsafe { std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface) };
    blt.map_err(|e| format!("VideoProcessorBlt: {e}"))
}

impl DxgiDirectBackend {
    /// Enumerate adapters, find the one owning the primary output, create
    /// a D3D11 device on it, and start Desktop Duplication on that output.
    ///
    /// Returns `BackendBail::HardError` when no adapter owns a primary
    /// output, the desktop format is neither BGRA8 nor FP16 (10-bit etc. —
    /// out of scope; let the caller fall to scrap/GDI), or any DXGI call
    /// fails for a non-typed reason. The capture pump treats a `HardError`
    /// here as "try the next backend" (scrap, then GDI). FP16 (scRGB — the
    /// ACM/HDR desktop composition format) is ACCEPTED since rc.207 and
    /// converted to sRGB BGRA8 per frame via [`crate::fp16`] — critically,
    /// this backend must own that case because the scrap fallback misreads
    /// FP16 surfaces as BGRA8 (field WINHOST-F: purple 2×-zoomed
    /// flicker on every recomposited frame).
    pub fn primary() -> Result<Self, BackendBail> {
        Self::open(None)
    }

    /// [`Self::primary`], for a session's capture (FR-135 R17 PR 2): with
    /// `open.copy_readback` on, its native CPU frames go through the COPY queue
    /// where the `gpu-cross` child proved that for this adapter
    /// ([`CopyReadback`]). Its gate is read here, and nothing is made until a
    /// frame needs it. FR-135 R17 PR 3: with the session's `cross_adapter`
    /// route home (`cross`, made by the worker when the switch is on), the
    /// route reads its class and gate here too. Off, this is [`Self::primary`].
    pub(crate) fn primary_with(
        open: crate::capture::pace::Open,
        cross: Option<Shared>,
    ) -> Result<Self, BackendBail> {
        let mut backend = Self::open(None)?;
        if open.copy_readback {
            backend.copy = CopyReadback::new(true, open.session);
            backend.copy.at_open(&backend.device);
        }
        if let Some(cross) = cross {
            backend.claimed = cross.borrow_mut().at_open(
                &backend.device,
                backend.zero_copy,
                backend.copy.cpu_form(),
            );
            backend.cross = Some(cross);
        }
        Ok(backend)
    }

    /// [`Self::primary`], reusing `keep`'s device (and its texture pool) when
    /// the primary output is still on that device's adapter and the device is
    /// alive (FR-118 P2-2, see `reset`). Anything else makes a new device.
    fn open(keep: Option<Kept>) -> Result<Self, BackendBail> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().map_err(map_dxgi_err)?;

            let (adapter, output, adapter_name) =
                find_primary_output(&factory).ok_or_else(|| {
                    BackendBail::HardError(io::Error::other(
                        "DXGI-direct: no adapter owns a primary output at origin (0,0)",
                    ))
                })?;

            // Each step maps to a distinct HRESULT on failure (create:
            // DXGI_ERROR_UNSUPPORTED on an idle Optimus adapter; DuplicateOutput:
            // E_INVALIDARG the seat taken / E_ACCESSDENIED on the secure desktop),
            // and try_build_dxgi logs the whole error before falling back to
            // scrap — so the message is self-disambiguating without per-step logs.
            let (device, context, gpu_pool) = match keep.filter(|k| k.fits(&adapter)) {
                Some(k) => {
                    tracing::info!(
                        adapter = %adapter_name,
                        "DXGI-direct: FR-118 kept the device across the rebuild (GPU frames stay on it)"
                    );
                    (k.device, k.context, k.gpu_pool)
                }
                None => {
                    let (device, context) = create_device_on(&adapter).map_err(map_dxgi_err)?;
                    (device, context, None)
                }
            };

            // Desktop Duplication lives on IDXGIOutput1.
            let output1: IDXGIOutput1 = output.cast().map_err(map_dxgi_err)?;
            let duplication = output1
                .DuplicateOutput(&device)
                .map_err(map_duplicate_output_err)?;

            // IDXGIOutputDuplication::GetDesc returns the desc by value
            // (no out-param) in windows-rs 0.58.
            let desc = duplication.GetDesc();
            let width = desc.ModeDesc.Width;
            let height = desc.ModeDesc.Height;

            let desktop_fmt = desc.ModeDesc.Format;
            let fp16 = desktop_fmt == DXGI_FORMAT_R16G16B16A16_FLOAT;
            if desktop_fmt != DXGI_FORMAT_B8G8R8A8_UNORM && !fp16 {
                // 10-bit scanout (R10G10B10A2) and other exotic formats stay
                // out of scope — bail so the pump falls to scrap/GDI. FP16 is
                // handled below (rc.207): it's what ACM/HDR desktops hand out,
                // and the scrap fallback misreads it as BGRA8 (purple garbage),
                // so the direct backend must own that case.
                return Err(BackendBail::HardError(io::Error::other(format!(
                    "DXGI-direct: desktop format {:?} is not BGRA8/FP16 — falling back",
                    desktop_fmt.0
                ))));
            }
            if fp16 {
                // Loud on purpose: this is the observable marker that a host
                // composites in scRGB (Settings → Display → Advanced display →
                // "Automatically manage color for apps", or true HDR). Costs a
                // few ms/frame of CPU convert; turning ACM/HDR off on the host
                // removes it. Field: WINHOST-F purple-flicker incident.
                tracing::warn!(
                    width,
                    height,
                    "DXGI-direct: FP16 (scRGB) desktop detected — ACM/HDR is ON; converting to sRGB on CPU (disable 'Automatically manage color for apps' on this host to avoid the convert cost)"
                );
            }

            tracing::info!(
                adapter = %adapter_name,
                width,
                height,
                fp16,
                "DXGI-direct: bound Desktop Duplication to the primary-output adapter (hybrid-GPU fix)"
            );

            // P8a — metadata rects are only trusted on un-rotated outputs
            // (this backend never re-orients the raw surface copy).
            let rotation = desc.Rotation;
            let rects_trustworthy = rotation == DXGI_MODE_ROTATION_IDENTITY
                || rotation == DXGI_MODE_ROTATION_UNSPECIFIED;
            if !rects_trustworthy {
                tracing::info!(
                    rotation = rotation.0,
                    "DXGI-direct: rotated output — damage metadata degraded to Unknown"
                );
            }

            Ok(Self {
                device,
                context,
                duplication,
                width,
                height,
                staging: None,
                staging_w: 0,
                staging_h: 0,
                staging_fmt: desktop_fmt,
                lut: None,
                rects_trustworthy,
                delivered_any: false,
                meta_moves: Vec::new(),
                meta_dirty: Vec::new(),
                output_cap: None,
                vp: None,
                vp_failed_at: None,
                vp_input_needs_copy: false,
                vp_mid_tex: None,
                zero_copy: gpu_frame::gpu_frames_at_open(),
                gpu_pool,
                gpu_failed_at: None,
                copy: CopyReadback::default(),
                cross: None,
                claimed: false,
            })
        }
    }

    /// P8a — read the duplication metadata for the CURRENTLY HELD frame
    /// (valid only between `AcquireNextFrame` and `ReleaseFrame`).
    /// Damage = dirty rects ∪ move DESTINATION rects (the changed-pixel
    /// superset under the API's cumulative-metadata contract), clipped
    /// to the staging dims. Any anomaly (metadata call failure, zero
    /// metadata on an image-carrying frame, buffer weirdness) degrades
    /// to a FULL-FRAME rect — motion-true, never an under-report.
    fn read_damage(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) -> Damage {
        if !self.rects_trustworthy {
            return Damage::Unknown;
        }
        let full = || {
            Damage::Tracked(vec![DirtyRect {
                x: 0,
                y: 0,
                w: self.width,
                h: self.height,
            }])
        };
        let total = frame_info.TotalMetadataBufferSize as usize;
        if total == 0 {
            // An image-carrying frame with no move/dirty metadata —
            // shouldn't happen for real damage, so claim everything.
            return full();
        }
        const MOVE_SZ: usize = std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        const DIRTY_SZ: usize = std::mem::size_of::<RECT>();
        // The metadata API speaks BYTES, not element counts — lock the
        // struct sizes at compile time (the classic DXGI footgun).
        const _: () = assert!(MOVE_SZ == 24 && DIRTY_SZ == 16);
        // Size each typed buffer to hold the WHOLE metadata block (the
        // API reports one combined byte budget; over-allocating per
        // array is the documented safe pattern).
        self.meta_moves
            .resize(total.div_ceil(MOVE_SZ), DXGI_OUTDUPL_MOVE_RECT::default());
        self.meta_dirty
            .resize(total.div_ceil(DIRTY_SZ), RECT::default());

        let mut moves_bytes: u32 = 0;
        // SAFETY: buffer sized ≥ total bytes; valid only while the frame
        // is held (caller guarantees), out-params valid for the call.
        if unsafe {
            self.duplication.GetFrameMoveRects(
                (self.meta_moves.len() * MOVE_SZ) as u32,
                self.meta_moves.as_mut_ptr(),
                &mut moves_bytes,
            )
        }
        .is_err()
        {
            return full();
        }
        let mut dirty_bytes: u32 = 0;
        // SAFETY: same contract as above.
        if unsafe {
            self.duplication.GetFrameDirtyRects(
                (self.meta_dirty.len() * DIRTY_SZ) as u32,
                self.meta_dirty.as_mut_ptr(),
                &mut dirty_bytes,
            )
        }
        .is_err()
        {
            return full();
        }
        // Byte counts → element counts (the classic DXGI footgun — the
        // API speaks BYTES; a unit test locks the conversion sizes).
        let n_moves = (moves_bytes as usize) / MOVE_SZ;
        let n_dirty = (dirty_bytes as usize) / DIRTY_SZ;
        let mut out = Vec::with_capacity(n_moves + n_dirty);
        let clip = |r: &RECT| -> Option<DirtyRect> {
            let x = r.left.max(0) as u32;
            let y = r.top.max(0) as u32;
            let x1 = (r.right.max(0) as u32).min(self.width);
            let y1 = (r.bottom.max(0) as u32).min(self.height);
            let x = x.min(self.width);
            let y = y.min(self.height);
            (x1 > x && y1 > y).then(|| DirtyRect {
                x,
                y,
                w: x1 - x,
                h: y1 - y,
            })
        };
        for m in &self.meta_moves[..n_moves] {
            if let Some(r) = clip(&m.DestinationRect) {
                out.push(r);
            }
        }
        for d in &self.meta_dirty[..n_dirty] {
            if let Some(r) = clip(d) {
                out.push(r);
            }
        }
        if out.is_empty() {
            // Metadata present but everything clipped away — claim the
            // frame rather than under-report.
            return full();
        }
        Damage::Tracked(out)
    }

    /// Ensure `self.staging` is a STAGING texture matching the acquired
    /// frame's dimensions + format. Recreates on a resolution change and
    /// updates `self.width`/`height` to the authoritative texture size.
    fn ensure_staging(&mut self, src: &ID3D11Texture2D) -> Result<(), BackendBail> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: src is a valid ID3D11Texture2D from AcquireNextFrame.
        unsafe { src.GetDesc(&mut desc) };

        let stale = match self.staging {
            Some(_) => {
                self.staging_w != desc.Width
                    || self.staging_h != desc.Height
                    || self.staging_fmt != desc.Format
            }
            None => true,
        };
        if !stale {
            return Ok(());
        }

        // Start from the source texture's desc and override usage/access so
        // the staging copy is CPU-readable. The flag fields are raw u32 in
        // windows-rs 0.58 (not the typed newtypes used at the call sites).
        let mut sdesc = desc;
        sdesc.Usage = D3D11_USAGE_STAGING;
        sdesc.BindFlags = 0;
        sdesc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
        sdesc.MiscFlags = 0;

        let mut staging: Option<ID3D11Texture2D> = None;
        // SAFETY: sdesc is fully initialised; no initial data; out-param.
        unsafe {
            self.device
                .CreateTexture2D(&sdesc, None, Some(&mut staging))
        }
        .map_err(map_dxgi_err)?;
        let staging = staging.ok_or_else(|| {
            BackendBail::HardError(io::Error::other(
                "DXGI-direct: CreateTexture2D null staging",
            ))
        })?;

        self.staging = Some(staging);
        self.staging_w = desc.Width;
        self.staging_h = desc.Height;
        self.staging_fmt = desc.Format;
        // Authoritative dimensions come from the actual desktop texture,
        // not the duplication ModeDesc (handles a mid-session resolution
        // change without a full reset()).
        self.width = desc.Width;
        self.height = desc.Height;
        Ok(())
    }

    /// Phase B — attempt the GPU scale-before-readback path. `Some` =
    /// a scaled frame was produced (source = native dims; damage is
    /// stamped by `frame()`); `None` = take the native CPU path (cap
    /// absent/not-a-shrink, rotated output, FP16/HDR desktop, VP
    /// unavailable, or a contained VP failure). NOTHING here may
    /// surface as a [`BackendBail`] — a VP quirk must not cost this
    /// healthy backend its DXGI seat.
    fn try_gpu_scaled(&mut self, src: &ID3D11Texture2D) -> Option<DxgiFrame> {
        let (tw, th) = self.scale_box(src)?;
        match self.vp_blt_and_read(src, tw, th) {
            Ok(bytes) => Some(DxgiFrame {
                data: bytes.into(),
                width: tw,
                height: th,
                stride: tw * 4,
                // Stamped (and scaled) by frame() while the dup frame is
                // still held — same flow as the native path.
                damage: Damage::Unknown,
                source: Some((self.width, self.height)),
                // Timed by read_acquired, which owns the whole readback.
                readback_us: None,
            }),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    retry_s = VP_RETRY_AFTER.as_secs(),
                    "DXGI-direct: GPU scale failed — delivering native (CPU resample fallback)"
                );
                self.vp = None;
                self.vp_failed_at = Some(std::time::Instant::now());
                None
            }
        }
    }

    /// Phase B — the box this frame is scaled to before delivery, with the
    /// VideoProcessor for it built. `None` = deliver native: the cap is absent
    /// or not a shrink, the output is rotated, the desktop is FP16, or the
    /// processor is unavailable (a failure is contained and retried after
    /// [`VP_RETRY_AFTER`], like every VP failure).
    fn scale_box(&mut self, src: &ID3D11Texture2D) -> Option<(u32, u32)> {
        if !gpu_scale_enabled() {
            return None;
        }
        let (tw, th) = self.output_cap?;
        if tw == 0 || th == 0 || (tw >= self.width && th >= self.height) {
            return None; // shrink-only; cap-at-native is a passthrough
        }
        if !self.rects_trustworthy {
            return None; // rotated output — v1 exclusion (raw-copy path)
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture + out-param.
        unsafe { src.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return None; // FP16/scRGB (ACM/HDR) — v1 exclusion, LUT path
        }
        if let Some(when) = self.vp_failed_at {
            if when.elapsed() < VP_RETRY_AFTER {
                return None;
            }
            self.vp_failed_at = None;
        }
        let need = ((self.width, self.height), (tw, th));
        if self.vp.as_ref().map(|v| v.key) != Some(need) {
            tracing::info!(
                in_w = self.width,
                in_h = self.height,
                out_w = tw,
                out_h = th,
                src_bind_flags = desc.BindFlags,
                "DXGI-direct: building GPU scale-before-readback (D3D11 VideoProcessor)"
            );
            match VpState::create(&self.device, need.0, need.1) {
                Ok(v) => self.vp = Some(v),
                Err(e) => {
                    tracing::warn!(
                        error = %e,
                        retry_s = VP_RETRY_AFTER.as_secs(),
                        "DXGI-direct: VideoProcessor unavailable — staying on the CPU resample path"
                    );
                    self.vp = None;
                    self.vp_failed_at = Some(std::time::Instant::now());
                    return None;
                }
            }
        }
        Some((tw, th))
    }

    /// FR-118 P2 — with GPU frames on, copy this frame into a texture of the GPU
    /// pool (through the VideoProcessor when the pump asked for a smaller box)
    /// and deliver it on the GPU. `None` = this frame takes the CPU path: GPU
    /// frames were off at the open, the desktop is FP16 or rotated (the LUT and raw-copy
    /// paths), or the GPU path failed and its retry has not come round. Like
    /// every VP failure, nothing here may surface as a [`BackendBail`].
    fn try_gpu_frame(&mut self, src: &ID3D11Texture2D) -> Option<DxgiFrame> {
        if !self.zero_copy || !self.rects_trustworthy {
            return None;
        }
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture + out-param.
        unsafe { src.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return None;
        }
        if let Some(when) = self.gpu_failed_at {
            if when.elapsed() < VP_RETRY_AFTER {
                return None;
            }
            self.gpu_failed_at = None;
        }
        match self.gpu_frame(src, desc.Width, desc.Height) {
            Ok(f) => Some(f),
            Err(e) => {
                tracing::warn!(
                    error = %e,
                    retry_s = VP_RETRY_AFTER.as_secs(),
                    "DXGI-direct: FR-118 GPU frame failed — CPU frames until the retry"
                );
                self.gpu_failed_at = Some(std::time::Instant::now());
                None
            }
        }
    }

    /// The GPU frame itself: a pool texture of the delivered box, filled by
    /// one GPU copy (native) or by the VideoProcessor's scale and a copy of
    /// its output (a smaller box). Nothing is read back here.
    fn gpu_frame(
        &mut self,
        src: &ID3D11Texture2D,
        native_w: u32,
        native_h: u32,
    ) -> Result<DxgiFrame, String> {
        // The acquired texture's own dims are the truth after a mode change,
        // as `ensure_staging` takes them on the CPU path.
        self.width = native_w;
        self.height = native_h;
        if self.gpu_pool.is_none() {
            let pool = TexturePool::new(&self.device).map_err(|e| e.to_string())?;
            tracing::info!(
                width = native_w,
                height = native_h,
                "DXGI-direct: FR-118 zero-copy ON — frames stay on the GPU, read back only if a consumer asks"
            );
            self.gpu_pool = Some(pool);
        }
        let scaled = self.scale_box(src);
        let (w, h) = scaled.unwrap_or((native_w, native_h));
        let pool = self.gpu_pool.as_ref().ok_or("no texture pool")?;
        let texture = pool.take(w, h).map_err(|e| e.to_string())?;
        match scaled {
            Some(_) => {
                let out = self.vp_blt(src)?;
                // SAFETY: two BGRA8 textures of the scaled box on this device.
                unsafe { self.context.CopyResource(&texture, &out) };
            }
            // SAFETY: two BGRA8 textures of the native dims on this device.
            None => unsafe { self.context.CopyResource(&texture, src) },
        }
        let pool = self.gpu_pool.as_ref().ok_or("no texture pool")?;
        Ok(DxgiFrame {
            data: FrameData::Gpu(pool.frame(texture, w, h)),
            width: w,
            height: h,
            stride: w * 4,
            // Stamped (and scaled) by frame(), as on the CPU paths.
            damage: Damage::Unknown,
            source: scaled.map(|_| (native_w, native_h)),
            readback_us: None,
        })
    }

    /// The per-frame VP work, read back into CPU memory: [`Self::vp_blt`],
    /// then a copy to the SMALL staging and a packed readback. String errors
    /// only — the caller owns containment.
    fn vp_blt_and_read(
        &mut self,
        src: &ID3D11Texture2D,
        tw: u32,
        th: u32,
    ) -> Result<Vec<u8>, String> {
        let out_tex = self.vp_blt(src)?;
        let small_staging = self
            .vp
            .as_ref()
            .ok_or("vp state missing")?
            .small_staging
            .clone();
        // SAFETY: dim/format-matched DEFAULT → STAGING copy.
        unsafe { self.context.CopyResource(&small_staging, &out_tex) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging texture with CPU read; out-param valid. The Map
        // is what forces GPU completion before ReleaseFrame — same
        // discipline as the native readback, now over ~3.5× fewer bytes.
        unsafe {
            self.context
                .Map(&small_staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(|e| format!("Map(small staging): {e}"))?;
        let w = tw as usize;
        let h = th as usize;
        let stride = w * 4;
        let mut bytes = vec![0u8; stride * h];
        // SAFETY: mapped region holds RowPitch*h bytes; per-row copy is
        // bounded by min(stride, RowPitch) on both sides.
        unsafe {
            let src_ptr = mapped.pData as *const u8;
            let row_pitch = mapped.RowPitch as usize;
            let copy_w = stride.min(row_pitch);
            for y in 0..h {
                std::ptr::copy_nonoverlapping(
                    src_ptr.add(y * row_pitch),
                    bytes.as_mut_ptr().add(y * stride),
                    copy_w,
                );
            }
            self.context.Unmap(&small_staging, 0);
        }
        Ok(bytes)
    }

    /// The per-frame VP work on the GPU: input view (direct on the dup
    /// surface, or through the intermediate copy once a driver rejects the
    /// direct view) → Blt into the processor's output texture, which comes
    /// back. String errors only — the caller owns containment.
    fn vp_blt(&mut self, src: &ID3D11Texture2D) -> Result<ID3D11Texture2D, String> {
        let (vdev, vctx, venum, vp, out_view, out_tex) = {
            let s = self.vp.as_ref().ok_or("vp state missing")?;
            (
                s.vdev.clone(),
                s.vctx.clone(),
                s.venum.clone(),
                s.vp.clone(),
                s.out_view.clone(),
                s.out_tex.clone(),
            )
        };
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let view_src: ID3D11Texture2D = if self.vp_input_needs_copy {
            let mid = self.ensure_vp_mid_tex()?;
            // SAFETY: dim/format-matched textures on the owning context.
            unsafe { self.context.CopyResource(&mid, src) };
            mid
        } else {
            src.clone()
        };
        let mut in_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: valid resource/enumerator/desc + out-param.
        let created = unsafe {
            vdev.CreateVideoProcessorInputView(&view_src, &venum, &iv_desc, Some(&mut in_view))
        };
        let in_view = match (created, in_view) {
            (Ok(()), Some(v)) => v,
            (Err(e), _) if !self.vp_input_needs_copy => {
                // Some drivers reject a view directly on the duplication
                // surface — route through one native GPU-GPU copy from
                // now on (still eliminates the big CPU readback).
                tracing::info!(
                    error = %e,
                    "DXGI-direct: direct VP input view rejected — switching to the intermediate-copy route"
                );
                self.vp_input_needs_copy = true;
                let mid = self.ensure_vp_mid_tex()?;
                // SAFETY: as above.
                unsafe { self.context.CopyResource(&mid, src) };
                let mut retry: Option<ID3D11VideoProcessorInputView> = None;
                // SAFETY: as above.
                unsafe {
                    vdev.CreateVideoProcessorInputView(&mid, &venum, &iv_desc, Some(&mut retry))
                }
                .map_err(|e| format!("CreateVideoProcessorInputView(mid): {e}"))?;
                retry.ok_or("CreateVideoProcessorInputView(mid) returned None")?
            }
            (Err(e), _) => return Err(format!("CreateVideoProcessorInputView: {e}")),
            (Ok(()), None) => return Err("CreateVideoProcessorInputView returned None".into()),
        };
        blt_into(&vctx, &vp, &out_view, in_view)?;
        Ok(out_tex)
    }

    /// Lazy native-size RENDER_TARGET texture for the intermediate-copy
    /// input route. Rebuilt when the native dims change; dropped with
    /// the backend on `reset()`.
    fn ensure_vp_mid_tex(&mut self) -> Result<ID3D11Texture2D, String> {
        if let Some(t) = &self.vp_mid_tex {
            let mut d = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid texture + out-param.
            unsafe { t.GetDesc(&mut d) };
            if d.Width == self.width && d.Height == self.height {
                return Ok(t.clone());
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.width,
            Height: self.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut t: Option<ID3D11Texture2D> = None;
        // SAFETY: valid desc + out-param.
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut t)) }
            .map_err(|e| format!("CreateTexture2D(mid): {e}"))?;
        let t = t.ok_or("CreateTexture2D(mid) returned None")?;
        self.vp_mid_tex = Some(t.clone());
        Ok(t)
    }

    /// Copy the acquired GPU texture into the staging texture, map it, and
    /// read out a tightly-packed BGRA8 buffer. Called between
    /// AcquireNextFrame and ReleaseFrame. FR-135 R17 PR 2: or have the COPY
    /// queue copy it, its rows read after the release ([`Held::Copied`]).
    fn read_acquired(
        &mut self,
        resource: Option<IDXGIResource>,
        gpu_frames: bool,
    ) -> Result<Held, BackendBail> {
        // FR-118 P0 — the whole readback is timed, a GPU scale's included.
        let started = std::time::Instant::now();
        let resource = resource.ok_or_else(|| {
            BackendBail::HardError(io::Error::other(
                "DXGI-direct: AcquireNextFrame returned a null resource",
            ))
        })?;
        let src: ID3D11Texture2D = resource.cast().map_err(map_dxgi_err)?;

        // FR-118 P2 — with the switch on, the frame stays on the GPU: nothing
        // is read back here, so it reports no readback time.
        if gpu_frames && let Some(f) = self.try_gpu_frame(&src) {
            return Ok(Held::Read(f));
        }

        // FR-135 R17 PR 3 — `cross_adapter`, in a session it claims: a BGRA8
        // frame on an output that is not rotated crosses to NVENC's adapter
        // where the route is proven, and lands after the release. Not crossed,
        // it is read on the CPU below. Off, nothing here runs.
        if self.claimed
            && let Some(cross) = self.cross.clone()
        {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid texture + out-param.
            unsafe { src.GetDesc(&mut desc) };
            let plain = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM && self.rects_trustworthy;
            let crossing = cross.borrow_mut().cross(
                &self.device,
                &src,
                (desc.Width, desc.Height),
                plain,
                self.copy.cpu_form(),
            );
            match crossing {
                Crossing::Cpu => {}
                Crossing::Crossed => {
                    // The acquired texture's own dims are the truth after a
                    // mode change, as on the other paths.
                    self.width = desc.Width;
                    self.height = desc.Height;
                    return Ok(Held::Crossed {
                        width: desc.Width,
                        height: desc.Height,
                    });
                }
                Crossing::Dropped => return Ok(Held::Dropped),
            }
        }

        // Phase B — GPU scale-before-readback when the pump asked for a
        // smaller box and the path is available. Any refusal or failure
        // falls through to the native readback below unchanged.
        if let Some(f) = self.try_gpu_scaled(&src) {
            let readback_us = Some(started.elapsed().as_micros() as u64);
            return Ok(Held::Read(DxgiFrame { readback_us, ..f }));
        }

        // FR-135 R17 PR 2 — `copy_readback`, with its switch on: a native
        // BGRA8 frame goes through the COPY queue where the gate says so. Off,
        // nothing here runs, and every frame takes `Map` below, as before.
        if self.copy.on() {
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            // SAFETY: valid texture + out-param.
            unsafe { src.GetDesc(&mut desc) };
            let bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
            match self
                .copy
                .read(&self.device, &src, desc.Width, desc.Height, bgra)
            {
                Outcome::Map => {}
                Outcome::Copied => {
                    self.copied(&desc);
                    return Ok(Held::Copied {
                        width: desc.Width,
                        height: desc.Height,
                        before_us: started.elapsed().as_micros() as u64,
                    });
                }
                Outcome::Dropped => return Ok(Held::Dropped),
            }
        }

        self.ensure_staging(&src)?;
        let staging = self
            .staging
            .as_ref()
            .expect("ensure_staging guarantees Some on Ok");

        // GPU copy desktop → CPU-readable staging.
        // SAFETY: staging + src are valid, format/dim-matched textures.
        unsafe { self.context.CopyResource(staging, &src) };

        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        // SAFETY: staging is a STAGING texture with CPU read access; the
        // mapped out-param is valid for the duration of the call.
        unsafe {
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
        }
        .map_err(map_dxgi_err)?;

        let w = self.width as usize;
        let h = self.height as usize;
        let stride = w * 4;
        let mut bytes = vec![0u8; stride * h];
        if self.staging_fmt == DXGI_FORMAT_R16G16B16A16_FLOAT {
            // rc.207 — FP16 (scRGB) desktop: convert each RGBA16F row (8 B/px)
            // to BGRA8 through the half→sRGB LUT. `ensure_staging` keeps
            // `staging_fmt` in sync with the ACTUAL acquired texture, so an
            // ACM toggle mid-session flips this branch on the next frame.
            let lut = self.lut.get_or_insert_with(fp16::build_half_to_srgb_lut);
            // SAFETY: mapped.pData points to at least RowPitch*height bytes;
            // each row slice is bounded by min(w, RowPitch/8) pixels so we
            // never over-read a row (RowPitch >= w*8 in practice — driver
            // pads rows up), and the dst row is exactly `stride` bytes.
            unsafe {
                let src_ptr = mapped.pData as *const u8;
                let row_pitch = mapped.RowPitch as usize;
                let px = w.min(row_pitch / 8);
                for y in 0..h {
                    let src_row = std::slice::from_raw_parts(src_ptr.add(y * row_pitch), px * 8);
                    fp16::convert_row_rgba16f_to_bgra8(
                        src_row,
                        &mut bytes[y * stride..(y + 1) * stride],
                        px,
                        lut,
                    );
                }
                self.context.Unmap(staging, 0);
            }
        } else {
            // SAFETY: mapped.pData points to at least RowPitch*height bytes;
            // we copy min(stride, RowPitch) per row into a stride*height buf,
            // so neither side is over-read / over-written. RowPitch >= stride
            // always (driver pads rows up), so copy_w == stride in practice.
            unsafe {
                let src_ptr = mapped.pData as *const u8;
                let row_pitch = mapped.RowPitch as usize;
                let copy_w = stride.min(row_pitch);
                for y in 0..h {
                    std::ptr::copy_nonoverlapping(
                        src_ptr.add(y * row_pitch),
                        bytes.as_mut_ptr().add(y * stride),
                        copy_w,
                    );
                }
                self.context.Unmap(staging, 0);
            }
        }

        Ok(Held::Read(DxgiFrame {
            data: bytes.into(),
            width: self.width,
            height: self.height,
            stride: stride as u32,
            damage: Damage::Unknown,
            source: None,
            readback_us: Some(started.elapsed().as_micros() as u64),
        }))
    }

    /// FR-135 R17 PR 2 — the COPY queue read a frame of `desc`: its dims are
    /// the truth now, as `ensure_staging` takes them on `Map`'s path. A desktop
    /// whose format changed since the staging texture was made drops it, so a
    /// later `Map` frame makes one of the right format, and [`DxgiCapture::kind`]
    /// stops reading FP16.
    fn copied(&mut self, desc: &D3D11_TEXTURE2D_DESC) {
        self.width = desc.Width;
        self.height = desc.Height;
        if self.staging_fmt != desc.Format {
            self.staging = None;
            self.staging_fmt = desc.Format;
        }
    }

    /// FR-135 R17 PR 2 — after the release: a copied frame's rows, out of the
    /// READBACK buffer into a buffer of the pool. `readback_us` spans what
    /// `Map`'s does, from the same start to the last row out, the release left
    /// out on both.
    fn copied_frame(
        &mut self,
        (width, height, before_us): (u32, u32, u64),
        damage: Damage,
    ) -> Result<DxgiFrame, BackendBail> {
        let started = std::time::Instant::now();
        // `None` only with no copied frame, which `Held::Copied` rules out:
        // were it to come, it would mean what Transient means, not now.
        let data = self
            .copy
            .rows_out(width, height)
            .ok_or(BackendBail::Transient)?;
        let readback_us = before_us + started.elapsed().as_micros() as u64;
        self.delivered_any = true;
        Ok(DxgiFrame {
            data,
            width,
            height,
            stride: width * 4,
            damage,
            source: None,
            readback_us: Some(readback_us),
        })
    }

    /// FR-135 R17 PR 3 — after the release: land the frame `cross_adapter`
    /// crossed, scaled on the landing device when the pump asked a smaller box.
    /// A refusal drops the frame, which went back at its release.
    fn landed_frame(
        &mut self,
        (width, height): (u32, u32),
        damage: Damage,
    ) -> Result<DxgiFrame, BackendBail> {
        let Some(cross) = self.cross.clone() else {
            return Err(BackendBail::Transient);
        };
        let scaled = self.landed_box((width, height));
        let landed = cross.borrow_mut().land(scaled, self.copy.cpu_form());
        let Some(landed) = landed else {
            return Err(BackendBail::Transient);
        };
        let (w, h) = landed.dims;
        let damage = match landed.source {
            Some((nw, nh)) => crate::capture::scale_damage(&damage, nw, nh, w, h),
            None => damage,
        };
        self.delivered_any = true;
        Ok(DxgiFrame {
            data: FrameData::Gpu(landed.frame),
            width: w,
            height: h,
            stride: w * 4,
            damage,
            source: landed.source,
            readback_us: None,
        })
    }

    /// FR-135 R17 PR 3 — the box a landed frame of `native` size is scaled to,
    /// by [`Self::scale_box`]'s rules: the pump's cap when it is a shrink, and
    /// GPU scaling on. A crossed frame is BGRA8 on an output that is not
    /// rotated.
    fn landed_box(&self, (width, height): (u32, u32)) -> Option<(u32, u32)> {
        if !gpu_scale_enabled() {
            return None;
        }
        let (tw, th) = self.output_cap?;
        if tw == 0 || th == 0 || (tw >= width && th >= height) {
            return None;
        }
        Some((tw, th))
    }

    /// FR-135 R17 PR 3 — whether the route dropped the last frame with its
    /// damage. Off, `false`, and nothing is read.
    fn cross_damage_lost(&self) -> bool {
        self.cross
            .as_ref()
            .is_some_and(|cross| cross.borrow_mut().take_damage_lost())
    }
}

/// FR-135 R17 PR 3 — the arm's name for the heartbeat and the stage's rung:
/// `-fp16` on an FP16 desktop, `-cross` while frames land on NVENC's adapter,
/// `-gpu` while they stay on the panel's GPU.
fn arm_name(fp16: bool, panel_gpu: bool, landed: bool) -> &'static str {
    if fp16 {
        "dxgi-direct-fp16"
    } else if landed {
        "dxgi-direct-cross"
    } else if panel_gpu {
        // FR-118 P2 — the frames are on the GPU.
        "dxgi-direct-gpu"
    } else {
        "dxgi-direct"
    }
}

/// What [`DxgiDirectBackend::read_acquired`] did with the frame it holds.
enum Held {
    /// Read: today's frame, its damage still to stamp.
    Read(DxgiFrame),
    /// FR-135 R17 PR 2 — copied by the COPY queue, its fence seen. Its damage
    /// is read while the frame is held, and its rows after the release.
    /// `before_us`: the readback's time until the fence was seen.
    Copied {
        width: u32,
        height: u32,
        before_us: u64,
    },
    /// FR-135 R17 PR 3 — crossed to NVENC's adapter by `cross_adapter`, its
    /// copy seen. Its damage is read while the frame is held, and it lands
    /// after the release ([`DxgiDirectBackend::landed_frame`]).
    Crossed { width: u32, height: u32 },
    /// FR-135 R17 PR 2 — the copy may still run: the frame is released and
    /// dropped, and the next one's damage reads `Unknown`.
    Dropped,
}

impl DxgiCapture for DxgiDirectBackend {
    fn frame(
        &mut self,
        output_cap: Option<(u32, u32)>,
        wait_ms: u32,
    ) -> Result<DxgiFrame, BackendBail> {
        // Phase B field fix (2026-08-21, winhost-a/corplap): a refine Up flips the
        // cap Some→None while the desktop is AT REST — but every real frame
        // delivered under the rung was GPU-scaled, so the pump's keepalive
        // holds no native pixels and the "crisp native IDR" can never ship
        // ("text doesn't crystallize", heartbeats pinned at width=1024
        // after every Up). Desktop Duplication cannot re-deliver a static
        // desktop on demand — but the FIRST acquire after a duplication
        // (re)creation carries the CURRENT image (the delivered_any guard
        // exists for exactly that). Surface AccessLost here: the pump's
        // standard recovery rebuilds this backend, and the next acquire
        // hands the pump a native frame to refine from. Cost: one backend
        // rebuild per cap-LIFT, bounded by the refine Up cooldown; the
        // Down direction needs nothing (motion is flowing by definition).
        if output_cap.is_none() && self.output_cap.is_some() {
            self.output_cap = None;
            tracing::debug!(
                "DXGI-direct: output cap lifted at rest — recycling duplication so the native redeliver can ship"
            );
            return Err(BackendBail::AccessLost);
        }
        self.output_cap = output_cap;
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // #3272 — the wait is safe here: this is the capture's own thread, so
        // nothing on the runtime waits with it. A timeout is
        // DXGI_ERROR_WAIT_TIMEOUT on a static desktop (mapped to Transient).
        //
        // ⚠️ A capture that waits keeps this device to itself, so its frames
        // stay off the GPU: a thread waiting in AcquireNextFrame holds the
        // device's multithread lock (measured on #3272: taking the lock went
        // from 1 µs to 22 ms, and a readback from 6 ms to 67 ms), and an encoder
        // reads a GPU frame back on this device from another thread. Polling
        // instead is no way out: the 2 ms poll cost 11 ms of L4 on a still screen,
        // on a guest with no real GPU. The RTP pump waits, and its H.264 encoders
        // read every frame back anyway. A DataChannel pump waits only on a
        // session whose capture hands out no GPU frame to begin with (FR-135
        // R4a, `capture::pace::dc_capture_wait`). FR-135 R17 PR 3: a session
        // `cross_adapter` claims hands out none on this device at all
        // (`cross_adapter::panel_gpu`); the frames it lands are on NVENC's
        // device, which this wait does not lock (`capture::pace::lands`).
        let gpu_frames = wait_ms == 0;
        // SAFETY: out-params are valid; duplication is live.
        unsafe {
            self.duplication
                .AcquireNextFrame(wait_ms, &mut frame_info, &mut resource)
        }
        .map_err(map_dxgi_err)?;

        // P8a — pointer-only update (mouse moved, no image change):
        // release + Transient instead of paying an 8-33 MB readback and
        // surfacing a fake "real frame" that blocks the idle-refine
        // keepalive path during mouse wiggle (and feeds the settle gate
        // a phantom burst). Guarded by `delivered_any`: the FIRST
        // acquire after (re)creation can carry the current desktop
        // image with LastPresentTime==0 — skipping it on a static
        // desktop would black-screen the session until the next change.
        if self.delivered_any
            && frame_info.LastPresentTime == 0
            && frame_info.AccumulatedFrames == 0
        {
            // SAFETY: pairs with the successful AcquireNextFrame above.
            unsafe {
                if let Err(e) = self.duplication.ReleaseFrame() {
                    tracing::trace!(?e, "DXGI-direct: ReleaseFrame (non-fatal)");
                }
            }
            return Err(BackendBail::Transient);
        }

        // From here we hold the frame and MUST ReleaseFrame before the
        // next AcquireNextFrame, on every path. read_acquired never
        // touches self.duplication, so the borrows don't overlap; the
        // metadata read MUST happen while the frame is still held.
        let mut result =
            self.read_acquired(resource, cross_adapter::panel_gpu(gpu_frames, self.claimed));
        let mut copied = None;
        match result.as_mut() {
            Ok(Held::Read(f)) => {
                f.damage = self.read_damage(&frame_info);
                // Phase B — a GPU-scaled frame's damage must share ITS
                // coordinate space (the codebase invariant behind
                // area_permille + ROI hints); the duplication metadata is in
                // native coords, so re-project it through the same per-edge
                // floor/ceil the CPU resample uses.
                if let Some((nw, nh)) = f.source {
                    f.damage = crate::capture::scale_damage(&f.damage, nw, nh, f.width, f.height);
                }
                // FR-135 R17 PR 3 — either form's dropped frame: both are
                // taken, so neither carries over.
                if self.copy.take_damage_lost() | self.cross_damage_lost() {
                    f.damage = Damage::Unknown;
                }
                self.delivered_any = true;
            }
            // FR-135 R17 PR 2 — a copied frame's damage, while it is held.
            // PR 3: a crossed frame's, likewise.
            Ok(Held::Copied { .. } | Held::Crossed { .. }) => {
                copied = Some(self.read_damage(&frame_info));
            }
            Ok(Held::Dropped) | Err(_) => {}
        }
        // SAFETY: pairs with the AcquireNextFrame that just succeeded.
        unsafe {
            if let Err(e) = self.duplication.ReleaseFrame() {
                tracing::trace!(?e, "DXGI-direct: ReleaseFrame (non-fatal)");
            }
        }
        match result? {
            Held::Read(f) => Ok(f),
            Held::Copied {
                width,
                height,
                before_us,
            } => {
                let damage = copied.unwrap_or(Damage::Unknown);
                let damage = if self.copy.take_damage_lost() | self.cross_damage_lost() {
                    Damage::Unknown
                } else {
                    damage
                };
                self.copied_frame((width, height, before_us), damage)
            }
            // FR-135 R17 PR 3 — a crossed frame lands now, after its release.
            Held::Crossed { width, height } => {
                let damage = copied.unwrap_or(Damage::Unknown);
                let damage = if self.copy.take_damage_lost() | self.cross_damage_lost() {
                    Damage::Unknown
                } else {
                    damage
                };
                self.landed_frame((width, height), damage)
            }
            // Released and dropped: no frame this tick, as on a still desktop.
            Held::Dropped => Err(BackendBail::Transient),
        }
    }

    fn reset(&mut self) -> Result<(), BackendBail> {
        // Rebuild everything (adapter re-enum + device + duplication). The
        // display config may have changed across the AccessLost (resolution
        // swap during a lock screen), so re-deriving from scratch is the
        // safe move — same as the scrap backend's reset().
        //
        // FR-118 P2-2 — except the device, while GPU frames are on and the
        // primary output is still on its adapter: the encoder takes GPU
        // frames from this device, and a new one would cost it a reopen (a
        // QSV open is 0.6–0.9 s) and a keyframe after every lock, unlock and
        // cap lift. The duplication is still rebuilt from scratch.
        //
        // FR-135 R17 PR 2 — and while `copy_readback`'s D3D12 objects are made
        // on the device: they live across the rebuild with it, and the gate is
        // read again for the adapter the rebuild opened on. A rebuild that
        // fails leaves them, and this backend, as they were.
        let keep = (self.zero_copy || self.copy.has_path()).then(|| Kept {
            device: self.device.clone(),
            context: self.context.clone(),
            gpu_pool: self.gpu_pool.take(),
        });
        let device = self.device.as_raw();
        let mut rebuilt = Self::open(keep)?;
        let same_device = rebuilt.device.as_raw() == device;
        rebuilt.copy = std::mem::take(&mut self.copy).carried(same_device);
        rebuilt.copy.at_open(&rebuilt.device);
        // FR-135 R17 PR 3 — the route's home goes on with the session: its
        // halves stay made, the old duplication's surfaces go, and its class
        // and gate are read again for the adapter the rebuild opened on.
        if let Some(cross) = self.cross.take() {
            rebuilt.claimed = cross.borrow_mut().at_open(
                &rebuilt.device,
                rebuilt.zero_copy,
                rebuilt.copy.cpu_form(),
            );
            rebuilt.cross = Some(cross);
        }
        *self = rebuilt;
        Ok(())
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn kind(&self) -> &'static str {
        // Distinct name so the capture-timing heartbeat (`backend=` field in
        // agent_logs) shows fleet-wide which hosts are paying the FP16
        // convert — the observable half of the rc.207 ACM/HDR fix.
        arm_name(
            self.staging_fmt == DXGI_FORMAT_R16G16B16A16_FLOAT,
            self.gpu_pool.is_some() && self.gpu_failed_at.is_none(),
            self.cross
                .as_ref()
                .is_some_and(|cross| cross.borrow().lands()),
        )
    }
}

/// FR-118 P2-3 — a D3D11 device on the adapter that owns the primary output, so the
/// capability probe opens the GPU input form where a session will. `None` when no
/// adapter owns one or the device would not open. Gated as `probe_gpu`, its one caller.
#[cfg(feature = "ffmpeg-encoder")]
pub(crate) fn primary_output_device() -> Option<ID3D11Device> {
    // SAFETY: DXGI enumeration, then a device on the live adapter it found.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let (adapter, _output, _name) = find_primary_output(&factory)?;
        create_device_on(&adapter)
            .ok()
            .map(|(device, _context)| device)
    }
}

/// Walk every DXGI adapter + output; return the (adapter, output, adapter
/// name) that owns the primary output — the one whose desktop rect top-left
/// is the virtual-desktop origin (0,0). Software adapters are skipped. This
/// is the adapter Desktop Duplication must bind to; on Optimus it's the
/// iGPU (the dGPU owns no output).
///
/// # Safety
/// Calls DXGI enumeration vtable methods; `factory` must be a live
/// `IDXGIFactory1`.
pub(crate) unsafe fn find_primary_output(
    factory: &IDXGIFactory1,
) -> Option<(IDXGIAdapter1, IDXGIOutput, String)> {
    let mut adapter_index = 0u32;
    loop {
        let adapter: IDXGIAdapter1 = match unsafe { factory.EnumAdapters1(adapter_index) } {
            Ok(a) => a,
            Err(_) => break,
        };
        adapter_index += 1;

        let desc1 = unsafe { adapter.GetDesc1() }.ok();
        // Skip software / WARP adapters — they own no real display output.
        if let Some(d) = &desc1
            && (DXGI_ADAPTER_FLAG(d.Flags as i32).0 & DXGI_ADAPTER_FLAG_SOFTWARE.0) != 0
        {
            continue;
        }
        let name = desc1
            .as_ref()
            .map(|d| utf16_trim(&d.Description))
            .unwrap_or_default();

        let mut output_index = 0u32;
        loop {
            let output: IDXGIOutput = match unsafe { adapter.EnumOutputs(output_index) } {
                Ok(o) => o,
                Err(_) => break,
            };
            output_index += 1;
            if let Ok(od) = unsafe { output.GetDesc() } {
                let r = od.DesktopCoordinates;
                if od.AttachedToDesktop.as_bool() && r.left == 0 && r.top == 0 {
                    return Some((adapter, output, name));
                }
            }
        }
    }
    None
}

/// Build a D3D11 device + immediate context bound to a specific adapter.
/// Driver type MUST be `UNKNOWN` when an explicit adapter is supplied
/// (passing HARDWARE is the canonical DXGI foot-gun → `E_INVALIDARG`).
/// BGRA support is required so the BGRA8 desktop texture maps cleanly.
///
/// # Safety
/// Calls `D3D11CreateDevice`; `adapter` must be a live `IDXGIAdapter1`.
pub(crate) unsafe fn create_device_on(
    adapter: &IDXGIAdapter1,
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let adapter_base: IDXGIAdapter = adapter.cast()?;
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    // Phase B — VIDEO_SUPPORT so the ID3D11VideoDevice/-Context casts for
    // the GPU scale-before-readback path succeed reliably; retry WITHOUT
    // the flag on failure (Basic Display Adapter / IddCx indirect displays
    // / stripped VMs can reject it, and capture must survive there — the
    // VP path then simply reports unavailable and the CPU resample runs).
    let attempt = |flags| {
        let mut dev: Option<ID3D11Device> = None;
        let mut ctx: Option<ID3D11DeviceContext> = None;
        let mut lvl = D3D_FEATURE_LEVEL_11_0;
        // SAFETY: out-params valid; adapter is live.
        unsafe {
            D3D11CreateDevice(
                &adapter_base,
                D3D_DRIVER_TYPE_UNKNOWN,
                HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut dev),
                Some(&mut lvl),
                Some(&mut ctx),
            )
        }
        .map(|_| (dev, ctx))
    };
    let (device, context) = match attempt(
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    ) {
        Ok(pair) => pair,
        Err(e) => {
            tracing::info!(
                error = %e,
                "DXGI-direct: device creation with VIDEO_SUPPORT failed — retrying without (GPU scale will be unavailable)"
            );
            attempt(D3D11_CREATE_DEVICE_BGRA_SUPPORT)?
        }
    };
    let device = device.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    let context = context.ok_or_else(|| windows::core::Error::from(E_FAIL))?;
    Ok((device, context))
}

/// Trim a fixed-size NUL-terminated UTF-16 buffer (adapter description) to
/// a `String`.
fn utf16_trim(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn map_dxgi_err_classifies_typed_hresults() {
        assert!(matches!(
            map_dxgi_err(windows::core::Error::from(DXGI_ERROR_WAIT_TIMEOUT)),
            BackendBail::Transient
        ));
        assert!(matches!(
            map_dxgi_err(windows::core::Error::from(DXGI_ERROR_ACCESS_LOST)),
            BackendBail::AccessLost
        ));
        assert!(matches!(
            map_dxgi_err(windows::core::Error::from(E_ACCESSDENIED)),
            BackendBail::DesktopMismatch
        ));
        assert!(matches!(
            map_dxgi_err(windows::core::Error::from(E_FAIL)),
            BackendBail::HardError(_)
        ));
    }

    /// #3272 — the seat is `E_INVALIDARG` from `DuplicateOutput` and nowhere
    /// else: from any other call it is a real bad argument, and a retry would
    /// only hide it. The HRESULT is the one measured in the field, 0x80070057.
    #[test]
    fn only_duplicate_output_reads_e_invalidarg_as_the_seat() {
        assert_eq!(E_INVALIDARG.0 as u32, 0x8007_0057);
        assert!(matches!(
            map_duplicate_output_err(windows::core::Error::from(E_INVALIDARG)),
            BackendBail::SeatBusy
        ));
        assert!(matches!(
            map_dxgi_err(windows::core::Error::from(E_INVALIDARG)),
            BackendBail::HardError(_)
        ));
        // Every other answer from that call keeps its meaning.
        assert!(matches!(
            map_duplicate_output_err(windows::core::Error::from(E_ACCESSDENIED)),
            BackendBail::DesktopMismatch
        ));
        assert!(matches!(
            map_duplicate_output_err(windows::core::Error::from(E_FAIL)),
            BackendBail::HardError(_)
        ));
    }

    #[test]
    fn utf16_trim_stops_at_nul() {
        let mut buf = [0u16; 8];
        for (i, c) in "GPU".encode_utf16().enumerate() {
            buf[i] = c;
        }
        assert_eq!(utf16_trim(&buf), "GPU");
    }

    #[test]
    fn primary_does_not_panic_under_test_runner() {
        // On a real Win11 desktop this binds to the primary-output
        // adapter; on headless CI it returns HardError at factory /
        // enumeration. Lock against panic, not a specific outcome.
        let _ = DxgiDirectBackend::primary();
    }

    /// FR-135 R17 PR 3 — the arm's name says where its frames are: the FP16
    /// convert first (it reads on the CPU), then landed on NVENC's adapter,
    /// then on the panel's GPU, then read on the CPU. B2's three names stand.
    #[test]
    fn the_arm_s_name_says_where_its_frames_are() {
        assert_eq!(arm_name(false, false, false), "dxgi-direct");
        assert_eq!(arm_name(false, true, false), "dxgi-direct-gpu");
        assert_eq!(arm_name(true, false, false), "dxgi-direct-fp16");
        assert_eq!(arm_name(true, true, true), "dxgi-direct-fp16");
        assert_eq!(arm_name(false, false, true), "dxgi-direct-cross");
        assert_eq!(arm_name(false, true, true), "dxgi-direct-cross");
    }

    /// One arm of [`a_waiting_acquire_and_a_readback_share_one_device`]: what a
    /// reader on another thread saw while `hold` ran over and over on its own.
    struct Arm {
        /// `ID3D11Multithread::Enter` + `Leave`, microseconds, sorted.
        lock_us: Vec<u64>,
        /// A whole `GpuFrame::cpu()`: the copy, the `Map` and the row copy.
        readback_us: Vec<u64>,
        /// Samples that began and ended inside one and the same `hold`: if the
        /// holder has the lock, this is zero, whatever the screen does.
        inside_one_hold: u32,
        holds: u32,
    }

    impl Arm {
        fn print(&self, name: &str) {
            let pct = |v: &[u64], p: usize| v[(v.len() - 1) * p / 100];
            println!(
                "#3272 {name}: samples={} inside_one_hold={} holds={} lock_us p50={} p99={} max={} readback_us p50={} p99={} max={}",
                self.lock_us.len(),
                self.inside_one_hold,
                self.holds,
                pct(&self.lock_us, 50),
                pct(&self.lock_us, 99),
                pct(&self.lock_us, 100),
                pct(&self.readback_us, 50),
                pct(&self.readback_us, 99),
                pct(&self.readback_us, 100),
            );
        }
    }

    /// #3272 AC1 — does a thread waiting in `AcquireNextFrame` hold the device's
    /// multithread lock? A zero-copy frame is read back on another thread of
    /// this device (`gpu_frame::TexturePool::new`), so if the wait holds it,
    /// every readback stalls for as long as the screen is still, and a capture
    /// that waits cannot hand a GPU frame to anyone (`frame`).
    ///
    /// Three arms on one device, read by the same sampler: nothing else on the
    /// device; a control that holds the lock itself for 300 ms, which the
    /// sampler has to see, or it could not see the third; and a thread in
    /// `AcquireNextFrame(1000)`. Prints, decides nothing: a person reads it.
    ///
    /// `cargo test -p roomlerd --lib --features mf-encoder,scrap-capture,system-context -- --ignored a_waiting_acquire --nocapture --test-threads=1`
    #[test]
    #[ignore = "needs a real desktop, and a person reads the result"]
    fn a_waiting_acquire_and_a_readback_share_one_device() {
        use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
        use std::time::{Duration, Instant};
        use windows::Win32::Graphics::Direct3D11::ID3D11Multithread;
        use windows_sys::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
        };

        // SAFETY: this process's own error mode. A fault in a driver under this
        // test must end the test, not put a dialog on someone's desktop.
        unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };

        let backend = DxgiDirectBackend::primary()
            .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
        let device = backend.device.clone();
        let (w, h) = backend.dimensions();
        // The pool turns the protection on, as it does in a session.
        let pool = TexturePool::new(&device).expect("a multithread-protected device");
        // SAFETY: plain COM calls on a live device.
        let multithread: ID3D11Multithread = unsafe {
            device
                .GetImmediateContext()
                .unwrap()
                .cast::<ID3D11Multithread>()
                .unwrap()
        };

        let inside = AtomicBool::new(false);
        let seq = AtomicU32::new(0);
        let stop = AtomicBool::new(false);

        let sample = |for_how_long: Duration, hold: Option<&(dyn Fn() + Sync)>| -> Arm {
            stop.store(false, Ordering::SeqCst);
            inside.store(false, Ordering::SeqCst);
            let holds_at_start = seq.load(Ordering::SeqCst);
            std::thread::scope(|s| {
                if let Some(hold) = hold {
                    s.spawn(|| {
                        while !stop.load(Ordering::SeqCst) {
                            seq.fetch_add(1, Ordering::SeqCst);
                            inside.store(true, Ordering::SeqCst);
                            hold();
                            inside.store(false, Ordering::SeqCst);
                        }
                    });
                }
                let (mut lock_us, mut readback_us) = (Vec::new(), Vec::new());
                let mut inside_one_hold = 0;
                let started = Instant::now();
                while started.elapsed() < for_how_long {
                    let before = (seq.load(Ordering::SeqCst), inside.load(Ordering::SeqCst));
                    let t = Instant::now();
                    // SAFETY: Enter and Leave pair on a live device's context.
                    unsafe {
                        multithread.Enter();
                        multithread.Leave();
                    }
                    lock_us.push(t.elapsed().as_micros() as u64);
                    let t = Instant::now();
                    let frame = pool.frame(pool.take(w, h).unwrap(), w, h);
                    std::hint::black_box(frame.cpu().len());
                    readback_us.push(t.elapsed().as_micros() as u64);
                    let after = (seq.load(Ordering::SeqCst), inside.load(Ordering::SeqCst));
                    if before.1 && after.1 && before.0 == after.0 {
                        inside_one_hold += 1;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                stop.store(true, Ordering::SeqCst);
                lock_us.sort_unstable();
                readback_us.sort_unstable();
                Arm {
                    lock_us,
                    readback_us,
                    inside_one_hold,
                    holds: seq.load(Ordering::SeqCst) - holds_at_start,
                }
            })
        };

        sample(Duration::from_secs(3), None).print("alone");

        let hold_the_lock = || {
            // SAFETY: as above; the sleep is the point.
            unsafe {
                multithread.Enter();
                std::thread::sleep(Duration::from_millis(300));
                multithread.Leave();
            }
        };
        sample(Duration::from_secs(5), Some(&hold_the_lock)).print("control, the lock held 300 ms");

        let (frames, timeouts, others) = (AtomicU32::new(0), AtomicU32::new(0), AtomicU32::new(0));
        let duplication = backend.duplication.clone();
        let acquire = || {
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            // SAFETY: valid out-params on a live duplication, which only this
            // thread acquires from; a frame it got goes straight back.
            match unsafe { duplication.AcquireNextFrame(1000, &mut info, &mut resource) } {
                Ok(()) => {
                    frames.fetch_add(1, Ordering::SeqCst);
                    drop(resource);
                    // SAFETY: pairs with the acquire that just succeeded.
                    let _ = unsafe { duplication.ReleaseFrame() };
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    timeouts.fetch_add(1, Ordering::SeqCst);
                }
                Err(e) => {
                    others.fetch_add(1, Ordering::SeqCst);
                    println!("#3272 acquire: {e}");
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        };
        sample(Duration::from_secs(15), Some(&acquire)).print("in AcquireNextFrame(1000)");
        println!(
            "#3272 the acquires: frames={} timeouts={} other={} adapter dims {w}x{h} kind={}",
            frames.load(Ordering::SeqCst),
            timeouts.load(Ordering::SeqCst),
            others.load(Ordering::SeqCst),
            backend.kind(),
        );
    }

    // FR-135 R17 PR 2 — `copy_readback` on a real desktop. Each needs the
    // console unlocked and holds one duplication, so they run one at a time:
    //
    // `cargo test -p roomlerd --lib --features full-hw,system-context -- --ignored copy_readback_on_a_desktop --test-threads=1`

    use crate::system_context::copy_readback::{self, Seams};
    use crate::system_context::d3d12::{Refusal, Step};

    /// A driver's fault under these tests ends the test, with no dialog on the
    /// desktop.
    fn quiet_faults() {
        use windows_sys::Win32::System::Diagnostics::Debug::{
            SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode,
        };
        // SAFETY: this process's own error mode.
        unsafe { SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX) };
    }

    /// The primary output's backend with `copy_readback` on, its verdict's read
    /// replaced by `proof` (these tests ask about the bytes and the gate, not
    /// about the file), and its D3D12 objects made by `build`.
    fn with_copy(
        proof: fn(i64) -> Result<(), String>,
        build: fn(&ID3D11Device) -> Result<copy_readback::Path, Refusal>,
    ) -> DxgiDirectBackend {
        let mut backend = DxgiDirectBackend::primary()
            .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
        let seams = Seams {
            proof,
            stored: || 0,
            build,
        };
        backend.copy = CopyReadback::with_seams(true, None, seams);
        let device = backend.device.clone();
        backend.copy.at_open(&device);
        backend
    }

    /// The first frame of `backend`'s duplication, which carries the desktop as
    /// it is, through `frame()`. A new backend each time: a process duplicates
    /// an output once, so a second duplication beside a live one is refused
    /// (`DuplicateOutput`'s `E_INVALIDARG`), and `reset` makes one before it
    /// lets the old one go.
    fn first_frame(backend: &mut DxgiDirectBackend, cap: Option<(u32, u32)>) -> DxgiFrame {
        for _ in 0..30 {
            match backend.frame(cap, 100) {
                Ok(f) => return f,
                Err(BackendBail::Transient) => continue,
                Err(e) => panic!("no frame: {e:?}"),
            }
        }
        panic!("no frame in 3 s");
    }

    fn bytes(data: &FrameData) -> &[u8] {
        match data {
            FrameData::Cpu(bytes) => bytes,
            FrameData::Gpu(gpu) => gpu.cpu(),
            FrameData::Pooled(pooled) => pooled.bytes(),
        }
    }

    /// Red first, "the bytes equal D3D11's": one real duplicated frame, read by
    /// the COPY queue through the arm's own code and by `Map` while the same
    /// frame is held, byte for byte, the rows landing on a pooled buffer that an
    /// earlier frame filled with 0xA5. Then a new backend's first frame through
    /// `frame()` comes out of the pool, timed, its D3D12 objects made for it.
    #[test]
    #[ignore = "needs a desktop to duplicate and D3D12 on its adapter: neo16, console unlocked"]
    fn copy_readback_on_a_desktop_reads_the_bytes_map_reads() {
        quiet_faults();
        let mut backend = with_copy(|_| Ok(()), copy_readback::Path::build);
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: valid out-params on a live duplication; released below.
        unsafe {
            backend
                .duplication
                .AcquireNextFrame(1000, &mut info, &mut resource)
        }
        .expect("the first frame of a new duplication");
        let resource = resource.expect("a frame's surface");
        let src: ID3D11Texture2D = resource.cast().expect("a texture");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture + out-param.
        unsafe { src.GetDesc(&mut desc) };
        let (w, h) = (desc.Width, desc.Height);
        let device = backend.device.clone();
        let bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
        let copied = backend.copy.read(&device, &src, w, h, bgra);
        // `Map` of the same held frame, through today's code: the switch off
        // for this one read.
        let on = std::mem::take(&mut backend.copy);
        let mapped = backend.read_acquired(Some(resource.clone()), false);
        backend.copy = on;
        // SAFETY: pairs with the acquire above.
        unsafe { backend.duplication.ReleaseFrame() }.expect("ReleaseFrame");
        assert!(bgra, "a BGRA8 desktop: an FP16 one (ACM, HDR) keeps Map");
        assert_eq!(copied, Outcome::Copied);
        let Ok(Held::Read(mapped)) = mapped else {
            panic!("Map read nothing");
        };
        assert!(matches!(mapped.data, FrameData::Cpu(_)));
        // A buffer an earlier frame left, every byte 0xA5: the rows land on it,
        // so a byte the copy does not write shows against `Map`'s, whatever
        // the desktop holds there.
        backend.copy.prime_pool((w * h * 4) as usize, 0xA5);
        let rows = backend.copy.rows_out(w, h).expect("the copied rows");
        assert!(matches!(rows, FrameData::Pooled(_)));
        let (a, b) = (bytes(&rows), bytes(&mapped.data));
        assert_eq!(a.len(), (w * h * 4) as usize);
        assert_eq!(a.len(), b.len());
        let first = a.iter().zip(b).position(|(x, y)| x != y);
        assert_eq!(
            first, None,
            "{w}x{h}: the COPY queue's bytes differ from Map's"
        );
        drop(rows);
        drop(backend);
        let mut backend = with_copy(|_| Ok(()), copy_readback::Path::build);
        assert!(!backend.copy.has_path(), "nothing made at the open");
        let f = first_frame(&mut backend, None);
        assert!(backend.copy.has_path(), "made at the first frame");
        assert!(
            matches!(f.data, FrameData::Pooled(_)),
            "a copied frame is pooled"
        );
        assert_eq!((f.width, f.height, f.stride), (w, h, w * 4));
        assert!(f.readback_us.is_some());
        println!(
            "FR-135 R17 PR 2: {w}x{h} equal to Map; frame() readback_us={:?} kind={}",
            f.readback_us,
            backend.kind()
        );
    }

    /// Red first, "off is `Map` exactly": with the switch off, and with it on
    /// and no proof, a native frame is `Map`'s, in its own buffer, and nothing
    /// of D3D12 is made.
    #[test]
    #[ignore = "needs a desktop to duplicate: neo16, console unlocked"]
    fn copy_readback_on_a_desktop_off_or_unproven_reads_by_map() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        static BUILT: AtomicUsize = AtomicUsize::new(0);
        fn counting(_: &ID3D11Device) -> Result<copy_readback::Path, Refusal> {
            BUILT.fetch_add(1, Ordering::SeqCst);
            Err(Refusal::new(Step::PanelDevice, "counted"))
        }
        quiet_faults();
        let mut off = DxgiDirectBackend::primary()
            .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
        let f = first_frame(&mut off, None);
        assert!(matches!(f.data, FrameData::Cpu(_)), "off: Map's buffer");
        assert!(!off.copy.on() && !off.copy.has_path());
        drop(off);
        let mut unproven = with_copy(|_| Err("no_verdict".into()), counting);
        let f = first_frame(&mut unproven, None);
        assert!(
            matches!(f.data, FrameData::Cpu(_)),
            "unproven: Map's buffer"
        );
        assert_eq!(BUILT.load(Ordering::SeqCst), 0, "nothing made");
        assert!(!unproven.copy.has_path());
    }

    /// Red first, "a scaled box keeps D3D11": a frame the VideoProcessor
    /// scales is read by its own staging texture, with the switch on and
    /// proven, and nothing of D3D12 is made.
    #[test]
    #[ignore = "needs a desktop to duplicate and a VideoProcessor: neo16, console unlocked"]
    fn copy_readback_on_a_desktop_leaves_a_scaled_box_to_d3d11() {
        quiet_faults();
        let mut backend = with_copy(|_| Ok(()), copy_readback::Path::build);
        let (w, h) = backend.dimensions();
        let cap = Some(((w / 2) & !1, (h / 2) & !1));
        let f = first_frame(&mut backend, cap);
        assert_eq!(f.source, Some((w, h)), "the VideoProcessor scaled it");
        assert!(matches!(f.data, FrameData::Cpu(_)));
        assert!(!backend.copy.has_path());
    }

    // FR-135 R17 PR 3 — `cross_adapter` on a real desktop, one duplication at
    // a time:
    //
    // `cargo test -p roomlerd --lib --features full-hw,system-context,ffmpeg-encoder -- --ignored cross_adapter_on_a_desktop --test-threads=1`

    /// T1 (FR-135 R17 PR 3), the hardware half, red first: `zero_copy` on, a
    /// class host (a stand-in class, so any desktop is one) and no verdict
    /// (a stand-in proof): twenty first frames through `frame()`, each with
    /// the GPU-frame wait (`wait_ms` 0), each from a new backend sharing one
    /// home, and not one is a GPU frame on the panel's adapter. The arm says
    /// `dxgi-direct`, and nothing of the route is made. Red on B2: its first
    /// frame is a GPU frame.
    #[test]
    #[ignore = "needs a desktop to duplicate: neo16, console unlocked"]
    fn cross_adapter_on_a_desktop_a_claimed_session_hands_out_no_panel_gpu_frame() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use tunnel_core::env::test_env::{Saved, set};
        quiet_faults();
        let _knobs = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _switch = Saved::cleared("ZERO_COPY");
        // SAFETY: serialised by DENY_ENV_LOCK; the guard restores it.
        unsafe { set("ZERO_COPY", "1") };
        let seams = cross_adapter::Seams {
            proof: |_| Err("no_verdict".into()),
            stored: || 0,
            class: |panel| Ok(Some(panel.wrapping_add(1))),
        };
        let home: Shared = Rc::new(RefCell::new(cross_adapter::Home::new(
            None,
            seams,
            cross_adapter::Live::default(),
        )));
        let open = crate::capture::pace::Open {
            paced: true,
            cross_adapter: true,
            ..crate::capture::pace::Open::default()
        };
        for n in 0..20 {
            let mut backend = DxgiDirectBackend::primary_with(open, Some(home.clone()))
                .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
            assert!(backend.zero_copy, "ZERO_COPY=1: GPU frames at the open");
            assert!(backend.claimed, "the stand-in class: claimed");
            let f = first_gpu_wait_frame(&mut backend);
            assert!(
                !matches!(f.data, FrameData::Gpu(_)),
                "frame {n}: a GPU frame on the panel's adapter"
            );
            assert_eq!(backend.kind(), "dxgi-direct", "frame {n}");
            assert!(backend.gpu_pool.is_none(), "frame {n}: no panel GPU pool");
        }
        let home = home.borrow();
        assert!(home.claimed() && !home.lands());
        println!(
            "FR-135 R17 PR 3, T1 hw: 20 first frames, none on the panel's GPU, kind dxgi-direct"
        );
    }

    /// The first NVIDIA adapter beside the panel's (`panel`), by LUID: a class
    /// seam's stand-in that needs no proven cell.
    fn nvidia_beside(panel: i64) -> Option<i64> {
        let adapters = crate::system_context::gpu_cross::adapters().ok()?;
        adapters
            .seen
            .iter()
            .find(|s| {
                s.vendor == crate::encode::gpu_cross::NVIDIA && !s.software && s.luid != panel
            })
            .map(|s| s.luid)
    }

    /// The route's key's digest in these tests: what the landing device is
    /// marked with.
    fn test_digest() -> String {
        crate::encode::gpu_cross::key_digest(&crate::encode::gpu_cross::tests::key())
    }

    /// The live route on a real duplicated frame, on the real pair: one held
    /// frame crossed to NVENC's adapter by the session's home and read by
    /// `Map` while the same frame is held, byte for byte; then new backends'
    /// first frames through `frame()`: landed, on NVENC's device, marked, the
    /// arm named `dxgi-direct-cross`, natively and in a smaller box. Stand-in
    /// seams: a proof, and a class that needs no proven cell.
    #[test]
    #[ignore = "needs a desktop to duplicate and an NVIDIA adapter beside the panel's: neo16, console unlocked"]
    fn cross_adapter_on_a_desktop_lands_the_bytes_map_reads() {
        use std::cell::RefCell;
        use std::rc::Rc;
        use tunnel_core::env::test_env::{Saved, set};
        quiet_faults();
        let _knobs = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _switch = Saved::cleared("ZERO_COPY");
        // SAFETY: serialised by DENY_ENV_LOCK; the guard restores it.
        unsafe { set("ZERO_COPY", "1") };
        let seams = cross_adapter::Seams {
            proof: |_| Ok(test_digest()),
            stored: || 0,
            class: |panel| Ok(nvidia_beside(panel)),
        };
        let home: Shared = Rc::new(RefCell::new(cross_adapter::Home::new(
            None,
            seams,
            cross_adapter::Live::default(),
        )));
        let open = crate::capture::pace::Open {
            paced: true,
            cross_adapter: true,
            ..crate::capture::pace::Open::default()
        };
        let mut backend = DxgiDirectBackend::primary_with(open, Some(home.clone()))
            .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
        assert!(backend.claimed, "an NVIDIA adapter beside the panel's");
        let nvidia = nvidia_beside(super::super::copy_readback::luid_of(&backend.device).unwrap())
            .expect("the NVIDIA adapter");
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        // SAFETY: valid out-params on a live duplication; released below.
        unsafe {
            backend
                .duplication
                .AcquireNextFrame(1000, &mut info, &mut resource)
        }
        .expect("the first frame of a new duplication");
        let resource = resource.expect("a frame's surface");
        let src: ID3D11Texture2D = resource.cast().expect("a texture");
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture + out-param.
        unsafe { src.GetDesc(&mut desc) };
        let (w, h) = (desc.Width, desc.Height);
        let device = backend.device.clone();
        let bgra = desc.Format == DXGI_FORMAT_B8G8R8A8_UNORM;
        let started = std::time::Instant::now();
        let crossing = home.borrow_mut().cross(&device, &src, (w, h), bgra, "map");
        let crossed_us = started.elapsed().as_micros();
        // `Map` of the same held frame, through today's code: the claim off
        // for this one read.
        backend.claimed = false;
        let mapped = backend.read_acquired(Some(resource.clone()), false);
        backend.claimed = true;
        // SAFETY: pairs with the acquire above.
        unsafe { backend.duplication.ReleaseFrame() }.expect("ReleaseFrame");
        assert!(
            bgra,
            "a BGRA8 desktop: an FP16 one (ACM, HDR) keeps the CPU"
        );
        assert_eq!(crossing, Crossing::Crossed);
        let started = std::time::Instant::now();
        let landed = home.borrow_mut().land(None, "map").expect("landed");
        let landed_us = started.elapsed().as_micros();
        let Ok(Held::Read(mapped)) = mapped else {
            panic!("Map read nothing");
        };
        assert_eq!((landed.dims, landed.source), ((w, h), None));
        let on = landed.frame.device();
        assert_eq!(super::super::copy_readback::luid_of(on), Ok(nvidia));
        assert_eq!(gpu_frame::landed_mark(on), Some(test_digest()));
        let (a, b) = (landed.frame.cpu(), bytes(&mapped.data));
        assert_eq!(a.len(), (w * h * 4) as usize);
        assert_eq!(a.len(), b.len());
        let first = a.iter().zip(b).position(|(x, y)| x != y);
        assert_eq!(first, None, "{w}x{h}: the landed bytes differ from Map's");
        drop(landed);
        drop(backend);
        // A new backend's first frame through `frame()`: landed.
        let mut backend = DxgiDirectBackend::primary_with(open, Some(home.clone()))
            .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
        let f = first_gpu_wait_frame(&mut backend);
        let FrameData::Gpu(gpu) = &f.data else {
            panic!("a landed frame is a GPU frame");
        };
        assert_eq!(
            super::super::copy_readback::luid_of(gpu.device()),
            Ok(nvidia)
        );
        assert_eq!((f.width, f.height, f.source), (w, h, None));
        assert!(f.readback_us.is_none());
        assert_eq!(backend.kind(), "dxgi-direct-cross");
        drop(f);
        drop(backend);
        // ... and in a smaller box, scaled on NVENC's adapter.
        let mut backend = DxgiDirectBackend::primary_with(open, Some(home.clone()))
            .unwrap_or_else(|e| panic!("no duplication on this desktop: {e:?}"));
        let cap = ((w / 2) & !1, (h / 2) & !1);
        let f = first_gpu_wait_frame_in(&mut backend, Some(cap));
        let FrameData::Gpu(gpu) = &f.data else {
            panic!("a landed frame in a box is a GPU frame");
        };
        assert_eq!(
            super::super::copy_readback::luid_of(gpu.device()),
            Ok(nvidia)
        );
        assert_eq!((f.width, f.height, f.source), (cap.0, cap.1, Some((w, h))));
        assert!(home.borrow().lands());
        println!(
            "FR-135 R17 PR 3, a desktop: {w}x{h} landed equal to Map; crossed in {crossed_us} us (the halves made at it), landed in {landed_us} us; frame() landed natively and in a {}x{} box; kind dxgi-direct-cross",
            cap.0, cap.1
        );
    }

    /// The first frame of `backend`'s duplication through `frame()` with the
    /// GPU-frame wait (`wait_ms` 0), as an unwaiting pump asks it.
    fn first_gpu_wait_frame(backend: &mut DxgiDirectBackend) -> DxgiFrame {
        first_gpu_wait_frame_in(backend, None)
    }

    /// [`first_gpu_wait_frame`], in the box `cap`.
    fn first_gpu_wait_frame_in(
        backend: &mut DxgiDirectBackend,
        cap: Option<(u32, u32)>,
    ) -> DxgiFrame {
        for _ in 0..300 {
            match backend.frame(cap, 0) {
                Ok(f) => return f,
                Err(BackendBail::Transient) => {
                    std::thread::sleep(std::time::Duration::from_millis(10))
                }
                Err(e) => panic!("no frame: {e:?}"),
            }
        }
        panic!("no frame in 3 s");
    }
}
