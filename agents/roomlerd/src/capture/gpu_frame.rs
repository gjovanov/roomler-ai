// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD

//! FR-118 P2 — a captured frame that stays on the GPU: a BGRA texture on the
//! capture's own D3D11 device.
//!
//! A consumer that takes a GPU surface (the encoder, from P2-2) uses the
//! texture as it is. Every other consumer reads the pixels through
//! [`GpuFrame::cpu`], which copies them into CPU memory on the first call and
//! keeps them, so a frame is read back at most once however many consumers ask.
//!
//! ## Where the textures come from
//!
//! A capture backend copies each frame out of its capture surface (which it must
//! give back to the OS before the next frame) into a texture from a
//! [`TexturePool`]. The texture goes back to the pool when the last clone of
//! the frame is dropped, so a pool holds about as many textures as frames are
//! in flight: one being encoded, the pump's keepalive copy, and one being
//! captured.
//!
//! ## Threads
//!
//! A frame is read back on whichever thread asks, while the capture thread keeps
//! using the same device. The D3D11 immediate context is not thread-safe on its
//! own, so [`TexturePool::new`] turns the device's multithread protection on,
//! the same switch FFmpeg's D3D11VA device context turns on, and refuses a
//! device where it cannot.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use anyhow::{Result, anyhow};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, ID3D11Device,
    ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE, IDXGIAdapter1, IDXGIFactory1,
};
use windows::core::Interface;

/// How many free textures a pool keeps. More than the frames a session holds
/// in flight; a texture beyond it is released rather than kept.
const POOL_KEEP: usize = 6;

/// FR-118 P3 — the backends in the order every codec's cascade opens them
/// (`encode::ffmpeg::encoder`'s `*_ENCODER_NAMES`): each encoder's suffix, and
/// the PCI vendor of the adapters it takes frames on.
const BACKEND_ORDER: [(&str, u32); 3] = [("_nvenc", 0x10de), ("_qsv", 0x8086), ("_amf", 0x1002)];

