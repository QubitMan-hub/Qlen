use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};

use qlen_core::atomic_write_json;
use serde::{Deserialize, Serialize};

/// Zero-copy Linux DMA-BUF GPU frame handle passed from PipeWire or `qlen-kms-helper` to VA-API/NVENC.
pub struct LinuxGpuFrame {
    pub dmabuf_fd: Option<OwnedFd>,
    pub width: u32,
    pub height: u32,
    pub fourcc: u32,
    pub modifier: u64,
    pub stride: u32,
}

/// Persisted `xdg-desktop-portal` ScreenCast restore token (`persist_mode = 2`) so Wayland
/// users are never nagged with repeated permission dialogs on background Instant Replay startup.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PortalRestoreTokenStore {
    pub persist_mode: u32,
    pub restore_token: Option<String>,
}

impl PortalRestoreTokenStore {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(std::env::temp_dir);
        base.join("qlen").join("portal_restore_token.json")
    }

    pub fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or(Self {
                persist_mode: 2,
                restore_token: None,
            })
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        atomic_write_json(path, self).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn persists_portal_restore_token_atomically() {
        let dir = std::env::temp_dir().join(format!("qlen_portal_test_{}", std::process::id()));
        let _ = fs::create_dir_all(&dir);
        let path = dir.join("portal_restore_token.json");
        let _ = fs::remove_file(&path);

        let initial = PortalRestoreTokenStore::load(&path);
        assert_eq!(initial.persist_mode, 2);
        assert!(initial.restore_token.is_none());

        let updated = PortalRestoreTokenStore {
            persist_mode: 2,
            restore_token: Some("tok-wayland-abc123".into()),
        };
        updated.save(&path).expect("save portal restore token");

        let reloaded = PortalRestoreTokenStore::load(&path);
        assert_eq!(
            reloaded.restore_token.as_deref(),
            Some("tok-wayland-abc123")
        );
        let _ = fs::remove_dir_all(&dir);
    }
}
