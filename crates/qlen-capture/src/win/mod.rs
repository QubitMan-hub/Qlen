pub mod d3d;
pub mod monitors;
pub mod wgc;
pub mod windows;

use ::windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};

use crate::{
    CaptureBackend, CaptureResult, CaptureSessionConfig, CaptureStream, MonitorInfo, WindowInfo,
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
