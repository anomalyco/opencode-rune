//! Isolated Windows DX12 / DXGI / Win32 interop helpers for `opencode-office-engine`.
//!
//! Every `unsafe` block in the Office GPU frame lane lives in this single Windows-only module.

use std::time::{Duration, Instant};

use office_protocol::AdapterLuid;
use vello::wgpu;
use vello::wgpu::hal::api::Dx12;
use windows::Win32::Foundation::{CloseHandle, GENERIC_ALL, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Direct3D12::{
    D3D12_FENCE_FLAG_NONE, D3D12_FENCE_FLAG_SHARED, D3D12_HEAP_FLAG_SHARED, D3D12_HEAP_PROPERTIES,
    D3D12_HEAP_TYPE_DEFAULT, D3D12_RESOURCE_DESC, D3D12_RESOURCE_DIMENSION_TEXTURE2D,
    D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET, D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
    D3D12_RESOURCE_STATE_COMMON, D3D12_TEXTURE_LAYOUT_UNKNOWN, ID3D12Fence, ID3D12Resource,
};
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::System::Threading::{CreateEventW, ResetEvent, WaitForSingleObject};
use windows::core::{HSTRING, PCWSTR};

/// Maximum wait for the producer's own BGRA8 swizzle copy to finish on its D3D12 queue.
const READY_FENCE_TIMEOUT: Duration = Duration::from_secs(2);

/// RAII wrapper around an owned Win32 kernel handle (`CreateSharedHandle` or `CreateEventW`).
pub(super) struct OwnedHandle(HANDLE);

impl OwnedHandle {
    pub(super) fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Drop for OwnedHandle {
    #[allow(unsafe_code)]
    fn drop(&mut self) {
        // SAFETY: `self.0` is a valid Win32 handle uniquely owned by this wrapper.
        unsafe { CloseHandle(self.0) }.ok();
    }
}

/// Allocated shared `DXGI_FORMAT_B8G8R8A8_UNORM` texture wrapped for `wgpu` rendering.
pub(super) struct SharedAllocation {
    pub width: u32,
    pub height: u32,
    pub byte_size: u64,
    pub texture: wgpu::Texture,
    pub view: wgpu::TextureView,
    _resource: ID3D12Resource,
    _handle: OwnedHandle,
}

/// Finds the exact DX12 adapter whose `DXGI_ADAPTER_DESC1.AdapterLuid` equals `target`.
/// Never matches by vendor name and never falls back silently to another adapter.
#[allow(unsafe_code)]
pub fn find_dx12_adapter_by_luid(instance: &wgpu::Instance, target: AdapterLuid) -> Option<wgpu::Adapter> {
    let adapters = pollster::block_on(instance.enumerate_adapters(wgpu::Backends::DX12));
    for adapter in adapters {
        let matched = {
            // SAFETY: borrows the raw DX12 adapter briefly to read its immutable LUID.
            let Some(hal) = (unsafe { adapter.as_hal::<Dx12>() }) else {
                continue;
            };
            // SAFETY: `IDXGIAdapter3::GetDesc1` is a read-only metadata query on a live adapter.
            let Ok(desc) = (unsafe { hal.as_raw().GetDesc1() }) else {
                continue;
            };
            desc.AdapterLuid.HighPart == target.high && desc.AdapterLuid.LowPart == target.low
        };
        if matched {
            return Some(adapter);
        }
    }
    None
}

/// Reads the DXGI adapter LUID of a live DX12 `wgpu::Device`.
#[allow(unsafe_code)]
pub fn device_adapter_luid(device: &wgpu::Device) -> Option<AdapterLuid> {
    // SAFETY: borrows the raw DX12 device briefly to read its immutable LUID.
    let hal = unsafe { device.as_hal::<Dx12>() }?;
    // SAFETY: `ID3D12Device::GetAdapterLuid` is a plain query on a live device.
    let luid = unsafe { hal.raw_device().GetAdapterLuid() };
    Some(AdapterLuid { high: luid.HighPart, low: luid.LowPart })
}

#[allow(unsafe_code)]
pub(super) fn check_device_alive(device: &wgpu::Device) -> Result<(), String> {
    // SAFETY: borrows the raw DX12 device to inspect device removal state.
    let hal = unsafe { device.as_hal::<Dx12>() }
        .ok_or_else(|| "wgpu device is no longer backed by D3D12".to_owned())?;
    // SAFETY: `GetDeviceRemovedReason` is a read-only status query on a live device.
    unsafe { hal.raw_device().GetDeviceRemovedReason() }
        .map_err(|e| format!("D3D12 device removed: {e}"))
}

#[allow(unsafe_code)]
pub(super) fn create_ready_fence(device: &wgpu::Device) -> Result<(ID3D12Fence, OwnedHandle), String> {
    let fence: ID3D12Fence = {
        // SAFETY: borrows the raw DX12 device briefly to create a private fence.
        let hal = unsafe { device.as_hal::<Dx12>() }
            .ok_or_else(|| "GPU lane requires wgpu's DX12 backend".to_owned())?;
        // SAFETY: `CreateFence` on a live device with initial value 0.
        unsafe { hal.raw_device().CreateFence(0, D3D12_FENCE_FLAG_NONE) }
            .map_err(|e| format!("CreateFence(ready) failed: {e}"))?
    };
    // SAFETY: creates a private auto-reset Win32 event closed by `OwnedHandle`.
    let raw_event = unsafe { CreateEventW(None, false, false, PCWSTR::null()) }
        .map_err(|e| format!("CreateEventW(ready) failed: {e}"))?;
    Ok((fence, OwnedHandle(raw_event)))
}

#[allow(unsafe_code)]
pub(super) fn create_shared_fence(
    device: &wgpu::Device,
    name: &str,
    slot_id: u32,
) -> Result<(ID3D12Fence, OwnedHandle), String> {
    // SAFETY: borrows the raw DX12 device briefly to create a shared release fence.
    let hal = unsafe { device.as_hal::<Dx12>() }
        .ok_or_else(|| "wgpu device is not backed by D3D12".to_owned())?;
    let raw = hal.raw_device();
    // SAFETY: creates a shared fence starting at 0 on the live device.
    let fence: ID3D12Fence = unsafe { raw.CreateFence(0, D3D12_FENCE_FLAG_SHARED) }
        .map_err(|e| format!("CreateFence(shared slot {slot_id}) failed: {e}"))?;
    // SAFETY: D3D12 mandates `GENERIC_ALL` for `CreateSharedHandle`; the `Local\` name is scoped
    // to the current interactive logon session with the host-issued 128-bit nonce.
    let handle = unsafe { raw.CreateSharedHandle(&fence, None, GENERIC_ALL.0, &HSTRING::from(name)) }
        .map_err(|e| format!("CreateSharedHandle(fence slot {slot_id}) failed: {e}"))?;
    Ok((fence, OwnedHandle(handle)))
}

#[allow(unsafe_code)]
pub(super) fn fence_completed_value(fence: &ID3D12Fence) -> u64 {
    // SAFETY: plain read of a live `ID3D12Fence` (`u64::MAX` signals device removal / TDR).
    unsafe { fence.GetCompletedValue() }
}

#[allow(unsafe_code)]
pub(super) fn create_shared_texture(
    device: &wgpu::Device,
    texture_name: &str,
    width: u32,
    height: u32,
    byte_size: u64,
) -> Result<SharedAllocation, String> {
    let (resource, handle) = {
        // SAFETY: borrows the raw DX12 device briefly to allocate a shared BGRA8 texture.
        let hal = unsafe { device.as_hal::<Dx12>() }
            .ok_or_else(|| "wgpu device is not backed by D3D12".to_owned())?;
        let raw = hal.raw_device();
        let heap = D3D12_HEAP_PROPERTIES { Type: D3D12_HEAP_TYPE_DEFAULT, ..Default::default() };
        let d3d_desc = D3D12_RESOURCE_DESC {
            Dimension: D3D12_RESOURCE_DIMENSION_TEXTURE2D,
            Alignment: 0,
            Width: u64::from(width),
            Height: height,
            DepthOrArraySize: 1,
            MipLevels: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Layout: D3D12_TEXTURE_LAYOUT_UNKNOWN,
            Flags: D3D12_RESOURCE_FLAG_ALLOW_RENDER_TARGET | D3D12_RESOURCE_FLAG_ALLOW_SIMULTANEOUS_ACCESS,
        };
        let mut resource: Option<ID3D12Resource> = None;
        // SAFETY: valid descriptors and output pointer on a live D3D12 device.
        unsafe {
            raw.CreateCommittedResource(
                &heap,
                D3D12_HEAP_FLAG_SHARED,
                &d3d_desc,
                D3D12_RESOURCE_STATE_COMMON,
                None,
                &mut resource,
            )
        }
        .map_err(|e| format!("CreateCommittedResource(shared {width}x{height}) failed: {e}"))?;
        let resource = resource.ok_or_else(|| "CreateCommittedResource returned no texture".to_owned())?;
        // SAFETY: creates a session-scoped named shared NT handle for the live resource.
        let handle = unsafe { raw.CreateSharedHandle(&resource, None, GENERIC_ALL.0, &HSTRING::from(texture_name)) }
            .map_err(|e| format!("CreateSharedHandle(texture {width}x{height}) failed: {e}"))?;
        (resource, OwnedHandle(handle))
    };

    let desc = wgpu::TextureDescriptor {
        label: Some("office-shared-bgra"),
        size: wgpu::Extent3d { width, height, depth_or_array_layers: 1 },
        mip_level_count: 1,
        sample_count: 1,
        dimension: wgpu::TextureDimension::D2,
        format: wgpu::TextureFormat::Bgra8Unorm,
        usage: wgpu::TextureUsages::RENDER_ATTACHMENT,
        view_formats: &[],
    };
    // SAFETY: `resource` is a 2D single-mip single-sample `DXGI_FORMAT_B8G8R8A8_UNORM` texture of
    // `desc.size` created on `device` in `D3D12_RESOURCE_STATE_COMMON`.
    let hal_tex = unsafe {
        wgpu::hal::dx12::Device::texture_from_raw(
            resource.clone(),
            desc.format,
            desc.dimension,
            desc.size,
            desc.mip_level_count,
            desc.sample_count,
        )
    };
    // SAFETY: `D3D12_RESOURCE_STATE_COMMON` maps to `wgpu::TextureUses::PRESENT`.
    let texture = unsafe { device.create_texture_from_hal::<Dx12>(hal_tex, &desc, wgpu::TextureUses::PRESENT) };
    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
    Ok(SharedAllocation { width, height, byte_size, texture, view, _resource: resource, _handle: handle })
}

#[allow(unsafe_code)]
pub(super) fn signal_and_wait_ready(
    queue: &wgpu::Queue,
    fence: &ID3D12Fence,
    event: &OwnedHandle,
    value: u64,
) -> Result<(), String> {
    {
        // SAFETY: borrows the raw DX12 command queue briefly to append a fence Signal strictly
        // after the submitted BGRA8 swizzle command buffer.
        let hal = unsafe { queue.as_hal::<Dx12>() }
            .ok_or_else(|| "wgpu queue is not backed by D3D12".to_owned())?;
        // SAFETY: `fence` belongs to the same live D3D12 device as `queue`.
        unsafe { hal.as_raw().Signal(fence, value) }
            .map_err(|e| format!("ID3D12CommandQueue::Signal(ready) failed: {e}"))?;
    }
    // SAFETY: `fence` and `event` are owned exclusively by `D3dLane` on `office-raster`.
    unsafe {
        let completed = fence.GetCompletedValue();
        if completed == u64::MAX {
            return Err("D3D12 device removed on ready fence".to_owned());
        }
        if completed >= value {
            return Ok(());
        }
        ResetEvent(event.raw()).ok();
        fence
            .SetEventOnCompletion(value, event.raw())
            .map_err(|e| format!("SetEventOnCompletion(ready) failed: {e}"))?;
        let deadline = Instant::now() + READY_FENCE_TIMEOUT;
        loop {
            let completed = fence.GetCompletedValue();
            if completed == u64::MAX {
                return Err("D3D12 device removed while waiting on ready fence".to_owned());
            }
            if completed >= value {
                return Ok(());
            }
            let Some(rem) = deadline.checked_duration_since(Instant::now()) else {
                return Err("timed out waiting on producer ready fence".to_owned());
            };
            let wait_ms = rem.as_millis().clamp(1, 2000) as u32;
            if WaitForSingleObject(event.raw(), wait_ms) != WAIT_OBJECT_0 {
                return Err("WaitForSingleObject(ready) did not complete cleanly".to_owned());
            }
        }
    }
}
