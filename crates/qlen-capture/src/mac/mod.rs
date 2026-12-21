pub mod displays;
pub mod sck;

pub use sck::{
    has_screen_capture_permission, request_screen_capture_permission, MacGpuFrame,
    MacSckAudioChunk, MacSckAudioTap,
};

use crate::{
    CaptureBackend, CaptureResult, CaptureSessionConfig, CaptureStream, MonitorInfo, WindowInfo,
};

/// Native macOS 13+ capture backend (CoreGraphics + ScreenCaptureKit / CVPixelBuffer IOSurface).
#[derive(Debug, Default)]
pub struct MacCaptureBackend;

impl CaptureBackend for MacCaptureBackend {
    fn name(&self) -> &'static str {
        "macos-screencapturekit-iosurface"
    }

    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>> {
        displays::enumerate_macos_monitors()
    }

    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>> {
        displays::enumerate_macos_windows()
    }

    fn start(&self, config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>> {
        let stream = sck::MacCaptureStream::start(config)?;
        Ok(Box::new(stream))
    }
}
