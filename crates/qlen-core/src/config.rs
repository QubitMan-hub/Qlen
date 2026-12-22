use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::codec::{HdrMode, VideoCodec};
use crate::error::CoreResult;

/// Current configuration schema version (Lesson #21: corrupt configs reset directly to this).
pub const CURRENT_CONFIG_VERSION: u32 = 1;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CaptureTargetConfig {
    #[default]
    AutoActiveGame,
    PrimaryMonitor,
    Monitor {
        id: String,
    },
    Window {
        title_hint: String,
    },
    Region {
        monitor_id: String,
        x: i32,
        y: i32,
        width: u32,
        height: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MicInputMode {
    /// Capture default microphone unless it shares a Bluetooth HFP endpoint with playback.
    #[default]
    AutoSafe,
    /// Capture a specific named/ID device.
    Specific(String),
    /// Disable microphone capture completely (Lesson #16: preserves Bluetooth A2DP Hi-Fi).
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub capture_game_track: bool,
    pub capture_comms_track: bool,
    pub capture_system_mix: bool,
    /// Optional app/process hint (e.g. "Discord") recorded on a dedicated Track 2 via process loopback.
    #[serde(default)]
    pub comms_app_hint: Option<String>,
    /// Optional app/process hint (e.g. "Spotify") excluded from Track 1 system audio (Windows 11+).
    #[serde(default)]
    pub excluded_app_hint: Option<String>,
    pub mic_mode: MicInputMode,
    pub mic_gate_enabled: bool,
    /// Optional 1-click pure-Rust RNNoise (`nnnoiseless`) mic cleanup (Stage 2 #7; false = strict bypass).
    #[serde(default)]
    pub clean_mic_rnnoise: bool,
    pub mix_limiter_enabled: bool,
    pub xlr_auto_center: bool,
    pub sample_rate_hz: u32,
    pub bitrate_kbps: u32,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            capture_game_track: true,
            capture_comms_track: true,
            capture_system_mix: true,
            comms_app_hint: None,
            excluded_app_hint: None,
            mic_mode: MicInputMode::AutoSafe,
            mic_gate_enabled: true,
            clean_mic_rnnoise: false,
            mix_limiter_enabled: true,
            xlr_auto_center: true,
            sample_rate_hz: 48_000,
            bitrate_kbps: 192,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub save_replay: String,
    pub toggle_record: String,
    pub add_bookmark: String,
    pub combat_modifier_tolerance: bool,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        Self {
            save_replay: "Alt+F10".to_string(),
            toggle_record: "Alt+F9".to_string(),
            add_bookmark: "Alt+M".to_string(),
            combat_modifier_tolerance: true,
        }
    }
}

/// Replay buffer backing storage (Stage 1 #3: RAM default with 0 SSD wear, optional bounded disk ring).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "backend", rename_all = "snake_case")]
pub enum ReplayStorageMode {
    #[default]
    Ram,
    Disk {
        max_mb: u32,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    pub version: u32,
    /// Lesson #19: Instant Replay is ON by default (0% CPU when idle/no target active).
    pub instant_replay_enabled: bool,
    pub replay_duration_secs: u32,
    pub replay_max_ram_mb: u32,
    #[serde(default)]
    pub replay_storage: ReplayStorageMode,
    pub video_codec: VideoCodec,
    pub fps: u32,
    pub video_bitrate_kbps: u32,
    pub keyframe_interval_secs: u32,
    pub hdr_mode: HdrMode,
    pub show_hud_pill: bool,
    pub capture_cursor: bool,
    pub capture_target: CaptureTargetConfig,
    pub output_dir: Option<PathBuf>,
    pub retention_max_gb: u32,
    #[serde(default)]
    pub launch_at_startup: bool,
    /// Set once the user either adds or dismisses the first-run Desktop shortcut prompt.
    #[serde(default)]
    pub desktop_shortcut_prompt_dismissed: bool,
    /// Persisted Linux Wayland `xdg-desktop-portal` ScreenCast restore token (`persist_mode = 2`).
    #[serde(default)]
    pub portal_restore_token: Option<String>,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CURRENT_CONFIG_VERSION,
            instant_replay_enabled: true,
            replay_duration_secs: 120,
            replay_max_ram_mb: 160,
            replay_storage: ReplayStorageMode::Ram,
            video_codec: VideoCodec::H264,
            fps: 60,
            video_bitrate_kbps: 16_000,
            keyframe_interval_secs: 2,
            hdr_mode: HdrMode::ToneMapSdr,
            show_hud_pill: true,
            capture_cursor: true,
            capture_target: CaptureTargetConfig::default(),
            output_dir: None,
            retention_max_gb: 50,
            launch_at_startup: false,
            desktop_shortcut_prompt_dismissed: false,
            portal_restore_token: None,
            audio: AudioConfig::default(),
            hotkeys: HotkeyConfig::default(),
        }
    }
}

