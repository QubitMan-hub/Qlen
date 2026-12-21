#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(target_os = "windows")]
pub mod win;

use std::any::Any;
use std::sync::Arc;

use qlen_core::{ColorSpace, PixelFormat};
use thiserror::Error;

/// Capture backend errors.
#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("capture backend not yet implemented on this platform ({0})")]
    UnsupportedPlatform(&'static str),

    #[error("capture target not found: {0}")]
    TargetNotFound(String),

    #[error("capture initialization failed: {0}")]
    InitFailed(String),

    #[error("capture stream interrupted: {0}")]
    StreamInterrupted(String),

    #[error("capture timed out waiting for next frame")]
    Timeout,
}

pub type CaptureResult<T> = Result<T, CaptureError>;

/// Metadata describing an attached display/monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub refresh_hz: u32,
    pub is_primary: bool,
    pub is_hdr: bool,
    pub x: i32,
    pub y: i32,
}

/// Metadata describing a capturable top-level window (already filtered for UAC/IME/cloaked ghosts).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowInfo {
    pub id: u64,
    pub title: String,
    pub process_name: String,
    pub pid: u32,
    pub width: u32,
    pub height: u32,
}

/// What the user wants to record.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureTarget {
    PrimaryMonitor,
    MonitorId(String),
    WindowId(u64),
    Region {
        monitor_id: String,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

/// Configuration for starting a capture session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CaptureSessionConfig {
    pub target: CaptureTarget,
    pub fps: u32,
    pub capture_cursor: bool,
    pub draw_border: bool,
    pub hdr_mode: qlen_core::HdrMode,
}

impl Default for CaptureSessionConfig {
    fn default() -> Self {
        Self {
            target: CaptureTarget::PrimaryMonitor,
            fps: 60,
            capture_cursor: true,
            draw_border: false,
            hdr_mode: qlen_core::HdrMode::ToneMapSdr,
        }
    }
}

/// Platform-native zero-copy GPU texture handle or synthetic CPU buffer for tests.
///
/// On Windows this carries an `ID3D11Texture2D` + `ID3D11Device` inside `NativeGpu`.
/// On macOS this will carry an `IOSurface`; on Linux a PipeWire `DMA-BUF`.
pub enum FrameSurface {
    /// Opaque platform-native zero-copy GPU frame handle (zero PCIe readback).
    NativeGpu(Arc<dyn Any + Send + Sync>),
    /// CPU BGRA8 frame used strictly by cross-platform synthetic test harnesses.
    CpuBgra8 { data: Arc<[u8]>, stride: u32 },
}

impl std::fmt::Debug for FrameSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NativeGpu(_) => f.write_str("FrameSurface::NativeGpu(..)"),
            Self::CpuBgra8 { data, stride } => f
                .debug_struct("FrameSurface::CpuBgra8")
                .field("bytes", &data.len())
                .field("stride", stride)
                .finish(),
        }
    }
}

/// A single captured video frame delivered from the OS compositor.
#[derive(Debug)]
pub struct CapturedFrame {
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
    pub color_space: ColorSpace,
    /// Monotonic capture timestamp in microseconds.
    pub pts_us: i64,
    pub surface: FrameSurface,
}

/// Active capture stream yielding frames from the OS compositor.
pub trait CaptureStream: Send {
    /// Returns the actual stream dimensions `(width, height)`.
    fn dimensions(&self) -> (u32, u32);

    /// Waits up to `timeout_ms` for the next frame.
    fn next_frame(&mut self, timeout_ms: u32) -> CaptureResult<CapturedFrame>;

    /// Cleanly stops capture and releases all OS/GPU resources.
    fn stop(&mut self);
}

/// Cross-platform capture backend contract implemented per OS.
pub trait CaptureBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>>;
    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>>;
    fn start(&self, config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>>;
}

/// Cross-platform capture-excluded REC/Replay HUD overlay contract (ZergVOD Lesson #6).
pub trait OverlayHud: Send + Sync {
    fn set_visible(&self, visible: bool);
    fn set_status_text(&self, text: &str);
    /// Returns true if the OS confirmed the HUD surface is excluded from screen capture.
    fn is_excluded_from_capture(&self) -> bool;
}

/// Synthetic deterministic capture stream for cross-platform pipeline & benchmark testing.
pub struct SyntheticCaptureStream {
    width: u32,
    height: u32,
    fps: u32,
    frame_index: u64,
}

impl SyntheticCaptureStream {
    pub fn new(width: u32, height: u32, fps: u32) -> Self {
        Self {
            width: width.max(16),
            height: height.max(16),
            fps: fps.max(1),
            frame_index: 0,
        }
    }
}

impl CaptureStream for SyntheticCaptureStream {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn next_frame(&mut self, _timeout_ms: u32) -> CaptureResult<CapturedFrame> {
        let stride = self.width * 4;
        let mut buf = vec![0u8; (stride * self.height) as usize];
        let tint = ((self.frame_index * 7) % 255) as u8;
        for chunk in buf.as_chunks_mut::<4>().0 {
            chunk[0] = tint;
            chunk[1] = 255 - tint;
            chunk[2] = 64;
            chunk[3] = 255;
        }
        let pts_us = ((self.frame_index * 1_000_000) / u64::from(self.fps)) as i64;
        self.frame_index += 1;
        Ok(CapturedFrame {
            width: self.width,
            height: self.height,
            pixel_format: PixelFormat::Bgra8Unorm,
            color_space: ColorSpace::SdrRec709,
            pts_us,
            surface: FrameSurface::CpuBgra8 {
                data: Arc::from(buf),
                stride,
            },
        })
    }

    fn stop(&mut self) {}
}

/// Platform-specific stub/default backend selector (M1 fills Windows WGC; M4 fills macOS/Linux).
#[derive(Debug, Default)]
pub struct StubCaptureBackend;

impl CaptureBackend for StubCaptureBackend {
    fn name(&self) -> &'static str {
        #[cfg(target_os = "windows")]
        {
            "windows-wgc-stub"
        }
        #[cfg(target_os = "macos")]
        {
            "macos-screencapturekit-stub"
        }
        #[cfg(target_os = "linux")]
        {
            "linux-pipewire-stub"
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            "unsupported-os"
        }
    }

    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>> {
        Err(CaptureError::UnsupportedPlatform(std::env::consts::OS))
    }

    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>> {
        Err(CaptureError::UnsupportedPlatform(std::env::consts::OS))
    }

    fn start(&self, _config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>> {
        Err(CaptureError::UnsupportedPlatform(std::env::consts::OS))
    }
}

/// Returns the default native capture backend for the current OS.
pub fn default_backend() -> Box<dyn CaptureBackend> {
    #[cfg(target_os = "windows")]
    {
        Box::new(win::WinCaptureBackend)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(mac::MacCaptureBackend)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxCaptureBackend)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Box::new(StubCaptureBackend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_stream_produces_monotonic_frames() {
        let mut s = SyntheticCaptureStream::new(64, 36, 60);
        assert_eq!(s.dimensions(), (64, 36));
        let f0 = s.next_frame(100).expect("frame 0");
        let f1 = s.next_frame(100).expect("frame 1");
        assert_eq!(f0.pts_us, 0);
        assert!(f1.pts_us > f0.pts_us);
    }
}
