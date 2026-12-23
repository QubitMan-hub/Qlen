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
    #[error("capture target not found: {0}")]
    TargetNotFound(String),

    #[error("{0}")]
    InitFailed(String),

    #[error("capture stream interrupted: {0}")]
    StreamInterrupted(String),

    #[error("capture timed out waiting for next frame")]
    Timeout,

    /// The user said no. Asking again, or going on by itself, would be wrong.
    #[error("{0}")]
    Declined(String),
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
    pub hdr_mode: qlen_core::HdrMode,
}

impl Default for CaptureSessionConfig {
    fn default() -> Self {
        Self {
            target: CaptureTarget::PrimaryMonitor,
            fps: 60,
            capture_cursor: true,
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
}

/// On Wayland the user picks a screen or window in a dialog of the desktop. Apps cannot choose.
pub fn desktop_picks_screen() -> bool {
    #[cfg(target_os = "linux")]
    {
        linux::is_wayland()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Makes that dialog appear again at the next start.
pub fn forget_picked_screen() {
    #[cfg(target_os = "linux")]
    linux::portal::forget_picked_screen();
}