/// Returns the user-private roaming config directory (`%APPDATA%\Qlen` on Windows,
/// `~/Library/Application Support/Qlen` on macOS, `$XDG_CONFIG_HOME/qlen` on Linux).
pub fn default_config_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(appdata) = std::env::var_os("APPDATA") {
            return PathBuf::from(appdata).join("Qlen");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Qlen");
        }
    }
    resolve_unix_config_dir(
        std::env::var_os("XDG_CONFIG_HOME").as_deref(),
        std::env::var_os("HOME")
            .or_else(|| std::env::var_os("USERPROFILE"))
            .as_deref(),
    )
}

/// Resolves the Linux/Unix config directory honoring `$XDG_CONFIG_HOME/qlen` before `$HOME/.config/qlen`.
pub fn resolve_unix_config_dir(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> PathBuf {
    if let Some(xdg) = xdg_config_home.filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("qlen");
    }
    home.filter(|s| !s.is_empty())
        .map(|h| PathBuf::from(h).join(".config").join("qlen"))
        .unwrap_or_else(|| std::env::temp_dir().join("qlen"))
}

/// Returns the user-private local app-data directory for WebView2 data & IPC discovery files
/// (`%LOCALAPPDATA%\Qlen` on Windows, `~/Library/Application Support/Qlen` on macOS,
/// `$XDG_RUNTIME_DIR/qlen` or `$XDG_STATE_HOME/qlen` on Linux).
pub fn default_local_data_dir() -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("Qlen");
        }
    }
    #[cfg(target_os = "macos")]
    {
        if let Some(home) = std::env::var_os("HOME") {
            return PathBuf::from(home)
                .join("Library")
                .join("Application Support")
                .join("Qlen");
        }
    }
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
        return PathBuf::from(rt).join("qlen");
    }
    if let Some(state) = std::env::var_os("XDG_STATE_HOME") {
        return PathBuf::from(state).join("qlen");
    }
    default_config_dir()
}

pub fn default_config_path() -> PathBuf {
    default_config_dir().join("config.json")
}

pub fn default_clips_dir() -> PathBuf {
    let home = std::env::var_os("USERPROFILE")
        .or_else(|| std::env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    #[cfg(target_os = "macos")]
    {
        home.join("Movies").join("Qlen")
    }
    #[cfg(not(target_os = "macos"))]
    {
        home.join("Videos").join("Qlen")
    }
}

/// Outcome of loading configuration from disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigLoadOutcome {
    Loaded(AppConfig),
    CreatedDefault(AppConfig),
    ResetFromCorrupt { config: AppConfig, reason: String },
}

impl ConfigLoadOutcome {
    pub fn into_config(self) -> AppConfig {
        match self {
            Self::Loaded(c)
            | Self::CreatedDefault(c)
            | Self::ResetFromCorrupt { config: c, .. } => c,
        }
    }
}

/// Loads `AppConfig` atomically, resetting corrupt files cleanly to `CURRENT_CONFIG_VERSION`
/// without executing legacy migrations (ZergVOD Lesson #21).
pub fn load_or_init_config(path: &Path) -> CoreResult<ConfigLoadOutcome> {
    if !path.exists() {
        let cfg = AppConfig::default();
        save_config_atomic(path, &cfg)?;
        return Ok(ConfigLoadOutcome::CreatedDefault(cfg));
    }

    let raw = fs::read_to_string(path)?;
    let trimmed = raw.strip_prefix('\u{feff}').unwrap_or(&raw);
    match serde_json::from_str::<AppConfig>(trimmed) {
        Ok(mut cfg) => {
            if cfg.version == 0 || cfg.version > CURRENT_CONFIG_VERSION {
                warn!(
                    found_version = cfg.version,
                    current = CURRENT_CONFIG_VERSION,
                    "Unexpected config version; clamping to current schema"
                );
                cfg.version = CURRENT_CONFIG_VERSION;
            }
            sanitize_config(&mut cfg);
            Ok(ConfigLoadOutcome::Loaded(cfg))
        }
        Err(err) => {
            warn!(
                path = %path.display(),
                error = %err,
                "Config JSON corrupt; resetting cleanly to CurrentVersion"
            );
            let cfg = AppConfig::default();
            save_config_atomic(path, &cfg)?;
            Ok(ConfigLoadOutcome::ResetFromCorrupt {
                config: cfg,
                reason: err.to_string(),
            })
        }
    }
}

