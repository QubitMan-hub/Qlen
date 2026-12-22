pub mod gif_enc;
pub mod share;
pub mod trim;
#[cfg(target_os = "windows")]
pub mod win_transcode;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use share::{
    copy_file_to_clipboard, copy_text_to_clipboard, execute_share, open_url,
    reveal_in_file_manager, ShareOutcome, ShareRequest, ShareTarget,
};
pub use trim::{load_or_probe_sidecar, lossless_trim_mp4, probe_mp4, trim_clip, ClipInfo};

#[derive(Debug, Error)]
pub enum ExportError {
    #[error("duration must be greater than zero")]
    ZeroDuration,

    #[error("export failed: {0}")]
    Failed(String),

    #[error("Export cancelled")]
    Cancelled,
}

pub type ExportResult<T> = Result<T, ExportError>;

/// Progress and cancel flag of a running export, shared between the export and the UI.
#[derive(Debug, Default)]
pub struct ExportJob {
    percent: AtomicU32,
    cancelled: AtomicBool,
}

impl ExportJob {
    /// Clears the state left by the previous export.
    pub fn reset(&self) {
        self.percent.store(0, Ordering::Relaxed);
        self.cancelled.store(false, Ordering::Relaxed);
    }

    pub fn percent(&self) -> u32 {
        self.percent.load(Ordering::Relaxed)
    }

    pub fn set_progress(&self, done: f64, total: f64) {
        if total > 0.0 {
            let pct = (done / total * 100.0).clamp(0.0, 99.0) as u32;
            self.percent.store(pct, Ordering::Relaxed);
        }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn check_cancelled(&self) -> ExportResult<()> {
        if self.cancelled.load(Ordering::Relaxed) {
            return Err(ExportError::Cancelled);
        }
        Ok(())
    }
}

/// 1-click export target presets (Lesson #26: Lossless-first + Discord 10/50 MB + YouTube).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportPreset {
    Discord10Mb,
    Discord50Mb,
    Original,
    YouTube,
}

impl ExportPreset {
    /// Target maximum output size in bytes (leaving safety headroom for MP4 container overhead).
    pub fn target_max_bytes(self) -> Option<u64> {
        match self {
            Self::Discord10Mb => Some(9_600_000),
            Self::Discord50Mb => Some(48_500_000),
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

/// Below this total bitrate a video is no longer watchable.
const MIN_TOTAL_KBPS: f64 = 250.0;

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

    // Encoders overshoot a little, and a second pass costs more time than this costs quality.
    let usable_bits = (max_bytes as f64) * 8.0 * 0.95;
    let total_kbps = usable_bits / duration_secs / 1_000.0;
    if total_kbps < MIN_TOTAL_KBPS {
        let max_secs = usable_bits / MIN_TOTAL_KBPS / 1_000.0;
        return Err(ExportError::Failed(format!(
            "This clip is too long to fit {} MB. Trim it to under {} minutes first.",
            max_bytes.div_ceil(5_000_000) * 5,
            (max_secs / 60.0) as u32
        )));
    }

    let audio_bitrate_kbps: u32 = if total_kbps >= 1_500.0 {
        128
    } else if total_kbps >= 600.0 {
        96
    } else {
        64
    };

    let video_bitrate_kbps = (total_kbps as u32).saturating_sub(audio_bitrate_kbps);

    let target_height = if video_bitrate_kbps < 700 && source_height > 480 {
        Some(480)
    } else if video_bitrate_kbps < 2_500 && source_height > 720 {
        Some(720)
    } else {
        None
    };

    Ok(ExportPlan::HardwareTranscode {
        video_bitrate_kbps,
        audio_bitrate_kbps,
        target_height,
    })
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
    fn drops_to_480p_when_the_bitrate_is_too_low_for_720p() {
        let plan = plan_export(ExportPreset::Discord10Mb, 300_000_000, 150.0, 1080).expect("plan");
        assert!(matches!(
            plan,
            ExportPlan::HardwareTranscode {
                target_height: Some(480),
                ..
            }
        ));
    }

    #[test]
    fn refuses_clips_that_cannot_fit_instead_of_overshooting() {
        let err = plan_export(ExportPreset::Discord10Mb, 900_000_000, 1_800.0, 1080)
            .expect_err("30 minutes cannot fit 10 MB");
        assert!(err.to_string().contains("too long to fit 10 MB"), "{err}");
    }
}
