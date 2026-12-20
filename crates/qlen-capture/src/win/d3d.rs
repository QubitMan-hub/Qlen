use windows::core::Interface;
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_SDK_VERSION,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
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
    let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;

    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            windows::Win32::Foundation::HMODULE::default(),
            flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            None,
            Some(&mut context),
        )
        .map_err(|e| CaptureError::InitFailed(format!("D3D11CreateDevice failed: {e}")))?;
    }

    let device = device.ok_or_else(|| CaptureError::InitFailed("null D3D11Device".into()))?;
    let context =
        context.ok_or_else(|| CaptureError::InitFailed("null D3D11DeviceContext".into()))?;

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