fn sanitize_config(cfg: &mut AppConfig) {
    cfg.fps = cfg.fps.clamp(15, 240);
    cfg.replay_duration_secs = cfg.replay_duration_secs.clamp(5, 600);
    cfg.replay_max_ram_mb = cfg.replay_max_ram_mb.clamp(32, 2048);
    cfg.video_bitrate_kbps = cfg.video_bitrate_kbps.clamp(1_000, 120_000);
    cfg.keyframe_interval_secs = cfg.keyframe_interval_secs.clamp(1, 5);
}

/// Writes any JSON payload atomically via `<file>.tmp` + `sync_all()` + rename (Lesson #21).
pub fn atomic_write_json<T: Serialize>(path: &Path, value: &T) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let bytes = serde_json::to_vec_pretty(value)?;
    atomic_write_bytes(path, &bytes)
}

/// Atomically renames `src` over `dst` with brief exponential backoff to survive
/// transient Windows Defender / OneDrive / Search Indexer file locks without losing data.
pub fn atomic_rename_with_retry(src: &Path, dst: &Path) -> std::io::Result<()> {
    let mut last_err = None;
    for attempt in 0..6u32 {
        match fs::rename(src, dst) {
            Ok(()) => return Ok(()),
            Err(err) => {
                // On older Windows/filesystems where rename over existing fails, retry after brief wait.
                if attempt >= 2 && dst.exists() {
                    let _ = fs::remove_file(dst);
                    if fs::rename(src, dst).is_ok() {
                        return Ok(());
                    }
                }
                last_err = Some(err);
                std::thread::sleep(std::time::Duration::from_millis(35 * (attempt as u64 + 1)));
            }
        }
    }
    Err(last_err.unwrap_or_else(|| std::io::Error::other("atomic rename failed")))
}

/// Writes raw bytes atomically via a sibling `.tmp` file, fsync, and retry-hardened rename.
pub fn atomic_write_bytes(path: &Path, data: &[u8]) -> CoreResult<()> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            fs::create_dir_all(parent)?;
        }
    }

    let tmp_path = tmp_path_for(path);
    {
        let mut f = File::create(&tmp_path)?;
        f.write_all(data)?;
        f.sync_all()?;
    }

    if let Err(err) = atomic_rename_with_retry(&tmp_path, path) {
        let _ = fs::remove_file(&tmp_path);
        return Err(err.into());
    }
    Ok(())
}

pub fn save_config_atomic(path: &Path, cfg: &AppConfig) -> CoreResult<()> {
    atomic_write_json(path, cfg)
}

fn tmp_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".tmp");
    PathBuf::from(os)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn creates_default_config_with_instant_replay_and_h264() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");

        let outcome = load_or_init_config(&path).expect("init config");
        match outcome {
            ConfigLoadOutcome::CreatedDefault(cfg) => {
                assert_eq!(cfg.version, CURRENT_CONFIG_VERSION);
                assert!(cfg.instant_replay_enabled);
                assert_eq!(cfg.video_codec, VideoCodec::H264);
                assert_eq!(cfg.hdr_mode, HdrMode::ToneMapSdr);
            }
            other => panic!("expected CreatedDefault, got {other:?}"),
        }
        assert!(path.exists());
        assert!(!tmp_path_for(&path).exists());
    }

    #[test]
    fn corrupt_json_resets_cleanly_to_current_version() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        fs::write(&path, "{ not valid json !!!").expect("write corrupt");

        let outcome = load_or_init_config(&path).expect("recover config");
        match outcome {
            ConfigLoadOutcome::ResetFromCorrupt { config, .. } => {
                assert_eq!(config.version, CURRENT_CONFIG_VERSION);
                assert!(config.instant_replay_enabled);
            }
            other => panic!("expected ResetFromCorrupt, got {other:?}"),
        }

        // Subsequent load must succeed cleanly.
        let second = load_or_init_config(&path).expect("reload");
        assert!(matches!(second, ConfigLoadOutcome::Loaded(_)));
    }

    #[test]
    fn honors_xdg_config_home_before_home_dot_config() {
        let xdg = resolve_unix_config_dir(
            Some(std::ffi::OsStr::new("/custom/xdg")),
            Some(std::ffi::OsStr::new("/home/alex")),
        );
        assert_eq!(xdg, PathBuf::from("/custom/xdg").join("qlen"));

        let fallback = resolve_unix_config_dir(None, Some(std::ffi::OsStr::new("/home/alex")));
        assert_eq!(
            fallback,
            PathBuf::from("/home/alex").join(".config").join("qlen")
        );
    }
}
