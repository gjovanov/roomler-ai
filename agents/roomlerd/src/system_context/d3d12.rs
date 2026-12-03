// SPDX-License-Identifier: MPL-2.0
// Copyright (C) 2026 G ROX EOOD
//! FR-135 R17: D3D12 for the SYSTEM-context DXGI arm. It reads a frame back
//! through the panel adapter's COPY queue, and it carries a frame across to a
//! texture on the encoder's adapter.
//!
//! ## What it is for
//!
//! Take a SYSTEM host whose panel sits on one adapter (an AMD iGPU) and whose
//! proven encoder cells are NVENC's, on another. DXGI duplicates on the panel's
//! adapter, so NVENC refuses every GPU frame (`adapter_mismatch`). Spike S2b
//! measured a route around that (FR-135 §6.3, R17):
//!
//! 1. The panel adapter's D3D12 COPY queue copies the duplicated surface into a
//!    buffer in a heap that both adapters open.
//! 2. The encoder adapter's COPY queue copies that buffer into a texture on the
//!    encoder's D3D11 device.
//!
//! The same COPY queue also reads a frame back to the CPU without touching the
//! panel adapter's 3D engine (`copy_readback`).
//!
//! ```text
//! panel D3D11 context --acquire fence--> panel COPY queue: surface -> buffer --copy fence--> CPU: ReleaseFrame
//!                                                                              \-> encoder COPY queue: buffer -> landing texture --landed fence--> CPU: the frame goes out
//! ```
//!
//! R17's first PR built these pieces, and the `gpu-cross` probe child
//! ([`super::gpu_cross`]) runs them, to prove them on one real frame. PR 2's
//! `copy_readback` ([`super::copy_readback`]) reads a session's frames through
//! the COPY queue's readback where that proof passed. The cross-adapter pieces
//! still run in the child alone.
//!
//! ## D3D12 is resolved at run time
//!
//! The `windows` crate supplies the types. The one export this module calls,
//! `D3D12CreateDevice`, is resolved from System32's `d3d12.dll` on the first
//! [`device_on`], the way `gpu_clock` loads NVML. So the binary's import table
//! carries no `d3d12.dll`, and a process that never asks never loads it. The
//! DLL comes from System32 only, so a copy planted beside the binary is never
//! the one loaded.
//!
//! ## Every step that can be refused has a name
//!
//! See [`Step`]. When the child refuses a form, its verdict names the step.
//!
//! ## The shapes, each from S2b part 2b
//!
//! - **A buffer crosses, not a texture.** On the panel's copy engine, a
//!   row-major cross-adapter texture took 2.53 ms and a buffer 0.70 ms. A
//!   committed cross-adapter buffer is refused, so the buffer is placed in a
//!   `SHARED | SHARED_CROSS_ADAPTER` heap that both devices open.
//! - **BGRA crosses.** The encoder's own conversion makes NV12 on its adapter,
//!   as it does for any GPU frame.
//! - **The surface is opened by an NT handle with read access** and closed once
//!   opened. Nothing here acquires a keyed mutex: the duplication's own acquire
//!   is the only one, as in S2b's byte-checked runs.
//! - **The CPU orders each hand-off.** It sees a copy's fence before the next
//!   step reads what that copy wrote (`Fence::wait`).

#![cfg(all(
    target_os = "windows",
    feature = "mf-encoder",
    feature = "scrap-capture"
))]

use std::ffi::c_void;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows::Win32::Foundation::{CloseHandle, E_FAIL, GENERIC_ALL, HANDLE};
use windows::Win32::Graphics::Direct3D::{D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device,
    ID3D11Device5, ID3D11DeviceContext4, ID3D11Fence, ID3D11Texture2D,
};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_COMMAND_LIST_TYPE_COPY, D3D12_COMMAND_QUEUE_DESC, D3D12_COMMAND_QUEUE_FLAG_NONE,
    D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT, D3D12_FENCE_FLAGS, D3D12_HEAP_DESC,
    D3D12_HEAP_FLAG_NONE, D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER,
    D3D12_HEAP_PROPERTIES, D3D12_HEAP_TYPE, D3D12_HEAP_TYPE_DEFAULT, D3D12_HEAP_TYPE_READBACK,
    D3D12_PLACED_SUBRESOURCE_FOOTPRINT, D3D12_RANGE, D3D12_RESOURCE_DESC,
    D3D12_RESOURCE_DIMENSION_BUFFER, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER, D3D12_RESOURCE_FLAG_NONE, D3D12_RESOURCE_FLAGS,
    D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATES,
    D3D12_TEXTURE_COPY_LOCATION, D3D12_TEXTURE_COPY_LOCATION_0,
    D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT, D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
    D3D12_TEXTURE_LAYOUT_ROW_MAJOR, D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12CommandAllocator,
    ID3D12CommandList, ID3D12CommandQueue, ID3D12Device, ID3D12Fence, ID3D12GraphicsCommandList,
    ID3D12Heap, ID3D12PipelineState, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_UNKNOWN, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    DXGI_SHARED_RESOURCE_READ, DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter1, IDXGIResource1,
};
use windows::core::{GUID, HRESULT, Interface, PCWSTR};