/// FR-135 R17 PR 3 — the PCI vendor of the adapters `name`'s GPU input takes
/// frames on, by its backend's suffix in [`BACKEND_ORDER`]. `None` for a cell
/// with no GPU form there.
#[cfg_attr(
    not(all(
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn cell_vendor(name: &str) -> Option<u32> {
    BACKEND_ORDER
        .iter()
        .find(|(suffix, _)| name.ends_with(suffix))
        .map(|(_, vendor)| *vendor)
}

/// The first backend in [`BACKEND_ORDER`] that has a cell in `names`.
fn preferred_backend(names: &[String]) -> Option<(&'static str, u32)> {
    BACKEND_ORDER
        .iter()
        .find(|(suffix, _)| names.iter().any(|n| n.ends_with(suffix)))
        .copied()
}

/// FR-118 P3 — the PCI vendor whose adapter a capture device belongs on: the
/// vendor of the first proven GPU-input cell in the backend order every codec's
/// cascade opens in (NVENC, then QSV, then AMF; `encode::ffmpeg::encoder`'s
/// `*_ENCODER_NAMES`). `None` when no GPU-input cell is proven: the capture
/// keeps the default adapter, as before.
///
/// Open decision 1, measured on a hybrid laptop (FR-118 §9.4): WGC with its
/// device on the encoder's adapter lets the OS copy each frame across from the
/// panel's adapter for 0.3–0.6 ms, and the frame is then where the encoder
/// takes it. One vendor for every codec is a simplification: a host whose
/// NVENC lacks a codec that its QSV has opens that codec on QSV, on the other
/// adapter, and those sessions read `adapter_mismatch` and stay on CPU frames.
pub fn preferred_vendor(names: &[String]) -> Option<u32> {
    preferred_backend(names).map(|(_, vendor)| vendor)
}

/// FR-132 P2 — the cells of [`preferred_vendor`]'s backend in `names`: the
/// encoders that take frames on the adapter [`capture_adapter`] puts the
/// capture's device on. With the switch unset a Windows capture delivers GPU
/// frames when one of them is on the default list ([`gpu_frames_at_open`]).
/// Any of them, not only the first: the capture opens before the session's
/// codec is known.
pub fn preferred_cells(names: &[String]) -> Vec<String> {
    match preferred_backend(names) {
        Some((suffix, _)) => names
            .iter()
            .filter(|n| n.ends_with(suffix))
            .cloned()
            .collect(),
        None => Vec::new(),
    }
}

/// FR-132 P2 — whether a Windows capture opening now delivers GPU frames
/// (`capture::zero_copy_capture`): `zero_copy` on, or unset with one of the
/// proven [`preferred_cells`] on the default list. WGC and the SystemContext
/// DXGI arm both read it, once, when they open.
pub fn gpu_frames_at_open() -> bool {
    super::zero_copy_capture(&preferred_cells(&super::gpu_input_cells()))
}

/// FR-118 P3 — the adapter of [`preferred_vendor`], with its name: the first
/// hardware adapter of that vendor `EnumAdapters1` lists. `None` before the
/// probe installed its cells, when no cell is proven, or when no adapter of
/// that vendor is present.
pub fn capture_adapter() -> Option<(IDXGIAdapter1, String)> {
    let vendor = preferred_vendor(&super::gpu_input_cells())?;
    adapter_of_vendor(vendor)
}

/// FR-118 P3 — a D3D11 device (BGRA support) on the first hardware adapter of
/// `vendor`, for the capability probe's GPU-input opens: NVENC's forms are
/// proven on an NVIDIA device, the device a capture would hand them frames on.
pub fn device_on_vendor(vendor: u32) -> Option<ID3D11Device> {
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{
        D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
    };
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    };
    use windows::Win32::Graphics::Dxgi::IDXGIAdapter;
    let (adapter, _) = adapter_of_vendor(vendor)?;
    let base: IDXGIAdapter = adapter.cast().ok()?;
    let mut device: Option<ID3D11Device> = None;
    // SAFETY: an explicit adapter with driver type UNKNOWN, as the API requires;
    // valid out-params.
    unsafe {
        D3D11CreateDevice(
            &base,
            D3D_DRIVER_TYPE_UNKNOWN,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            // The levels WGC's own device asks for, so the probe proves the
            // form on the device a session would hand it frames on.
            Some(&[D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0]),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            None,
        )
        .ok()?;
    }
    device
}

/// The first hardware adapter of `vendor` that `EnumAdapters1` lists, with its
/// name.
fn adapter_of_vendor(vendor: u32) -> Option<(IDXGIAdapter1, String)> {
    // SAFETY: plain DXGI factory and adapter enumeration; every out-value is
    // owned by the returned interfaces.
    unsafe {
        let factory: IDXGIFactory1 = CreateDXGIFactory1().ok()?;
        let mut index = 0;
        while let Ok(adapter) = factory.EnumAdapters1(index) {
            index += 1;
            let Ok(desc) = adapter.GetDesc1() else {
                continue;
            };
            let software = desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0;
            if desc.VendorId != vendor || software {
                continue;
            }
            let len = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            return Some((adapter, String::from_utf16_lossy(&desc.Description[..len])));
        }
    }
    None
}

/// FR-135 R17 PR 3 — the landed mark's key in a D3D11 device's private data: a
/// GUID of our own.
const LANDED_MARK: windows::core::GUID =
    windows::core::GUID::from_u128(0x6c0f_5e1a_2b7d_4c39_9a84_e3d2_17b5_c860);

/// Whether this process has marked a device ([`mark_landed`]). Until then
/// [`landed_mark`] reads nothing, so a process whose sessions never landed a
/// frame makes no call it did not make before.
static LANDED_ANY: AtomicBool = AtomicBool::new(false);

/// FR-135 R17 PR 3 — mark `device` as the one the cross-adapter route lands its
/// frames on, with `digest`: the hex digest of the key its route was proven
/// under (`encode::gpu_cross::key_digest`). The mark lives and dies with the
/// device. An encoder opening its GPU input on a marked device also needs its
/// cell's `cross_adapter` verdict under that key (`gpu_input::plan`).
#[cfg_attr(
    not(all(
        feature = "system-context",
        feature = "mf-encoder",
        feature = "scrap-capture"
    )),
    allow(dead_code)
)]
pub(crate) fn mark_landed(device: &ID3D11Device, digest: &str) -> Result<()> {
    LANDED_ANY.store(true, Ordering::Release);
    let size = u32::try_from(digest.len()).map_err(|_| anyhow!("a digest too long"))?;
    // SAFETY: `size` bytes at `digest`, which D3D11 copies before it returns.
    unsafe { device.SetPrivateData(&LANDED_MARK, size, Some(digest.as_ptr().cast())) }
        .map_err(|e| anyhow!("SetPrivateData: {e}"))
}

