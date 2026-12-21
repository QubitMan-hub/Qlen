pub mod displays;
pub mod portal;

pub use portal::{LinuxGpuFrame, PortalRestoreTokenStore};

use crate::{
    CaptureBackend, CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, MonitorInfo,
    WindowInfo,
};

/// Native Linux Wayland (`xdg-desktop-portal` + PipeWire DMA-BUF) & optional DRM/KMS backend.
/// Keeps `qlen-daemon` completely free of GTK/WebKit dependencies.
#[derive(Debug, Default)]
pub struct LinuxCaptureBackend;

impl CaptureBackend for LinuxCaptureBackend {
    fn name(&self) -> &'static str {
        if std::env::var_os("WAYLAND_DISPLAY").is_some() {
            "linux-wayland-pipewire-dmabuf"
        } else {
            "linux-drm-kms-x11"
        }
    }

    fn enumerate_monitors(&self) -> CaptureResult<Vec<MonitorInfo>> {
        displays::enumerate_linux_monitors()
    }

    fn enumerate_windows(&self) -> CaptureResult<Vec<WindowInfo>> {
        // On Wayland, individual window selection is handled interactively by xdg-desktop-portal
        // ScreenCast with persisted restore tokens (`persist_mode = 2`).
        Ok(Vec::new())
    }

    fn start(&self, _config: CaptureSessionConfig) -> CaptureResult<Box<dyn CaptureStream>> {
        let token_path = PortalRestoreTokenStore::default_path();
        let store = PortalRestoreTokenStore::load(&token_path);
        let hint = if store.restore_token.is_some() {
            "found persisted xdg-desktop-portal restore token; connect to PipeWire session on interactive desktop"
        } else {
            "no active Wayland PipeWire / qlen-kms-helper display session detected"
        };
        Err(CaptureError::InitFailed(format!(
            "Linux live capture requires an active PipeWire desktop portal session or qlen-kms-helper ({hint})"
        )))
    }
}