/// Each step of the D3D12 work that can be refused. [`Step::wire`] is the
/// name the `gpu-cross` child's verdict gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Step {
    /// `d3d12.dll`, or its `D3D12CreateDevice`, could not be resolved.
    Runtime,
    /// The D3D12 device on the adapter that owns the panel.
    PanelDevice,
    /// The D3D12 device on the encoder's adapter.
    EncoderDevice,
    /// A COPY queue, its allocator or its list, or running a copy on it.
    Queue,
    /// The duplication's surface, opened in D3D12.
    SurfaceOpen,
    /// The READBACK buffer.
    ReadbackBuffer,
    /// The cross-adapter heap, or the buffer placed in it on either adapter.
    Heap,
    /// A fence: made, shared, opened or signalled.
    Fence,
    /// A fence that was not seen in time.
    FenceLate,
    /// The landing texture, or its open in D3D12.
    Landing,
    /// The bytes differ from D3D11's copy of the same frame.
    Bytes,
}

impl Step {
    /// Every step, for the tests that hold the vocabulary.
    #[cfg(test)]
    pub(crate) const ALL: [Step; 11] = [
        Step::Runtime,
        Step::PanelDevice,
        Step::EncoderDevice,
        Step::Queue,
        Step::SurfaceOpen,
        Step::ReadbackBuffer,
        Step::Heap,
        Step::Fence,
        Step::FenceLate,
        Step::Landing,
        Step::Bytes,
    ];

    pub(crate) const fn wire(self) -> &'static str {
        match self {
            Step::Runtime => "runtime",
            Step::PanelDevice => "panel_device",
            Step::EncoderDevice => "encoder_device",
            Step::Queue => "queue",
            Step::SurfaceOpen => "surface_open",
            Step::ReadbackBuffer => "readback_buffer",
            Step::Heap => "heap",
            Step::Fence => "fence",
            Step::FenceLate => "fence_late",
            Step::Landing => "landing",
            Step::Bytes => "bytes",
        }
    }
}

/// A refused step, and what it said.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Refusal {
    pub(crate) step: Step,
    pub(crate) detail: String,
    /// The copy had gone to its queue (`ExecuteCommandLists`) before this was
    /// refused, so it may still run ([`Refusal::after_submit`]).
    pub(crate) submitted: bool,
}

impl Refusal {
    pub(crate) fn new(step: Step, detail: impl std::fmt::Display) -> Self {
        Self {
            step,
            detail: detail.to_string(),
            submitted: false,
        }
    }

    /// This refusal came after the copy was submitted: `done`'s signal, or a
    /// wait for it that was refused or ran out.
    pub(crate) fn after_submit(self) -> Self {
        Self {
            submitted: true,
            ..self
        }
    }

    /// Whether a copy may still run after this refusal: it came once the copy was
    /// submitted (a `fence` at `done`'s signal or its wait, or `fence_late`). What
    /// the copy reads and writes must then outlive it.
    pub(crate) fn in_flight(&self) -> bool {
        self.submitted
    }
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.step.wire(), self.detail)
    }
}

// ---------------------------------------------------------------------------
// The runtime: d3d12.dll from System32, on first use.

/// `D3D12CreateDevice`, as `d3d12.h` declares it.
type CreateDevice = unsafe extern "system" fn(
    adapter: *mut c_void,
    minimum_level: D3D_FEATURE_LEVEL,
    riid: *const GUID,
    device: *mut *mut c_void,
) -> HRESULT;

struct Runtime {
    /// Held for the life of the process: every device made through it needs the
    /// DLL loaded, and none is ever unloaded under one.
    _library: libloading::os::windows::Library,
    create_device: CreateDevice,
}

static RUNTIME: OnceLock<Result<Runtime, String>> = OnceLock::new();

fn runtime() -> Result<&'static Runtime, Refusal> {
    RUNTIME
        .get_or_init(load_runtime)
        .as_ref()
        .map_err(|e| Refusal::new(Step::Runtime, e))
}

/// Whether this process has asked for D3D12 yet.
#[cfg(test)]
fn runtime_loaded() -> bool {
    RUNTIME.get().is_some()
}

fn load_runtime() -> Result<Runtime, String> {
    use libloading::os::windows::{LOAD_LIBRARY_SEARCH_SYSTEM32, Library};
    // SAFETY: System32's d3d12.dll by name. Only the OS loader's own
    // initialisation runs, and a copy planted beside the binary is never the
    // one loaded.
    let library = unsafe { Library::load_with_flags("d3d12.dll", LOAD_LIBRARY_SEARCH_SYSTEM32) }
        .map_err(|e| format!("d3d12.dll: {e}"))?;
    // SAFETY: the export's name and signature are d3d12.h's. The pointer is
    // copied out, and `_library` keeps it valid for as long as it is kept.
    let create_device = unsafe { library.get::<CreateDevice>(b"D3D12CreateDevice\0") }
        .map(|symbol| *symbol)
        .map_err(|e| format!("D3D12CreateDevice: {e}"))?;
    Ok(Runtime {
        _library: library,
        create_device,
    })
}

