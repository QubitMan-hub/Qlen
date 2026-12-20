use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("duration must be greater than zero")]
    ZeroDuration,

    #[error("export failed: {0}")]
    Failed(String),
}

pub type ExportResult<T> = Result<T, ExportError>;

/// 1-click export target presets (Lesson #26: Lossless-first + Discord 10/50/500 MB + YouTube).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportPreset {
    Discord10Mb,
    Discord50Mb,
    Discord500Mb,
    Original,
    YouTube,
}

impl ExportPreset {
    /// Target maximum output size in bytes (leaving safety headroom for MP4 container overhead).
    pub fn target_max_bytes(self) -> Option<u64> {
        match self {
            Self::Discord10Mb => Some(9_600_000), // safely under 10 MiB / 10 MB Discord free limit
            Self::Discord50Mb => Some(48_500_000), // safely under 50 MB Nitro Basic limit
            Self::Discord500Mb => Some(490_000_000), // safely under 500 MB Nitro limit
            Self::Original | Self::YouTube => None,
        }
    }
}

/// Output of the smart bitrate planner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportPlan {
    /// Source already fits target size or Original/YouTube mode -> instant lossless stream copy!
    LosslessStreamCopy,
    /// Transcode with hardware encoder to hit target file size cleanly.
    HardwareTranscode {
        video_bitrate_kbps: u32,
        audio_bitrate_kbps: u32,
        target_height: Option<u32>,
    },
}

/// Plans optimal lossless-first or target-size hardware transcode settings (Lesson #26).
pub fn plan_export(
    preset: ExportPreset,
    source_bytes: u64,
    duration_secs: f64,
    source_height: u32,
) -> ExportResult<ExportPlan> {
    if !duration_secs.is_finite() || duration_secs <= 0.0 {
        return Err(ExportError::ZeroDuration);
    }

    let Some(max_bytes) = preset.target_max_bytes() else {
        return Ok(ExportPlan::LosslessStreamCopy);
    };

    if source_bytes > 0 && source_bytes <= max_bytes {
        return Ok(ExportPlan::LosslessStreamCopy);
    }

    // Reserve 2.5% for MP4 muxing overhead.
    let usable_bits = (max_bytes as f64) * 8.0 * 0.975;
    let total_kbps = (usable_bits / duration_secs / 1_000.0).max(200.0);

    let audio_bitrate_kbps: u32 = if total_kbps >= 1_500.0 {
        128
    } else if total_kbps >= 600.0 {
        96
    } else {
        64
    };

    let video_bitrate_kbps = ((total_kbps as u32).saturating_sub(audio_bitrate_kbps)).max(150);

    // Downscale gracefully only when bits-per-pixel would look blocky at native resolution.
    let target_height = if video_bitrate_kbps < 1_200 && source_height > 720 {
        Some(720)
    } else if video_bitrate_kbps < 500 && source_height > 480 {
        Some(480)
    } else {
        None
    };

    Ok(ExportPlan::HardwareTranscode {
        video_bitrate_kbps,
        audio_bitrate_kbps,
        target_height,
    })
}

/// Formats YouTube `0:00` chapter timestamps cleanly from sorted `(timestamp_secs, label)` entries.
pub fn format_youtube_chapters(markers: &[(u64, String)]) -> String {
    let mut lines = Vec::new();
    let has_zero = markers.first().is_some_and(|(s, _)| *s == 0);
    if !has_zero {
        lines.push("0:00 Start".to_string());
    }
    for (secs, label) in markers {
        let h = secs / 3600;
        let m = (secs % 3600) / 60;
        let s = secs % 60;
        let ts = if h > 0 {
            format!("{h}:{m:02}:{s:02}")
        } else {
            format!("{m}:{s:02}")
        };
        let clean_label = label.trim();
        let text = if clean_label.is_empty() {
            "Highlight"
        } else {
            clean_label
        };
        lines.push(format!("{ts} {text}"));
    }
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uses_lossless_copy_whenever_source_fits_discord_limit() {
        let plan = plan_export(ExportPreset::Discord10Mb, 7_500_000, 30.0, 1080).expect("plan");
        assert_eq!(plan, ExportPlan::LosslessStreamCopy);
    }

    #[test]
    fn calculates_safe_bitrate_for_60s_10mb_discord_clip() {
        let plan = plan_export(ExportPreset::Discord10Mb, 80_000_000, 60.0, 1080).expect("plan");
        match plan {
            ExportPlan::HardwareTranscode {
                video_bitrate_kbps,
                audio_bitrate_kbps,
                target_height,
            } => {
                // 9.6 MB * 8 * 0.975 / 60s ~= 1248 kbps total
                let estimated_bytes =
                    u64::from(video_bitrate_kbps + audio_bitrate_kbps) * 1_000 * 60 / 8;
                assert!(estimated_bytes < 9_600_000);
                assert_eq!(audio_bitrate_kbps, 96);
                assert_eq!(target_height, Some(720));
            }
            ExportPlan::LosslessStreamCopy => panic!("expected HardwareTranscode"),
        }
    }

    #[test]
    fn formats_youtube_chapters_with_leading_zero_timestamp() {
        let out = format_youtube_chapters(&[(42, "Clutch play".into()), (135, "Ending".into())]);
        assert_eq!(out, "0:00 Start\n0:42 Clutch play\n2:15 Ending");
    }
}
