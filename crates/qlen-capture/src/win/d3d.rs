use tracing::{debug, warn};
use windows::core::Interface;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, IDXGIAdapter, IDXGIAdapter1, IDXGIDevice, IDXGIFactory1,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;

use crate::{CaptureError, CaptureResult};

/// Shared D3D11 device + WinRT interop handle used by both WGC capture and MF hardware encoding
/// so frames stay 100% in GPU VRAM with zero PCIe readback.
pub struct SharedD3d11 {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub winrt_device: IDirect3DDevice,
}

pub fn create_shared_d3d11_device() -> CaptureResult<SharedD3d11> {
    create_shared_d3d11_device_for_monitor(None)
}

/// Creates a shared D3D11 device bound to the DXGI adapter driving `target_monitor` when available
/// (fixing dual-GPU Optimus laptops and multi-GPU desktops), and falls back cleanly on VMs / RDP /
/// basic display drivers that lack `D3D11_CREATE_DEVICE_VIDEO_SUPPORT`.
pub fn create_shared_d3d11_device_for_monitor(
    target_monitor: Option<HMONITOR>,
) -> CaptureResult<SharedD3d11> {
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let preferred_adapter = target_monitor.and_then(find_adapter_for_monitor);

    let (device, context) =
        create_d3d11_with_fallbacks(preferred_adapter.as_ref(), &feature_levels)?;

    // Required whenever WGC and Media Foundation share a single ID3D11Device across threads.
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }

    let dxgi_device: IDXGIDevice = device
        .cast()
        .map_err(|e| CaptureError::InitFailed(format!("QI IDXGIDevice failed: {e}")))?;
    let inspectable = unsafe {
        CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device).map_err(|e| {
            CaptureError::InitFailed(format!("CreateDirect3D11DeviceFromDXGIDevice failed: {e}"))
        })?
    };
    let winrt_device: IDirect3DDevice = inspectable
        .cast()
        .map_err(|e| CaptureError::InitFailed(format!("QI IDirect3DDevice failed: {e}")))?;

    Ok(SharedD3d11 {
        device,
        context,
        winrt_device,
    })
}

fn find_adapter_for_monitor(target: HMONITOR) -> Option<IDXGIAdapter> {
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    for idx in 0..16u32 {
        let Ok(adapter1): Result<IDXGIAdapter1, _> = (unsafe { factory.EnumAdapters1(idx) }) else {
            break;
        };
        for out_idx in 0..16u32 {
            let Ok(output) = (unsafe { adapter1.EnumOutputs(out_idx) }) else {
                break;
            };
            if let Ok(desc) = unsafe { output.GetDesc() } {
                if desc.Monitor == target {
                    debug!(
                        adapter_index = idx,
                        "Matched capture monitor to DXGI adapter"
                    );
                    return adapter1.cast::<IDXGIAdapter>().ok();
                }
            }
        }
    }
    None
}

fn try_create_device(
    adapter: Option<&IDXGIAdapter>,
    driver_type: windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE,
    flags: windows::Win32::Graphics::Direct3D11::D3D11_CREATE_DEVICE_FLAG,
    feature_levels: &[windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL],
) -> windows::core::Result<(ID3D11Device, ID3D11DeviceContext)> {
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver_type,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )?;
    }
    match (device, context) {
        (Some(d), Some(c)) => Ok((d, c)),
        _ => Err(windows::core::Error::from_win32()),
    }
}

fn create_d3d11_with_fallbacks(
    preferred_adapter: Option<&IDXGIAdapter>,
    feature_levels: &[windows::Win32::Graphics::Direct3D::D3D_FEATURE_LEVEL],
) -> CaptureResult<(ID3D11Device, ID3D11DeviceContext)> {
    let video_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let basic_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT;

    // 1. Preferred monitor's exact DXGI adapter with video support (zero-copy Optimus/multi-GPU).
    if let Some(adapter) = preferred_adapter {
        if let Ok(pair) = try_create_device(
            Some(adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            video_flags,
            feature_levels,
        ) {
            return Ok(pair);
        }
        warn!("Preferred DXGI adapter rejected VIDEO_SUPPORT; retrying without video flag");
        if let Ok(pair) = try_create_device(
            Some(adapter),
            D3D_DRIVER_TYPE_UNKNOWN,
            basic_flags,
            feature_levels,
        ) {
            return Ok(pair);
        }
    }

    // 2. Default hardware adapter with video support.
    if let Ok(pair) = try_create_device(None, D3D_DRIVER_TYPE_HARDWARE, video_flags, feature_levels)
    {
        return Ok(pair);
    }

    // 3. Default hardware adapter without video support (VMs / basic drivers / older iGPUs).
    warn!("Hardware D3D11 device rejected VIDEO_SUPPORT; falling back to BGRA-only D3D11");
    if let Ok(pair) = try_create_device(None, D3D_DRIVER_TYPE_HARDWARE, basic_flags, feature_levels)
    {
        return Ok(pair);
    }

    // 4. WARP software rasterizer fallback (headless / RDP / Microsoft Basic Display Adapter).
    warn!("Hardware D3D11 creation failed; falling back to WARP software adapter");
    try_create_device(None, D3D_DRIVER_TYPE_WARP, basic_flags, feature_levels)
        .map_err(|e| CaptureError::InitFailed(format!("D3D11CreateDevice (all tiers) failed: {e}")))
}