/// A D3D12 device on `adapter`, at feature level 11.0, the level S2b's devices
/// ran at. `step` names the adapter in a refusal ([`Step::PanelDevice`] or
/// [`Step::EncoderDevice`]). D3D12 keeps one device per adapter, so a second
/// call for the same adapter returns the same device.
pub(crate) fn device_on(adapter: &IDXGIAdapter1, step: Step) -> Result<ID3D12Device, Refusal> {
    let runtime = runtime()?;
    let mut raw: *mut c_void = std::ptr::null_mut();
    // SAFETY: d3d12.h's signature, with a live adapter as its IUnknown. The IID
    // is ID3D12Device's, so on success `raw` is an owned reference to one.
    let hr = unsafe {
        (runtime.create_device)(
            adapter.as_raw(),
            D3D_FEATURE_LEVEL_11_0,
            &ID3D12Device::IID,
            &mut raw,
        )
    };
    if hr.is_err() {
        return Err(Refusal::new(step, windows::core::Error::from(hr)));
    }
    if raw.is_null() {
        return Err(Refusal::new(step, "D3D12CreateDevice returned no device"));
    }
    // SAFETY: the owned reference the call above returned, for exactly this
    // interface.
    Ok(unsafe { ID3D12Device::from_raw(raw) })
}

// ---------------------------------------------------------------------------
// A queue, and the fences that order the hand-offs.

/// A COPY queue with one allocator and one list, so one copy runs at a time.
/// That is all one frame and a wait for it need: S2b ran one buffer and a wait
/// per frame at 119.9/s.
pub(crate) struct CopyQueue {
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    list: ID3D12GraphicsCommandList,
}

impl CopyQueue {
    pub(crate) fn new(device: &ID3D12Device) -> Result<Self, Refusal> {
        let refuse = |e: windows::core::Error| Refusal::new(Step::Queue, e);
        let desc = D3D12_COMMAND_QUEUE_DESC {
            Type: D3D12_COMMAND_LIST_TYPE_COPY,
            Priority: 0,
            Flags: D3D12_COMMAND_QUEUE_FLAG_NONE,
            NodeMask: 0,
        };
        // SAFETY: plain object creation on a live device. The list is closed at
        // once, which is the state `run` resets it from.
        unsafe {
            let queue: ID3D12CommandQueue = device.CreateCommandQueue(&desc).map_err(refuse)?;
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COPY)
                .map_err(refuse)?;
            let list: ID3D12GraphicsCommandList = device
                .CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_COPY,
                    &allocator,
                    None::<&ID3D12PipelineState>,
                )
                .map_err(refuse)?;
            list.Close().map_err(refuse)?;
            Ok(Self {
                queue,
                allocator,
                list,
            })
        }
    }

    /// Record `copy`, run it once the GPU has seen `after` (a fence and its
    /// value) if there is one, then signal `done`. It returns once the copy is
    /// submitted, and the caller waits for `done`.
    ///
    /// The previous run must have finished, its `done` seen, because the
    /// allocator is reset here. Every resource `copy` names must outlive that
    /// wait.
    pub(crate) fn run(
        &self,
        after: Option<(&ID3D12Fence, u64)>,
        copy: impl FnOnce(&ID3D12GraphicsCommandList),
        done: (&ID3D12Fence, u64),
    ) -> Result<(), Refusal> {
        let refuse = |e: windows::core::Error| Refusal::new(Step::Queue, e);
        let fence_refused = |e: windows::core::Error| Refusal::new(Step::Fence, e);
        // SAFETY: the allocator is idle (the previous run's fence was seen, per
        // the contract above). The list records copies between resources its
        // caller keeps alive until `done`, and the queue waits and signals on
        // live fences.
        unsafe {
            self.allocator.Reset().map_err(refuse)?;
            self.list
                .Reset(&self.allocator, None::<&ID3D12PipelineState>)
                .map_err(refuse)?;
            copy(&self.list);
            self.list.Close().map_err(refuse)?;
            if let Some((fence, value)) = after {
                self.queue.Wait(fence, value).map_err(fence_refused)?;
            }
            let list: ID3D12CommandList = self.list.cast().map_err(refuse)?;
            self.queue.ExecuteCommandLists(&[Some(list)]);
            self.queue
                .Signal(done.0, done.1)
                .map_err(|e| fence_refused(e).after_submit())?;
        }
        Ok(())
    }
}

/// A D3D12 fence, and the event the CPU waits on it with.
pub(crate) struct Fence {
    fence: ID3D12Fence,
    event: windows_sys::Win32::Foundation::HANDLE,
}

