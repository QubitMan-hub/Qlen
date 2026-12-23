use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::codec::{HdrMode, VideoCodec};
use crate::error::CoreResult;

/// Current configuration schema version (corrupt configs reset directly to this).
pub const CURRENT_CONFIG_VERSION: u32 = 2;
/// The default of version 1, for every screen size and frame rate.
const OLD_DEFAULT_VIDEO_KBPS: u32 = 16_000;

const DEFAULT_REPLAY_MAX_RAM_MB: u32 = 1024;
/// The default up to v0.2.0. Too small for two minutes at the default quality.
const OLD_DEFAULT_REPLAY_MAX_RAM_MB: u32 = 160;

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum CaptureTargetConfig {
    /// Older configs call this `auto_active_game`. It always recorded the main display.
    #[default]
    #[serde(alias = "auto_active_game")]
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
    /// Disable microphone capture completely (preserves Bluetooth A2DP Hi-Fi).
    None,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioConfig {
    pub capture_game_track: bool,
    pub capture_comms_track: bool,
    pub capture_system_mix: bool,
    /// Optional app/process hint (e.g. "Discord") recorded on a dedicated Track 2 via process loopback.
    pub comms_app_hint: Option<String>,
    /// Optional app/process hint (e.g. "Spotify") excluded from Track 1 system audio (Windows 11+).
    pub excluded_app_hint: Option<String>,
    pub mic_mode: MicInputMode,
    pub mic_gate_enabled: bool,
    /// Optional 1-click pure-Rust RNNoise (`nnnoiseless`) mic cleanup (false = strict bypass).
    pub clean_mic_rnnoise: bool,
    pub mix_limiter_enabled: bool,
    pub xlr_auto_center: bool,
    /// Not used. Stays in the file because v0.2.0 and older cannot read a config without it.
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
#[serde(default)]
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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    /// Instant Replay is ON by default (0% CPU when idle/no target active).
    pub instant_replay_enabled: bool,
    pub replay_duration_secs: u32,
    /// Upper limit. The buffer only takes what the replay length and quality need.
    pub replay_max_ram_mb: u32,
    pub video_codec: VideoCodec,
    pub fps: u32,
    /// 0 picks one that suits the picture size, frame rate and codec: see `video_kbps`.
    pub video_bitrate_kbps: u32,
    pub keyframe_interval_secs: u32,
    pub hdr_mode: HdrMode,
    pub show_hud_pill: bool,
    pub capture_cursor: bool,
    pub capture_target: CaptureTargetConfig,
    pub output_dir: Option<PathBuf>,
    pub retention_max_gb: u32,
    pub launch_at_startup: bool,
    /// Set once the user either adds or dismisses the first-run Desktop shortcut prompt.
    pub desktop_shortcut_prompt_dismissed: bool,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: CURRENT_CONFIG_VERSION,
            instant_replay_enabled: true,
            replay_duration_secs: 120,
            replay_max_ram_mb: DEFAULT_REPLAY_MAX_RAM_MB,
            video_codec: VideoCodec::H264,
            fps: 60,
            video_bitrate_kbps: 0,
            keyframe_interval_secs: 2,
            hdr_mode: HdrMode::ToneMapSdr,
            show_hud_pill: true,
            capture_cursor: true,
            capture_target: CaptureTargetConfig::default(),
            output_dir: None,
            retention_max_gb: 50,
            launch_at_startup: false,
            desktop_shortcut_prompt_dismissed: false,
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
/// without executing legacy migrations.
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
            if cfg.version == 1 {
                if cfg.video_bitrate_kbps == OLD_DEFAULT_VIDEO_KBPS {
                    cfg.video_bitrate_kbps = 0;
                }
                if cfg.replay_max_ram_mb == OLD_DEFAULT_REPLAY_MAX_RAM_MB {
                    cfg.replay_max_ram_mb = DEFAULT_REPLAY_MAX_RAM_MB;
                }
                cfg.version = CURRENT_CONFIG_VERSION;
            }
            sanitize_config(&mut cfg);
            Ok(ConfigLoadOutcome::Loaded(cfg))
        }
        Err(err) => {
            let backup = path.with_extension("json.bak");
            let _ = fs::copy(path, &backup);
            warn!(
                path = %path.display(),
                backup = %backup.display(),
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

impl AppConfig {
    /// Video bitrate for a picture of this size: the user's own, or 20 Mbps for H.264 at 1080p60
    /// scaled to the picture (30 at 1440p60, 56 at 4K60). HEVC and AV1 look the same with a
    /// quarter less.
    pub fn video_kbps(&self, codec: VideoCodec, width: u32, height: u32) -> u32 {
        if self.video_bitrate_kbps != 0 {
            return self.video_bitrate_kbps.clamp(1_000, 120_000);
        }
        // Larger and faster pictures repeat more, so they need less per pixel.
        let size = (f64::from(width) * f64::from(height) / (1920.0 * 1080.0)).powf(0.75);
        let speed = (f64::from(self.fps) / 60.0).sqrt();
        let base = if codec == VideoCodec::H264 {
            20_000.0
        } else {
            15_000.0
        };
        ((base * size * speed) as u32).clamp(4_000, 120_000)
    }
}

/// Brings every value into the range the recorder supports. For configs from disk and from the UI.
pub fn sanitize_config(cfg: &mut AppConfig) {
    cfg.fps = cfg.fps.clamp(15, 240);
    cfg.replay_duration_secs = cfg.replay_duration_secs.clamp(5, 600);
    cfg.replay_max_ram_mb = cfg.replay_max_ram_mb.clamp(32, 2048);
    if cfg.video_bitrate_kbps != 0 {
        cfg.video_bitrate_kbps = cfg.video_bitrate_kbps.clamp(1_000, 120_000);
    }
    cfg.keyframe_interval_secs = cfg.keyframe_interval_secs.clamp(1, 5);
}

/// Writes any JSON payload atomically via `<file>.tmp` + `sync_all()` + rename.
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

    #[cfg(target_os = "windows")]
    #[test]
    fn a_locked_new_file_never_costs_the_old_one() {
        use std::os::windows::fs::OpenOptionsExt;
        const FILE_SHARE_READ: u32 = 1;
        let dir = tempdir().expect("tempdir");
        let (new, old) = (dir.path().join("new.json"), dir.path().join("old.json"));
        fs::write(&new, "new").expect("new");
        fs::write(&old, "old").expect("old");
        let scanner = fs::OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ)
            .open(&new)
            .expect("lock");
        assert!(atomic_rename_with_retry(&new, &old).is_err());
        assert_eq!(fs::read_to_string(&old).expect("still there"), "old");
        drop(scanner);
        atomic_rename_with_retry(&new, &old).expect("free again");
        assert_eq!(fs::read_to_string(&old).expect("replaced"), "new");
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

        assert_eq!(
            fs::read_to_string(dir.path().join("config.json.bak")).expect("backup"),
            "{ not valid json !!!",
            "the user's settings are kept for repair"
        );

        // Subsequent load must succeed cleanly.
        let second = load_or_init_config(&path).expect("reload");
        assert!(matches!(second, ConfigLoadOutcome::Loaded(_)));
    }

    #[test]
    fn configs_of_older_versions_load_and_get_the_new_defaults() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let load = |json: &str| {
            fs::write(&path, json).expect("write");
            match load_or_init_config(&path).expect("load") {
                ConfigLoadOutcome::Loaded(cfg) => cfg,
                other => panic!("expected Loaded, got {other:?}"),
            }
        };
        let cfg = load(
            r#"{"version":1,"capture_target":{"mode":"auto_active_game"},"fps":30,
                "replay_storage":"ram","replay_max_ram_mb":160,"video_bitrate_kbps":16000}"#,
        );
        assert_eq!(cfg.version, CURRENT_CONFIG_VERSION);
        assert_eq!(cfg.capture_target, CaptureTargetConfig::PrimaryMonitor);
        assert_eq!(cfg.fps, 30);
        assert_eq!(cfg.replay_max_ram_mb, 1024);
        assert_eq!(
            cfg.video_bitrate_kbps, 0,
            "the old default becomes automatic"
        );

        // A value the user chose stays, also when it equals the old default in a new config.
        let chosen = load(r#"{"version":1,"video_bitrate_kbps":25000}"#);
        assert_eq!(chosen.video_bitrate_kbps, 25_000);
        let new = load(r#"{"version":2,"video_bitrate_kbps":16000,"replay_max_ram_mb":160}"#);
        assert_eq!(new.video_bitrate_kbps, 16_000);
        assert_eq!(new.replay_max_ram_mb, 160);
    }

    #[test]
    fn automatic_bitrate_follows_size_speed_and_codec() {
        let mut cfg = AppConfig::default();
        let mbps = |cfg: &AppConfig, codec, w, h| cfg.video_kbps(codec, w, h) / 1_000;
        assert_eq!(mbps(&cfg, VideoCodec::H264, 1920, 1080), 20);
        assert_eq!(mbps(&cfg, VideoCodec::Hevc, 1920, 1080), 15);
        assert_eq!(mbps(&cfg, VideoCodec::H264, 2560, 1440), 30);
        assert_eq!(mbps(&cfg, VideoCodec::H264, 3840, 2160), 56);
        cfg.fps = 120;
        assert_eq!(mbps(&cfg, VideoCodec::H264, 1920, 1080), 28);
        cfg.video_bitrate_kbps = 8_000;
        assert_eq!(mbps(&cfg, VideoCodec::H264, 3840, 2160), 8);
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