/// FR-135 R17 PR 3 — the digest a landed device carries ([`mark_landed`]), or
/// `None`: an unmarked device, or a process that never marked one, which reads
/// no private data at all.
#[cfg_attr(not(feature = "ffmpeg-encoder"), allow(dead_code))]
pub(crate) fn landed_mark(device: &ID3D11Device) -> Option<String> {
    landed_mark_with(&LANDED_ANY, device)
}

fn landed_mark_with(any: &AtomicBool, device: &ID3D11Device) -> Option<String> {
    if !any.load(Ordering::Acquire) {
        return None;
    }
    let mut size = 0u32;
    // SAFETY: a size query: no buffer, a valid out-param. An unmarked device
    // answers DXGI_ERROR_NOT_FOUND.
    unsafe { device.GetPrivateData(&LANDED_MARK, &mut size, None) }.ok()?;
    if size == 0 || size > 256 {
        return None;
    }
    let mut bytes = vec![0u8; size as usize];
    // SAFETY: a buffer of `size` bytes, which the call fills at most.
    unsafe { device.GetPrivateData(&LANDED_MARK, &mut size, Some(bytes.as_mut_ptr().cast())) }
        .ok()?;
    bytes.truncate(size as usize);
    String::from_utf8(bytes).ok()
}

/// A BGRA frame on a D3D11 device. Cheap to clone: the clones share the
/// texture and the one readback.
#[derive(Clone)]
pub struct GpuFrame(Arc<Inner>);

struct Inner {
    texture: ID3D11Texture2D,
    device: ID3D11Device,
    width: u32,
    height: u32,
    cpu: OnceLock<Vec<u8>>,
    pool: Option<Arc<Mutex<Shared>>>,
}

impl Drop for Inner {
    fn drop(&mut self) {
        if let Some(pool) = &self.pool {
            let mut shared = pool.lock().unwrap_or_else(|e| e.into_inner());
            if shared.dims == (self.width, self.height) && shared.free.len() < POOL_KEEP {
                shared.free.push(self.texture.clone());
            }
        }
    }
}

impl GpuFrame {
    /// The texture: BGRA8, `DEFAULT` usage, bound as a render target.
    pub fn texture(&self) -> &ID3D11Texture2D {
        &self.0.texture
    }

    /// The device the texture lives on. A consumer that keeps GPU state for
    /// one device (an encoder's frame pool) compares it, because a capture
    /// backend rebuilds its device after a desktop switch.
    pub fn device(&self) -> &ID3D11Device {
        &self.0.device
    }

    pub fn dims(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }

    /// The pixels in CPU memory: BGRA, tightly packed (`width × 4` bytes a
    /// row), read back on the first call and kept.
    ///
    /// A readback that fails (the device was removed under a driver reset)
    /// yields a black frame of the right size, never a short buffer: every
    /// consumer trusts the frame's dims, and one that indexed past the end of
    /// a short buffer would panic in the media pump.
    pub fn cpu(&self) -> &[u8] {
        self.0.cpu.get_or_init(|| {
            let staging = self.0.pool.as_ref().map(Arc::clone);
            match read_bgra(
                &self.0.device,
                &self.0.texture,
                self.0.width,
                self.0.height,
                staging.as_deref(),
            ) {
                Ok(bytes) => bytes,
                Err(e) => {
                    static WARNED: AtomicBool = AtomicBool::new(false);
                    if !WARNED.swap(true, Ordering::Relaxed) {
                        tracing::warn!(error = %e, "FR-118: a GPU frame's readback failed — delivering a black frame");
                    }
                    vec![0u8; self.0.width as usize * 4 * self.0.height as usize]
                }
            }
        })
    }
}