impl Fence {
    pub(crate) fn new(device: &ID3D12Device, flags: D3D12_FENCE_FLAGS) -> Result<Self, Refusal> {
        // SAFETY: plain creation on a live device.
        let fence: ID3D12Fence =
            unsafe { device.CreateFence(0, flags) }.map_err(|e| Refusal::new(Step::Fence, e))?;
        Self::wrap(fence)
    }

    /// A fence opened from another device's ([`open_fence`]), with an event of
    /// its own.
    pub(crate) fn wrap(fence: ID3D12Fence) -> Result<Self, Refusal> {
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: an unnamed auto-reset event, not inherited, owned by this
        // value and closed in its Drop.
        let event = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if event.is_null() {
            return Err(Refusal::new(
                Step::Fence,
                format!("CreateEventW: {}", std::io::Error::last_os_error()),
            ));
        }
        Ok(Self { fence, event })
    }

    pub(crate) fn fence(&self) -> &ID3D12Fence {
        &self.fence
    }

    /// Wait, spending no CPU, until the fence reaches `value`, for at most
    /// `within`. [`Step::FenceLate`] when it does not. [`Step::Fence`] when the
    /// device is gone: D3D12 then reads every fence as `u64::MAX`, which no value
    /// here ever comes near. A queue was told to signal `value` after its copy,
    /// so every refusal here comes after a submission ([`Refusal::in_flight`]).
    pub(crate) fn wait(&self, value: u64, within: Duration) -> Result<(), Refusal> {
        use windows_sys::Win32::System::Threading::WaitForSingleObject;
        let deadline = Instant::now() + within;
        loop {
            // SAFETY: a read of a live fence.
            let seen = unsafe { self.fence.GetCompletedValue() };
            if seen == u64::MAX {
                return Err(Refusal::new(Step::Fence, "the device was removed").after_submit());
            }
            if seen >= value {
                return Ok(());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Refusal::new(
                    Step::FenceLate,
                    format!(
                        "at {seen}, waiting for {value}, after {} ms",
                        within.as_millis()
                    ),
                )
                .after_submit());
            }
            // SAFETY: the event is this value's own, alive until its Drop.
            // An auto-reset event can carry a signal from an earlier wait that
            // ran out, so a wake-up is followed by the fence's own value, read
            // again at the top of the loop.
            unsafe {
                self.fence
                    .SetEventOnCompletion(value, HANDLE(self.event))
                    .map_err(|e| Refusal::new(Step::Fence, e).after_submit())?;
                let ms = u32::try_from(left.as_millis().max(1)).unwrap_or(u32::MAX - 1);
                WaitForSingleObject(self.event, ms);
            }
        }
    }
}

impl Drop for Fence {
    fn drop(&mut self) {
        // SAFETY: the event this value made, closed once.
        unsafe { windows_sys::Win32::Foundation::CloseHandle(self.event) };
    }
}

/// `fence`, made on `owner` with a `SHARED` flag, opened on `other`: the same
/// fence, seen from another device (another adapter's, with
/// `SHARED_CROSS_ADAPTER`).
pub(crate) fn open_fence(
    owner: &ID3D12Device,
    fence: &ID3D12Fence,
    other: &ID3D12Device,
) -> Result<ID3D12Fence, Refusal> {
    let refuse = |e: windows::core::Error| Refusal::new(Step::Fence, e);
    let handle = shared_handle(owner, fence).map_err(refuse)?;
    let opened = open_shared::<ID3D12Fence>(other, handle);
    close(handle);
    opened.map_err(refuse)
}

/// A fence that a D3D11 context signals for a D3D12 queue to wait on. The panel
/// adapter's COPY queue waits on it before reading a surface the D3D11 device
/// acquired. It is made on the D3D12 device with `SHARED` and opened on the
/// D3D11 device.
pub(crate) struct D3d11Signal {
    fence: Fence,
    in_d3d11: ID3D11Fence,
    context: ID3D11DeviceContext4,
}

impl D3d11Signal {
    pub(crate) fn new(device12: &ID3D12Device, device11: &ID3D11Device) -> Result<Self, Refusal> {
        use windows::Win32::Graphics::Direct3D12::D3D12_FENCE_FLAG_SHARED;
        let refuse = |e: windows::core::Error| Refusal::new(Step::Fence, e);
        let fence = Fence::new(device12, D3D12_FENCE_FLAG_SHARED)?;
        let handle = shared_handle(device12, fence.fence()).map_err(refuse)?;
        let device5: Result<ID3D11Device5, _> = device11.cast();
        let mut in_d3d11: Option<ID3D11Fence> = None;
        // SAFETY: a live NT handle to the fence just made, and an out-param typed
        // for the interface asked for. The handle is closed once, whatever the
        // open says.
        let opened = device5.and_then(|d| unsafe { d.OpenSharedFence(handle, &mut in_d3d11) });
        close(handle);
        opened.map_err(refuse)?;
        let in_d3d11 = in_d3d11.ok_or_else(|| refuse(E_FAIL.into()))?;
        // SAFETY: the immediate context of a live device, a new reference.
        let context: ID3D11DeviceContext4 = unsafe { device11.GetImmediateContext() }
            .and_then(|c| c.cast())
            .map_err(refuse)?;
        Ok(Self {
            fence,
            in_d3d11,
            context,
        })
    }

