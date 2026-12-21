pub mod displays;
pub mod pipewire;
pub mod portal;
pub mod x11;

pub use portal::{LinuxGpuFrame, PortalRestoreTokenStore};

use crate::{
    CaptureBackend, CaptureResult, CaptureSessionConfig, CaptureStream, MonitorInfo, WindowInfo,
};

/// Native Linux Wayland (`xdg-desktop-portal` + PipeWire DMA-BUF) & X11 (`x11rb`) backend.
/// Keeps `qlen-daemon` completely free of GTK/WebKit dependencies.
#[derive(Debug, Default)]
pub struct LinuxCaptureBackend;

impl CaptureBackend for LinuxCaptureBackend {
    fn name(&self) -> &'static str {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "linux-wayland-pipewire-dmabuf"
        } else {
            "linux-x11-drm"
        }
    }

    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>> {
        displays::enumerate_linux_monitors()
    }

    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>> {
        displays::enumerate_linux_windows()
    }

    fn start(&self, config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>> {
        let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
        if is_wayland {
            match portal::open_screencast_session(&config.target, config.capture_cursor)
                .and_then(pipewire::PipeWireVideoStream::start)
            {
                Ok(stream) => return Ok(Box::new(stream)),
                Err(portal_err) => {
                    // Only fall back to X11 if DISPLAY is explicitly available and portal isn't reachable.
                    if std::env::var_os("DISPLAY").is_some() {
                        if let Ok(x_stream) = x11::X11CaptureStream::start(config) {
                            return Ok(Box::new(x_stream));
                        }
                    }
                    return Err(portal_err);
                }
            }
        }

        // X11 session: capture natively via X11 (`x11rb`), falling back to portal if DISPLAY is absent.
        match x11::X11CaptureStream::start(config.clone()) {
            Ok(stream) => Ok(Box::new(stream)),
            Err(x_err) => {
                if let Ok(pw) =
                    portal::open_screencast_session(&config.target, config.capture_cursor)
                        .and_then(pipewire::PipeWireVideoStream::start)
                {
                    return Ok(Box::new(pw));
                }
                Err(x_err)
            }
        }
    }
}