/// What a pool shares with the frames it lent out.
struct Shared {
    /// The dims of the textures in `free`. A frame of other dims (the encode
    /// box moved) is not kept when it comes back.
    dims: (u32, u32),
    free: Vec<ID3D11Texture2D>,
    /// The CPU-readable copy target for [`GpuFrame::cpu`], at `staging_dims`.
    /// Held under the lock for the whole copy, `Map` and row copy, so two
    /// readbacks never share it at once.
    staging: Option<ID3D11Texture2D>,
    staging_dims: (u32, u32),
}

/// FR-135 R17 PR 3 — how a pool makes a texture, when it is not the plain
/// render target of [`create_texture`]: the cross-adapter route's landing pool
/// makes each texture shareable and opens it in D3D12 as it makes it
/// (`system_context::d3d12::landing_maker`), so a take opens nothing.
pub(crate) type Maker =
    Arc<dyn Fn(&ID3D11Device, u32, u32) -> Result<ID3D11Texture2D> + Send + Sync>;

/// The textures one capture backend copies its frames into, on its device.
pub struct TexturePool {
    device: ID3D11Device,
    shared: Arc<Mutex<Shared>>,
    /// `None`: [`create_texture`].
    maker: Option<Maker>,
}

impl TexturePool {
    /// A pool on `device`, whose multithread protection this turns on: the
    /// frames are read back on other threads while the capture thread keeps
    /// using the device's immediate context. A device that will not take it
    /// gets no pool, and its backend stays on CPU frames.
    pub fn new(device: &ID3D11Device) -> Result<Self> {
        // SAFETY: plain COM calls on a live device; the immediate context is a
        // new reference, and the cast is a QueryInterface.
        unsafe {
            let context = device
                .GetImmediateContext()
                .map_err(|e| anyhow!("GetImmediateContext: {e}"))?;
            let multithread: ID3D11Multithread = context
                .cast()
                .map_err(|e| anyhow!("ID3D11Multithread is not available: {e}"))?;
            let _ = multithread.SetMultithreadProtected(true);
            if !multithread.GetMultithreadProtected().as_bool() {
                return Err(anyhow!("the device refused multithread protection"));
            }
        }
        Ok(Self {
            device: device.clone(),
            shared: Arc::new(Mutex::new(Shared {
                dims: (0, 0),
                free: Vec::new(),
                staging: None,
                staging_dims: (0, 0),
            })),
            maker: None,
        })
    }

    /// FR-135 R17 PR 3 — [`Self::new`], whose new textures `maker` makes.
    #[cfg_attr(
        not(all(
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture"
        )),
        allow(dead_code)
    )]
    pub(crate) fn with_maker(device: &ID3D11Device, maker: Maker) -> Result<Self> {
        Ok(Self {
            maker: Some(maker),
            ..Self::new(device)?
        })
    }

    pub fn device(&self) -> &ID3D11Device {
        &self.device
    }

    /// A `width × height` BGRA texture to copy a frame into: a free one of
    /// those dims, or a new one.
    pub fn take(&self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        {
            let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            if shared.dims != (width, height) {
                shared.dims = (width, height);
                shared.free.clear();
            }
            if let Some(texture) = shared.free.pop() {
                return Ok(texture);
            }
        }
        self.make(width, height)
    }

    /// FR-135 R17 PR 3 — make `count` free textures of `width × height` now,
    /// so the first frames of those dims take them rather than make them. The
    /// landing pool makes two when its route is built (one frame being encoded,
    /// one landing); more come as a session needs them, up to `POOL_KEEP` kept.
    #[cfg_attr(
        not(all(
            feature = "system-context",
            feature = "mf-encoder",
            feature = "scrap-capture"
        )),
        allow(dead_code)
    )]
    pub(crate) fn fill(&self, width: u32, height: u32, count: usize) -> Result<()> {
        let made = (0..count)
            .map(|_| self.make(width, height))
            .collect::<Result<Vec<_>>>()?;
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        if shared.dims != (width, height) {
            shared.dims = (width, height);
            shared.free.clear();
        }
        for texture in made {
            if shared.free.len() < POOL_KEEP {
                shared.free.push(texture);
            }
        }
        Ok(())
    }

    fn make(&self, width: u32, height: u32) -> Result<ID3D11Texture2D> {
        match &self.maker {
            Some(maker) => maker(&self.device, width, height),
            None => create_texture(&self.device, width, height),
        }
    }

    /// `texture`, filled with a frame, as a [`GpuFrame`]. It comes back to this
    /// pool when the last clone of the frame is dropped.
    pub fn frame(&self, texture: ID3D11Texture2D, width: u32, height: u32) -> GpuFrame {
        GpuFrame(Arc::new(Inner {
            texture,
            device: self.device.clone(),
            width,
            height,
            cpu: OnceLock::new(),
            pool: Some(Arc::clone(&self.shared)),
        }))
    }

    /// How many textures are waiting in the pool (tests).
    #[cfg(test)]
    fn free_count(&self) -> usize {
        self.shared.lock().unwrap().free.len()
    }
}