    /// The fence, as the D3D12 queue waits on it.
    pub(crate) fn fence(&self) -> &ID3D12Fence {
        self.fence.fence()
    }

    /// Signal `value` from the D3D11 context, after everything it was given
    /// before this, and flush, so the GPU gets to it.
    pub(crate) fn signal(&self, value: u64) -> Result<(), Refusal> {
        // SAFETY: the immediate context and the fence it opened, both live.
        unsafe {
            self.context
                .Signal(&self.in_d3d11, value)
                .map_err(|e| Refusal::new(Step::Fence, e))?;
            self.context.Flush();
        }
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// The surface, the readback, the cross-adapter buffer and the landing texture.

/// The duplication's surface, opened on the panel adapter's D3D12 device. An
/// NT handle is made with read access, opened, and closed: the resource keeps
/// what it needs. S2b part 2b: the duplication hands out a keyed-mutex,
/// NT-handle shared surface, and this is the way into D3D12 that works.
/// FR-135 §6.14 has the dead ends.
pub(crate) fn open_surface(
    device12: &ID3D12Device,
    surface: &ID3D11Texture2D,
) -> Result<ID3D12Resource, Refusal> {
    let refuse = |e: windows::core::Error| Refusal::new(Step::SurfaceOpen, e);
    let resource: IDXGIResource1 = surface.cast().map_err(refuse)?;
    // SAFETY: read access, no name, default security, on a live resource.
    let handle =
        unsafe { resource.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, PCWSTR::null()) }
            .map_err(refuse)?;
    let opened = open_shared::<ID3D12Resource>(device12, handle);
    close(handle);
    opened.map_err(refuse)
}

/// Where a BGRA texture's rows sit in a buffer: D3D12's footprint, each row at
/// a pitch aligned to 256 bytes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Layout {
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
    /// The bytes the rows take, the last one unpadded.
    total: u64,
}

impl Layout {
    /// The footprint of a `width × height` BGRA8 texture, as `device` lays it
    /// out.
    pub(crate) fn bgra(device: &ID3D12Device, width: u32, height: u32) -> Self {
        let desc = texture_desc(width, height);
        let mut footprint = D3D12_PLACED_SUBRESOURCE_FOOTPRINT::default();
        let mut total = 0u64;
        // SAFETY: a valid texture desc and out-params for one subresource.
        unsafe {
            device.GetCopyableFootprints(
                &desc,
                0,
                1,
                0,
                Some(&mut footprint),
                None,
                None,
                Some(&mut total),
            )
        };
        Self { footprint, total }
    }

    pub(crate) fn pitch(&self) -> usize {
        self.footprint.Footprint.RowPitch as usize
    }
}

/// A READBACK buffer that the COPY queue copies a BGRA texture into. It is
/// mapped once, since a READBACK buffer may stay mapped.
pub(crate) struct Readback {
    buffer: ID3D12Resource,
    mapped: *const u8,
    layout: Layout,
}

impl Readback {
    pub(crate) fn new(device12: &ID3D12Device, layout: Layout) -> Result<Self, Refusal> {
        let refuse = |e: windows::core::Error| Refusal::new(Step::ReadbackBuffer, e);
        let buffer = committed_buffer(
            device12,
            D3D12_HEAP_TYPE_READBACK,
            layout.total,
            D3D12_RESOURCE_STATE_COPY_DEST,
        )
        .map_err(refuse)?;
        let mut mapped: *mut c_void = std::ptr::null_mut();
        // SAFETY: a READBACK buffer, mapped whole for reading. It stays mapped
        // until its Drop.
        unsafe { buffer.Map(0, None, Some(&mut mapped)) }.map_err(refuse)?;
        if mapped.is_null() {
            return Err(refuse(E_FAIL.into()));
        }
        Ok(Self {
            buffer,
            mapped: mapped.cast_const().cast(),
            layout,
        })
    }

    /// Record the copy of `source`'s only subresource into the buffer.
    pub(crate) fn record(&self, list: &ID3D12GraphicsCommandList, source: &ID3D12Resource) {
        let to = placed(&self.buffer, self.layout.footprint);
        let from = subresource(source, 0);
        // SAFETY: both locations borrow resources that outlive the list's run
        // (`CopyQueue::run`'s contract).
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }

    /// The rows, [`Layout::pitch`] apart. Read them only after the copy's fence
    /// was seen.
    pub(crate) fn bytes(&self) -> &[u8] {
        // SAFETY: the mapping covers `total` bytes and lives as long as `self`.
        unsafe { std::slice::from_raw_parts(self.mapped, self.layout.total as usize) }
    }

