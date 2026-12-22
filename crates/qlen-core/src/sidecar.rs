use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::codec::VideoCodec;
use crate::config::atomic_write_json;
use crate::error::CoreResult;

/// Current `.qlen.json` sidecar schema version.
pub const CURRENT_SIDECAR_VERSION: u32 = 1;

/// What was captured. `Game` only appears in old sidecars.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum CaptureModeKind {
    #[default]
    Display,
    Window,
    Region,
    Game,
}

/// Kind of timeline marker dropped onto a recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum MarkerKind {
    #[default]
    Manual,
    Bookmark,
    Chapter,
}

/// Lightweight timeline marker dropped via `Alt+M` or `qlen mark` with zero capture overhead.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimelineMarker {
    pub t_ms: u64,
    pub kind: MarkerKind,
    pub label: Option<String>,
}

/// Versioned `<clip>.qlen.json` sidecar file stored alongside recordings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClipSidecar {
    pub version: u32,
    pub clip_file: String,
    pub created_unix_ms: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    pub capture_mode: CaptureModeKind,
    pub source_title: Option<String>,
    #[serde(default = "default_audio_tracks")]
    pub audio_tracks: u8,
    /// Track names in file order. Empty in sidecars written by v0.2.0 and older.
    #[serde(default)]
    pub audio_track_names: Vec<String>,
    pub markers: Vec<TimelineMarker>,
}

fn default_audio_tracks() -> u8 {
    1
}

impl ClipSidecar {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        clip_file: impl Into<String>,
        created_unix_ms: u64,
        duration_ms: u64,
        width: u32,
        height: u32,
        fps_num: u32,
        fps_den: u32,
        codec: VideoCodec,
        capture_mode: CaptureModeKind,
        source_title: Option<String>,
    ) -> Self {
        Self {
            version: CURRENT_SIDECAR_VERSION,
            clip_file: clip_file.into(),
            created_unix_ms,
            duration_ms,
            width,
            height,
            fps_num,
            fps_den,
            codec,
            capture_mode,
            source_title,
            audio_tracks: 1,
            audio_track_names: Vec::new(),
            markers: Vec::new(),
        }
    }

    /// Adds a manual (`Alt+M`) timeline marker while preserving chronological order.
    pub fn add_marker(&mut self, t_ms: u64, kind: MarkerKind, label: Option<String>) {
        self.markers.push(TimelineMarker { t_ms, kind, label });
        self.markers.sort_by_key(|m| m.t_ms);
    }

    /// Formats markers into YouTube-compatible `0:00` chapter lines.
    pub fn to_youtube_chapters(&self) -> String {
        let mut lines = Vec::new();
        let has_zero = self.markers.first().is_some_and(|m| m.t_ms < 1_000);
        if !has_zero {
            lines.push("0:00 Start".to_string());
        }
        for (idx, m) in self.markers.iter().enumerate() {
            let secs = m.t_ms / 1_000;
            let h = secs / 3600;
            let min = (secs % 3600) / 60;
            let s = secs % 60;
            let ts = if h > 0 {
                format!("{h}:{min:02}:{s:02}")
            } else {
                format!("{min}:{s:02}")
            };
            let label = m
                .label
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("Marker {}", idx + 1));
            lines.push(format!("{ts} {label}"));
        }
        lines.join("\n")
    }

    /// Saves the sidecar atomically via `.tmp` + fsync + rename.
    pub fn save_atomic(&self, path: &Path) -> CoreResult<()> {
        atomic_write_json(path, self)
    }

    /// Loads a sidecar from disk.
    pub fn load(path: &Path) -> CoreResult<Self> {
        let raw = fs::read_to_string(path)?;
        Ok(serde_json::from_str(&raw)?)
    }
}

/// Derives `<stem>.qlen.json` alongside a recording path (e.g. `clip.mp4` -> `clip.qlen.json`).
pub fn sidecar_path_for_clip(clip_path: &Path) -> PathBuf {
    let stem = clip_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("clip");
    let file_name = format!("{stem}.qlen.json");
    match clip_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.join(file_name),
        _ => PathBuf::from(file_name),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn sidecar_roundtrips_markers() {
        let dir = tempdir().expect("tempdir");
        let clip = dir.path().join("match_01.mp4");
        let sidecar_path = sidecar_path_for_clip(&clip);
        assert_eq!(
            sidecar_path.file_name().and_then(|n| n.to_str()),
            Some("match_01.qlen.json")
        );

        let mut game_sc = ClipSidecar::new(
            "match_01.mp4",
            1_700_000_000_000,
            120_000,
            1920,
            1080,
            60,
            1,
            VideoCodec::H264,
            CaptureModeKind::Game,
            Some("AnyGame".into()),
        );
        game_sc.add_marker(45_000, MarkerKind::Manual, Some("Big play".into()));
        game_sc.add_marker(12_000, MarkerKind::Manual, None);
        game_sc.save_atomic(&sidecar_path).expect("save sidecar");
        let loaded = ClipSidecar::load(&sidecar_path).expect("load sidecar");
        assert_eq!(loaded.version, CURRENT_SIDECAR_VERSION);
        assert_eq!(loaded.markers.len(), 2);
        assert_eq!(loaded.markers[0].t_ms, 12_000);
        assert_eq!(
            loaded.to_youtube_chapters(),
            "0:00 Start\n0:12 Marker 1\n0:45 Big play"
        );

        // A sidecar from an older version: no track names, and a field that is gone.
        let old = fs::read_to_string(&sidecar_path)
            .expect("read")
            .replace("\"audio_track_names\": [],", "\"cursor_log\": [],");
        fs::write(&sidecar_path, old).expect("write");
        let loaded = ClipSidecar::load(&sidecar_path).expect("load old sidecar");
        assert!(loaded.audio_track_names.is_empty());
        assert_eq!(loaded.markers.len(), 2);
    }
}