/// A BGRA8 `DEFAULT` texture bound as a render target: a copy destination, and
/// both an input and an output of the D3D11 VideoProcessor (the DXGI arm's
/// scale writes into one, and the encoder's conversion reads it).
fn create_texture(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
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
        BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    // SAFETY: a fully initialised desc, no initial data, a valid out-param.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut texture)) }
        .map_err(|e| anyhow!("CreateTexture2D({width}x{height}): {e}"))?;
    texture.ok_or_else(|| anyhow!("CreateTexture2D returned no texture"))
}

/// FR-135 R17 — [`read_bgra`] with a staging texture of its own: the
/// `gpu-cross` child's reference copy of a frame, D3D11's `CopyResource` and
/// `Map`, which each D3D12 copy is compared against.
#[cfg(all(
    feature = "system-context",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]
pub(crate) fn read_texture(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
) -> Result<Vec<u8>> {
    read_bgra(device, texture, width, height, None)
}

/// Copy a BGRA texture into CPU memory, tightly packed: the staging copy, the
/// `Map` and the row copy every Windows capture backend makes today.
///
/// `pool` lends its staging texture; without one, a staging texture is made
/// for this copy.
fn read_bgra(
    device: &ID3D11Device,
    texture: &ID3D11Texture2D,
    width: u32,
    height: u32,
    pool: Option<&Mutex<Shared>>,
) -> Result<Vec<u8>> {
    let mut guard = pool.map(|p| p.lock().unwrap_or_else(|e| e.into_inner()));
    let staging = match guard.as_deref_mut() {
        Some(shared) => {
            if shared.staging.is_none() || shared.staging_dims != (width, height) {
                shared.staging = Some(create_staging(device, width, height)?);
                shared.staging_dims = (width, height);
            }
            shared
                .staging
                .clone()
                .ok_or_else(|| anyhow!("no staging texture"))?
        }
        None => create_staging(device, width, height)?,
    };
    let row = width as usize * 4;
    let mut bytes = vec![0u8; row * height as usize];
    // SAFETY: `staging` and `texture` are textures of one format and dims on
    // `device`; the immediate context is a new reference; `Map` waits for the
    // copy and returns a pointer to at least `RowPitch × height` bytes, of
    // which each row copies `min(row, RowPitch)`. The staging texture is not
    // shared while `guard` is held.
    unsafe {
        let context = device
            .GetImmediateContext()
            .map_err(|e| anyhow!("GetImmediateContext: {e}"))?;
        context.CopyResource(&staging, texture);
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        context
            .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
            .map_err(|e| anyhow!("Map(staging): {e}"))?;
        let pitch = mapped.RowPitch as usize;
        let copy = row.min(pitch);
        let src = mapped.pData as *const u8;
        for y in 0..height as usize {
            std::ptr::copy_nonoverlapping(
                src.add(y * pitch),
                bytes.as_mut_ptr().add(y * row),
                copy,
            );
        }
        context.Unmap(&staging, 0);
    }
    drop(guard);
    Ok(bytes)
}