    /// The rows of a `width × height` BGRA texture, packed at `width × 4` bytes
    /// each, into `out`: the copy out of the buffer, once the copy's fence was
    /// seen. `out` holds the frame's rows exactly; a buffer laid out for
    /// another size copies only what both hold.
    pub(crate) fn copy_rows(&self, width: u32, height: u32, out: &mut [u8]) {
        let (pitch, row) = (self.layout.pitch(), width as usize * 4);
        if row == 0 {
            return;
        }
        let bytes = self.bytes();
        for (y, to) in out.chunks_exact_mut(row).take(height as usize).enumerate() {
            let Some(from) = bytes.get(y * pitch..y * pitch + row) else {
                return;
            };
            to.copy_from_slice(from);
        }
    }
}

impl Drop for Readback {
    fn drop(&mut self) {
        let written = D3D12_RANGE { Begin: 0, End: 0 };
        // SAFETY: unmapping the mapping `new` made. Nothing was written.
        unsafe { self.buffer.Unmap(0, Some(&written)) };
    }
}

/// The buffer a frame crosses in. It is made in a heap created
/// `SHARED | SHARED_CROSS_ADAPTER` on the panel's device and opened on the
/// encoder's, and placed at offset 0 of each, so both see the same memory.
pub(crate) struct CrossBuffer {
    layout: Layout,
    on_panel: ID3D12Resource,
    on_encoder: ID3D12Resource,
    _heaps: [ID3D12Heap; 2],
}

impl CrossBuffer {
    pub(crate) fn new(
        panel: &ID3D12Device,
        encoder: &ID3D12Device,
        layout: Layout,
    ) -> Result<Self, Refusal> {
        let refuse = |e: windows::core::Error| Refusal::new(Step::Heap, e);
        let align = D3D12_DEFAULT_RESOURCE_PLACEMENT_ALIGNMENT as u64;
        let desc = buffer_desc(
            align_up(layout.total, align),
            D3D12_RESOURCE_FLAG_ALLOW_CROSS_ADAPTER,
        );
        // SAFETY: plain creation and sharing on live devices. The handle is closed
        // once, whatever the open says.
        unsafe {
            let size = panel
                .GetResourceAllocationInfo(0, &[desc])
                .SizeInBytes
                .max(encoder.GetResourceAllocationInfo(0, &[desc]).SizeInBytes);
            let heap_desc = D3D12_HEAP_DESC {
                SizeInBytes: align_up(size, align),
                Properties: heap_properties(D3D12_HEAP_TYPE_DEFAULT),
                Alignment: 0,
                Flags: D3D12_HEAP_FLAG_SHARED | D3D12_HEAP_FLAG_SHARED_CROSS_ADAPTER,
            };
            let mut heap: Option<ID3D12Heap> = None;
            panel.CreateHeap(&heap_desc, &mut heap).map_err(refuse)?;
            let heap = heap.ok_or_else(|| refuse(E_FAIL.into()))?;
            let on_panel = placed_buffer(panel, &heap, &desc).map_err(refuse)?;
            let handle = shared_handle(panel, &heap).map_err(refuse)?;
            let opened = open_shared::<ID3D12Heap>(encoder, handle);
            close(handle);
            let encoder_heap = opened.map_err(refuse)?;
            let on_encoder = placed_buffer(encoder, &encoder_heap, &desc).map_err(refuse)?;
            Ok(Self {
                layout,
                on_panel,
                on_encoder,
                _heaps: [heap, encoder_heap],
            })
        }
    }

    /// The panel's half: record the copy of the surface into the buffer.
    pub(crate) fn record_in(&self, list: &ID3D12GraphicsCommandList, surface: &ID3D12Resource) {
        let to = placed(&self.on_panel, self.layout.footprint);
        let from = subresource(surface, 0);
        // SAFETY: as in `Readback::record`.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }

    /// The encoder's half: record the copy of the buffer into the landing
    /// texture.
    pub(crate) fn record_out(&self, list: &ID3D12GraphicsCommandList, landing: &Landing) {
        let to = subresource(&landing.in_d3d12, 0);
        let from = placed(&self.on_encoder, self.layout.footprint);
        // SAFETY: as in `Readback::record`.
        unsafe { list.CopyTextureRegion(&to, 0, 0, 0, &from, None) };
    }
}

/// A BGRA texture on the encoder's D3D11 device that the encoder's D3D12 COPY
/// queue writes, so a frame lands where the encoder reads it. It is made
/// `SHARED | SHARED_NTHANDLE` and opened in D3D12 once, when it is made, never
/// at its first frame (S13 found the trap in a first-frame open).
pub(crate) struct Landing {
    texture: ID3D11Texture2D,
    in_d3d12: ID3D12Resource,
}

impl Landing {
    pub(crate) fn new(
        device11: &ID3D11Device,
        device12: &ID3D12Device,
        width: u32,
        height: u32,
    ) -> Result<Self, Refusal> {
        let refuse = |e: windows::core::Error| Refusal::new(Step::Landing, e);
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
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: a fully initialised desc, no initial data, a valid out-param.
        unsafe { device11.CreateTexture2D(&desc, None, Some(&mut texture)) }.map_err(refuse)?;
        let texture = texture.ok_or_else(|| refuse(E_FAIL.into()))?;
        let resource: IDXGIResource1 = texture.cast().map_err(refuse)?;
        // SAFETY: read and write access, no name, default security, on the
        // texture just made.
        let handle = unsafe {
            resource.CreateSharedHandle(
                None,
                DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0,
                PCWSTR::null(),
            )
        }
        .map_err(refuse)?;
        let opened = open_shared::<ID3D12Resource>(device12, handle);
        close(handle);
        Ok(Self {
            texture,
            in_d3d12: opened.map_err(refuse)?,
        })
    }

