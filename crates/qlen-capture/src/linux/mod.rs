pub mod displays;
pub mod pipewire;
pub mod portal;
pub mod x11;

use crate::{
    CaptureBackend, CaptureResult, CaptureSessionConfig, CaptureStream, MonitorInfo, WindowInfo,
};

/// On Wayland, only the desktop itself can show the user what may be recorded.
pub fn is_wayland() -> bool {
    std::env::var_os("WAYLAND_DISPLAY").is_some()
}

/// Native Linux Wayland (`xdg-desktop-portal` + PipeWire) & X11 (`x11rb`) backend.
/// Keeps `qlen-daemon` completely free of GTK/WebKit dependencies.
#[derive(Debug, Default)]
pub struct LinuxCaptureBackend;

impl CaptureBackend for LinuxCaptureBackend {
    fn name(&self) -> &'static str {
        if is_wayland() {
            "linux-wayland-pipewire"
        } else {
            "linux-x11"
        }
    }

    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>> {
        displays::enumerate_linux_monitors()
    }

    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>> {
        displays::enumerate_linux_windows()
    }

    fn start(&self, config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>> {
        // X11 only shows a black screen in a Wayland session, so there is no way around the portal.
        if is_wayland() {
            let portal = portal::open_screencast_session(config.capture_cursor)?;
            return Ok(Box::new(pipewire::PipeWireVideoStream::start(
                portal, config.fps,
            )?));
        }
        Ok(Box::new(x11::X11CaptureStream::start(config)?))
    }
}