fn create_staging(device: &ID3D11Device, width: u32, height: u32) -> Result<ID3D11Texture2D> {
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
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    let mut staging: Option<ID3D11Texture2D> = None;
    // SAFETY: as in `create_texture`.
    unsafe { device.CreateTexture2D(&desc, None, Some(&mut staging)) }
        .map_err(|e| anyhow!("CreateTexture2D(staging {width}x{height}): {e}"))?;
    staging.ok_or_else(|| anyhow!("CreateTexture2D returned no staging texture"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{Damage, Frame, FrameData, PixelFormat};
    use windows::Win32::Foundation::HMODULE;
    use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0};
    use windows::Win32::Graphics::Direct3D11::{
        D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice,
    };

    /// P3 — the capture's device goes where the first proven GPU-input cell
    /// lives, in the order every codec's cascade opens backends: NVENC, QSV,
    /// AMF. Nothing proven keeps the default adapter.
    #[test]
    fn the_capture_follows_the_first_gpu_cell_in_the_cascade_s_backend_order() {
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(preferred_vendor(&names(&[])), None);
        assert_eq!(
            preferred_vendor(&names(&["av1_qsv", "h264_qsv"])),
            Some(0x8086)
        );
        assert_eq!(preferred_vendor(&names(&["hevc_amf"])), Some(0x1002));
        assert_eq!(
            preferred_vendor(&names(&["av1_qsv", "hevc_amf", "hevc_nvenc"])),
            Some(0x10de),
            "NVENC first, whatever order the probe listed them in"
        );
        assert_eq!(
            preferred_vendor(&names(&["h264_qsv", "hevc_amf"])),
            Some(0x8086)
        );
        assert_eq!(
            preferred_vendor(&names(&["libvpx-vp9-444-sw", "openh264-sw"])),
            None
        );
    }

    /// FR-132 P2 — the cells whose listing gives a Windows capture GPU frames
    /// with the switch unset: the proven cells of the backend whose vendor
    /// `preferred_vendor` picks, the encoders that take frames on the adapter
    /// `capture_adapter` puts the capture's device on. Any of them, not only
    /// the first: a capture opens before the session's codec is known, and P3
    /// may list `av1_qsv` while decision 9 keeps `hevc_qsv` off the list.
    #[test]
    fn unset_a_capture_reads_the_list_for_the_preferred_backend_s_cells() {
        use tunnel_core::env::test_env::Saved;
        let names = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(preferred_cells(&names(&[])).is_empty());
        assert_eq!(
            preferred_cells(&names(&["hevc_qsv", "av1_qsv", "h264_qsv"])),
            names(&["hevc_qsv", "av1_qsv", "h264_qsv"])
        );
        assert_eq!(
            preferred_cells(&names(&["hevc_qsv", "hevc_nvenc", "av1_qsv", "h264_nvenc"])),
            names(&["hevc_nvenc", "h264_nvenc"]),
            "NVENC's adapter comes first"
        );
        assert!(preferred_cells(&names(&["libvpx-vp9-444-sw", "openh264-sw"])).is_empty());

        let _guard = crate::encode::DENY_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let _switch = Saved::cleared("ZERO_COPY");
        let reads =
            |proven: &[&str]| crate::capture::zero_copy_capture(&preferred_cells(&names(proven)));
        assert!(
            !reads(&["hevc_qsv", "av1_qsv"]),
            "the built-in list is empty"
        );
        crate::capture::with_default_cells(&["av1_qsv"], || {
            assert!(reads(&["hevc_qsv", "av1_qsv", "h264_qsv"]));
            assert!(
                !reads(&["hevc_qsv", "av1_qsv", "hevc_nvenc"]),
                "the device goes on NVIDIA's adapter, where av1_qsv takes no frame"
            );
            assert!(!reads(&["hevc_qsv", "h264_qsv"]));
        });
    }

    /// WARP: the software rasterizer every Windows has, so the test needs no GPU.
    fn warp() -> ID3D11Device {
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

    /// A pattern no two pixels share in one row: B = x, G = y, R = x ^ y.
    fn pattern(width: u32, height: u32) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(width as usize * 4 * height as usize);
        for y in 0..height {
            for x in 0..width {
                bytes.extend_from_slice(&[x as u8, y as u8, (x ^ y) as u8, 0xff]);
            }
        }
        bytes
    }

    /// Fill a pool texture with `bytes` (tightly packed BGRA).
    fn fill(device: &ID3D11Device, texture: &ID3D11Texture2D, width: u32, bytes: &[u8]) {
        // SAFETY: `bytes` holds `height` rows of `width × 4` bytes; the texture
        // is a DEFAULT texture of those dims.
        unsafe {
            let context = device.GetImmediateContext().unwrap();
            context.UpdateSubresource(texture, 0, None, bytes.as_ptr().cast(), width * 4, 0);
        }
    }

    fn gpu_frame(pool: &TexturePool, width: u32, height: u32) -> (GpuFrame, Vec<u8>) {
        let expected = pattern(width, height);
        let texture = pool.take(width, height).unwrap();
        fill(pool.device(), &texture, width, &expected);
        (pool.frame(texture, width, height), expected)
    }

    /// AC2's GPU half: a GPU frame's `cpu()` is the bytes the texture holds,
    /// read back once and shared by every clone. The width is odd on purpose:
    /// the staging texture's rows are padded, and the copy must skip the padding.
    #[test]
    fn a_gpu_frame_reads_back_the_bytes_its_texture_holds() {
        let device = warp();
        let pool = TexturePool::new(&device).unwrap();
        let (frame, expected) = gpu_frame(&pool, 37, 21);
        assert_eq!(frame.cpu(), expected.as_slice());
        let first = frame.cpu().as_ptr();
        let clone = frame.clone();
        assert_eq!(
            clone.cpu().as_ptr(),
            first,
            "a clone shares the one readback"
        );
        assert_eq!(frame.dims(), (37, 21));
    }

    /// Through `Frame`: `cpu()` reads the texture, and `cpu_mut()` turns the
    /// frame into a CPU frame whose bytes can be changed in place.
    #[test]
    fn a_gpu_frame_becomes_a_cpu_frame_when_a_consumer_writes() {
        let device = warp();
        let pool = TexturePool::new(&device).unwrap();
        let (gpu, expected) = gpu_frame(&pool, 16, 8);
        let mut frame = Frame {
            width: 16,
            height: 8,
            stride: 16 * 4,
            pixel_format: PixelFormat::Bgra,
            data: FrameData::Gpu(gpu),
            monotonic_us: 0,
            monitor: 0,
            damage: Damage::Unknown,
            source: None,
        };
        assert_eq!(frame.cpu(), expected.as_slice());
        frame.cpu_mut()[0] = 0x42;
        assert!(matches!(frame.data, FrameData::Cpu(_)));
        assert_eq!(frame.cpu()[0], 0x42);
        assert_eq!(&frame.cpu()[1..], &expected[1..]);
    }

    /// A texture goes back to its pool when the last clone of its frame is
    /// dropped, and comes out again for the same dims, never for others.
    #[test]
    fn a_texture_returns_to_its_pool_when_the_frame_is_dropped() {
        let device = warp();
        let pool = TexturePool::new(&device).unwrap();
        let (frame, _) = gpu_frame(&pool, 8, 8);
        let raw = frame.texture().as_raw();
        let clone = frame.clone();
        drop(frame);
        assert_eq!(pool.free_count(), 0, "a clone still holds it");
        drop(clone);
        assert_eq!(pool.free_count(), 1);
        // Both textures stay alive below: a released one's address can be
        // reused by the next, so only live ones can be told apart by pointer.
        let again = pool.take(8, 8).unwrap();
        assert_eq!(again.as_raw(), raw, "the same texture again");
        let (other, _) = gpu_frame(&pool, 4, 4);
        assert_ne!(
            other.texture().as_raw(),
            again.as_raw(),
            "other dims get another texture"
        );
        drop(pool.frame(again, 8, 8));
        assert_eq!(
            pool.free_count(),
            0,
            "a texture of the old dims is not kept"
        );
        drop(other);
        assert_eq!(pool.free_count(), 1);
    }

    /// The pool turned the device's multithread protection on, and a frame
    /// read back on another thread gets the same bytes.
    #[test]
    fn a_gpu_frame_reads_back_on_another_thread() {
        let device = warp();
        let pool = TexturePool::new(&device).unwrap();
        // SAFETY: plain COM calls on a live device.
        let protected = unsafe {
            let context = device.GetImmediateContext().unwrap();
            let multithread: ID3D11Multithread = context.cast().unwrap();
            multithread.GetMultithreadProtected().as_bool()
        };
        assert!(protected);
        let (frame, expected) = gpu_frame(&pool, 24, 12);
        let bytes = std::thread::spawn(move || frame.cpu().to_vec())
            .join()
            .unwrap();
        assert_eq!(bytes, expected);
    }

    /// FR-135 R17 PR 3, T8's pool half, red first: a pool with a maker makes
    /// each texture once, through its maker, and a take of a free one makes
    /// nothing (the landing maker's D3D12 open is at the make, never at a take).
    /// A change of dims, a mode change, lets the free ones go, and the next
    /// take makes one of the new dims. `fill` makes ahead.
    #[test]
    fn a_maker_s_pool_makes_each_texture_once_and_a_mode_change_lets_the_free_ones_go() {
        let device = warp();
        let made = Arc::new(Mutex::new(Vec::<(u32, u32)>::new()));
        let seen = Arc::clone(&made);
        let maker: Maker = Arc::new(move |device, w, h| {
            seen.lock().unwrap().push((w, h));
            create_texture(device, w, h)
        });
        let count = || made.lock().unwrap().len();
        let pool = TexturePool::with_maker(&device, maker).expect("a pool on WARP");
        pool.fill(8, 4, 2).expect("two made ahead");
        assert_eq!(*made.lock().unwrap(), [(8, 4), (8, 4)]);
        let a = pool.frame(pool.take(8, 4).unwrap(), 8, 4);
        let b = pool.frame(pool.take(8, 4).unwrap(), 8, 4);
        assert_eq!(count(), 2, "the two made ahead were taken: nothing made");
        let c = pool.frame(pool.take(8, 4).unwrap(), 8, 4);
        assert_eq!(count(), 3, "a third in flight: made, once");
        drop((a, b, c));
        assert_eq!(pool.free_count(), 3);
        let again = pool.take(8, 4).unwrap();
        assert_eq!(count(), 3, "a free one taken: nothing made");
        drop(again);
        let bigger = pool.take(16, 8).unwrap();
        assert_eq!(made.lock().unwrap().last(), Some(&(16, 8)));
        assert_eq!(pool.free_count(), 0, "the mode change let the free ones go");
        drop(bigger);
    }

    /// FR-135 R17 PR 3, T10's mark half, red first: a process that never marked
    /// a device reads no mark, not even off a device that carries one. Once it
    /// has, a marked device reads its digest back, and any other reads none.
    #[test]
    fn the_landed_mark_is_read_only_once_this_process_marked_a_device() {
        let device = warp();
        let up = AtomicBool::new(true);
        assert_eq!(landed_mark_with(&up, &device), None, "unmarked");
        mark_landed(&device, "ab12").expect("SetPrivateData on WARP");
        let down = AtomicBool::new(false);
        assert_eq!(
            landed_mark_with(&down, &device),
            None,
            "the flag down: nothing is read"
        );
        assert_eq!(landed_mark_with(&up, &device).as_deref(), Some("ab12"));
        assert_eq!(landed_mark(&device).as_deref(), Some("ab12"));
        assert_eq!(landed_mark(&warp()), None, "another device carries none");
    }

    /// FR-135 R17 PR 3 — a cell's vendor, by its backend.
    #[test]
    fn a_cell_s_vendor_is_its_backend_s() {
        assert_eq!(cell_vendor("hevc_nvenc"), Some(0x10de));
        assert_eq!(cell_vendor("av1_qsv"), Some(0x8086));
        assert_eq!(cell_vendor("h264_amf"), Some(0x1002));
        assert_eq!(cell_vendor("vp9_libvpx"), None);
    }
}