    /// The texture, as the encoder's D3D11 device sees it.
    pub(crate) fn texture(&self) -> &ID3D11Texture2D {
        &self.texture
    }
}

/// The first of `rows` rows whose first `row_bytes` bytes differ between `a`
/// (its rows `a_pitch` apart) and `b` (its rows `b_pitch` apart), or `None`
/// when every row matches. A buffer too short to hold a row differs at that
/// row.
pub(crate) fn first_difference(
    a: &[u8],
    a_pitch: usize,
    b: &[u8],
    b_pitch: usize,
    row_bytes: usize,
    rows: usize,
) -> Option<usize> {
    (0..rows).find(|&y| {
        let row_a = a.get(y * a_pitch..y * a_pitch + row_bytes);
        let row_b = b.get(y * b_pitch..y * b_pitch + row_bytes);
        match (row_a, row_b) {
            (Some(row_a), Some(row_b)) => row_a != row_b,
            _ => true,
        }
    })
}

// ---------------------------------------------------------------------------
// Helpers.

fn align_up(value: u64, to: u64) -> u64 {
    value.div_ceil(to) * to
}

fn heap_properties(kind: D3D12_HEAP_TYPE) -> D3D12_HEAP_PROPERTIES {
    D3D12_HEAP_PROPERTIES {
        Type: kind,
        ..Default::default()
    }
}

fn buffer_desc(size: u64, flags: D3D12_RESOURCE_FLAGS) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_BUFFER,
        Alignment: 0,
        Width: size,
        Height: 1,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_UNKNOWN,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_ROW_MAJOR,
        Flags: flags,
    }
}

fn texture_desc(width: u32, height: u32) -> D3D12_RESOURCE_DESC {
    D3D12_RESOURCE_DESC {
        Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
        Alignment: 0,
        Width: u64::from(width),
        Height: height,
        DepthOrArraySize: 1,
        MipLevels: 1,
        Format: DXGI_FORMAT_B8G8R8A8_UNORM,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
        Flags: D3D12_RESOURCE_FLAG_NONE,
    }
}

fn committed_buffer(
    device: &ID3D12Device,
    kind: D3D12_HEAP_TYPE,
    size: u64,
    state: D3D12_RESOURCE_STATES,
) -> windows::core::Result<ID3D12Resource> {
    let properties = heap_properties(kind);
    let desc = buffer_desc(size, D3D12_RESOURCE_FLAG_NONE);
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: valid descs and a typed out-param on a live device.
    unsafe {
        device.CreateCommittedResource(
            &properties,
            D3D12_HEAP_FLAG_NONE,
            &desc,
            state,
            None,
            &mut buffer,
        )?
    };
    buffer.ok_or_else(|| E_FAIL.into())
}

fn placed_buffer(
    device: &ID3D12Device,
    heap: &ID3D12Heap,
    desc: &D3D12_RESOURCE_DESC,
) -> windows::core::Result<ID3D12Resource> {
    let mut buffer: Option<ID3D12Resource> = None;
    // SAFETY: a heap of this device, big enough for `desc` at offset 0 (sized
    // from both devices' allocation info), and a typed out-param.
    unsafe {
        device.CreatePlacedResource(
            heap,
            0,
            desc,
            D3D12_RESOURCE_STATE_COMMON,
            None,
            &mut buffer,
        )?
    };
    buffer.ok_or_else(|| E_FAIL.into())
}

/// An NT handle to a D3D12 object, for another device to open. Close it with
/// [`close`] once opened.
fn shared_handle<T: Interface>(device: &ID3D12Device, object: &T) -> windows::core::Result<HANDLE> {
    use windows::Win32::Graphics::Direct3D12::ID3D12DeviceChild;
    let child: ID3D12DeviceChild = object.cast()?;
    // SAFETY: a live object of this device, full access, no name, default
    // security.
    unsafe { device.CreateSharedHandle(&child, None, GENERIC_ALL.0, PCWSTR::null()) }
}

