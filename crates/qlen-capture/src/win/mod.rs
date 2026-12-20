pub mod d3d;
pub mod monitors;
pub mod wgc;
pub mod windows;

use ::windows::Win32::Foundation::HWND;
use ::windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};
use ::windows::Win32::UI::WindowsAndMessaging::{SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE};

use crate::{
    CaptureBackend, CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, MonitorInfo,
    WindowInfo,
};

/// Optional source crop rectangle in pixels (for screen region capture).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CropRect {
    pub x: u32,
    pub y: u32,
    pub width: u32,
    pub height: u32,
}

/// Zero-copy Windows GPU frame passed directly from `qlen-capture` to `qlen-encode`.
pub struct WinGpuFrame {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub texture: ID3D11Texture2D,
    pub crop_rect: Option<CropRect>,
}

// SAFETY: `ID3D11Device` is created with `ID3D10Multithread::SetMultithreadProtected(true)`.
unsafe impl Send for WinGpuFrame {}
unsafe impl Sync for WinGpuFrame {}

/// Production Windows Graphics Capture backend (WGC + D3D11 zero-copy).
#[derive(Debug, Default)]
pub struct WinCaptureBackend;

impl CaptureBackend for WinCaptureBackend {
    fn name(&self) -> &'static str {
        "windows-wgc-d3d11"
    }

    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>> {
        Ok(monitors::enumerate_monitors_with_handles()?
            .into_iter()
            .map(|m| m.info)
            .collect())
    }

    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>> {
        windows::enumerate_real_windows()
    }

    fn start(&self, config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>> {
        let stream = wgc::WgcCaptureStream::start(config)?;
        Ok(Box::new(stream))
    }
}

/// Excludes an on-screen HUD HWND from screen capture (ZergVOD Lesson #6).
pub fn exclude_hwnd_from_capture(hwnd_raw: isize) -> CaptureResult<()> {
    let hwnd = HWND(hwnd_raw as *mut core::ffi::c_void);
    unsafe {
        SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)
            .map_err(|e| CaptureError::InitFailed(format!("SetWindowDisplayAffinity failed: {e}")))
    }
}