fn open_shared<T: Interface>(device: &ID3D12Device, handle: HANDLE) -> windows::core::Result<T> {
    let mut opened: Option<T> = None;
    // SAFETY: a live NT handle to a shareable object, and an out-param typed for
    // the interface asked for.
    unsafe { device.OpenSharedHandle(handle, &mut opened)? };
    opened.ok_or_else(|| E_FAIL.into())
}

fn close(handle: HANDLE) {
    // SAFETY: a handle this module made, closed once.
    let _ = unsafe { CloseHandle(handle) };
}

/// A copy location that borrows `resource`: no reference is taken, and none is
/// released when the location goes.
fn placed(
    resource: &ID3D12Resource,
    footprint: D3D12_PLACED_SUBRESOURCE_FOOTPRINT,
) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: the pointer bits of a live interface, wrapped so that they are
        // never released. The caller keeps `resource` alive past the copy.
        pResource: unsafe { std::mem::transmute_copy(resource) },
        Type: D3D12_TEXTURE_COPY_TYPE_PLACED_FOOTPRINT,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            PlacedFootprint: footprint,
        },
    }
}

fn subresource(resource: &ID3D12Resource, index: u32) -> D3D12_TEXTURE_COPY_LOCATION {
    D3D12_TEXTURE_COPY_LOCATION {
        // SAFETY: as in `placed`.
        pResource: unsafe { std::mem::transmute_copy(resource) },
        Type: D3D12_TEXTURE_COPY_TYPE_SUBRESOURCE_INDEX,
        Anonymous: D3D12_TEXTURE_COPY_LOCATION_0 {
            SubresourceIndex: index,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_step_has_its_own_name() {
        let mut names: Vec<&str> = Step::ALL.iter().map(|s| s.wire()).collect();
        assert!(
            names
                .iter()
                .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'))
        );
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), Step::ALL.len(), "two steps share a name");
    }

    #[test]
    fn a_refusal_names_its_step_first() {
        let r = Refusal::new(Step::FenceLate, "at 0, waiting for 1");
        assert_eq!(r.to_string(), "fence_late: at 0, waiting for 1");
    }

    /// PR 1's review, nit 1, red first: a fence refused before its copy was
    /// submitted (the queue's wait on the D3D11 context's signal) leaves no
    /// copy running; one refused after it (`done`'s signal, a wait for it that
    /// was refused or late) may. Before, every `fence` read as in flight.
    #[test]
    fn a_fence_refused_before_its_copy_was_submitted_is_not_in_flight() {
        let before = Refusal::new(Step::Fence, "0x887A0005 (Wait)");
        assert!(!before.in_flight());
        assert!(before.clone().after_submit().in_flight());
        let late = Refusal::new(Step::FenceLate, "at 0, waiting for 1, after 100 ms");
        assert!(late.after_submit().in_flight());
        assert_eq!(
            before.clone().after_submit().to_string(),
            before.to_string(),
            "the bit changes no word of the refusal"
        );
    }

    #[test]
    fn rows_are_compared_without_their_padding() {
        // Two rows of 8 bytes: `a` at a pitch of 12 (padding 0xEE), `b` packed.
        let mut a = vec![0xEE; 24];
        a[..8].copy_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8]);
        a[12..20].copy_from_slice(&[9, 10, 11, 12, 13, 14, 15, 16]);
        let b: Vec<u8> = (1..=16).collect();
        assert_eq!(first_difference(&a, 12, &b, 8, 8, 2), None);
        // The control: one byte off in the second row is found there.
        let mut c = b.clone();
        c[15] ^= 1;
        assert_eq!(first_difference(&a, 12, &c, 8, 8, 2), Some(1));
    }

    #[test]
    fn a_buffer_short_of_its_rows_differs() {
        let a = vec![0u8; 16];
        let b = vec![0u8; 12];
        assert_eq!(first_difference(&a, 8, &b, 8, 8, 2), Some(1));
        assert_eq!(first_difference(&a, 8, &b, 8, 8, 1), None);
    }

    #[test]
    fn sizes_round_up_to_their_alignment() {
        assert_eq!(align_up(0, 65536), 0);
        assert_eq!(align_up(1, 65536), 65536);
        assert_eq!(align_up(65536, 65536), 65536);
        assert_eq!(
            align_up(16_384_000, 65536),
            16_384_000_u64.div_ceil(65536) * 65536
        );
    }

    /// The runtime resolves `D3D12CreateDevice` from System32 when asked, and
    /// not before. Every Windows 10 and later ships `d3d12.dll`, so this needs no
    /// GPU.
    #[test]
    fn d3d12_is_resolved_from_system32_when_asked() {
        let first = runtime().expect("System32's d3d12.dll and its D3D12CreateDevice");
        assert!(runtime_loaded());
        // The same resolution every time: one load per process.
        assert!(std::ptr::eq(first, runtime().unwrap()));
    }
}
