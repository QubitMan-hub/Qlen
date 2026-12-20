use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Audio backend and DSP errors.
#[derive(Debug, Error)]
pub enum AudioError {
    #[error("audio backend not yet implemented on this platform ({0})")]
    UnsupportedPlatform(&'static str),

    #[error("audio device invalidated; reconnect required")]
    DeviceInvalidated,

    #[error("audio initialization failed: {0}")]
    InitFailed(String),
}

pub type AudioResult<T> = Result<T, AudioError>;

/// Logical multi-track audio roles recorded cleanly without virtual audio cables.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioTrackRole {
    SystemMix,
    Game,
    Comms,
    Microphone,
}

/// Speaker channel layout parsed from OS channel masks (Lesson #10: 2.1..7.1.4 Atmos).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SpeakerLayout {
    Mono,
    Stereo,
    Surround21,
    Quad,
    Surround51,
    Surround51Side,
    Surround71,
    Atmos714,
    Unknown(u16),
}

/// Metadata describing an OS audio input or output endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_input: bool,
    pub is_default: bool,
    pub is_bluetooth: bool,
    pub native_sample_rate_hz: u32,
    pub native_channels: u16,
    pub layout: SpeakerLayout,
}

/// Cross-platform audio capture backend contract (implemented in M2 for WASAPI, M4 for macOS/Linux).
pub trait AudioBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn list_devices(&self) -> AudioResult<Vec<AudioDeviceInfo>>;
}

/// Detects whether a 2-channel microphone frame shows classic single-input XLR interface skew
/// (>20 dB difference between Left and Right channels, ZergVOD Lesson #11).
pub fn detect_xlr_single_channel(interleaved_stereo: &[f32]) -> Option<usize> {
    if interleaved_stereo.len() < 4 {
        return None;
    }
    let mut sum_sq_l = 0.0f64;
    let mut sum_sq_r = 0.0f64;
    let mut frames = 0usize;
    for pair in interleaved_stereo.as_chunks::<2>().0 {
        let l = f64::from(pair[0]);
        let r = f64::from(pair[1]);
        sum_sq_l += l * l;
        sum_sq_r += r * r;
        frames += 1;
    }
    if frames == 0 {
        return None;
    }
    let rms_l = (sum_sq_l / frames as f64).sqrt();
    let rms_r = (sum_sq_r / frames as f64).sqrt();
    const ACTIVE_FLOOR: f64 = 1e-4; // ~ -80 dBFS
    const RATIO_20DB: f64 = 10.0; // 20 dB amplitude ratio

    if rms_l > ACTIVE_FLOOR && rms_l > rms_r * RATIO_20DB {
        Some(0)
    } else if rms_r > ACTIVE_FLOOR && rms_r > rms_l * RATIO_20DB {
        Some(1)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_left_only_xlr_mic_and_preserves_true_stereo() {
        let mut left_only = Vec::new();
        let mut stereo = Vec::new();
        for i in 0..256 {
            let s = ((i as f32) * 0.1).sin() * 0.3;
            left_only.push(s);
            left_only.push(0.0005);
            stereo.push(s);
            stereo.push(s * 0.8);
        }
        assert_eq!(detect_xlr_single_channel(&left_only), Some(0));
        assert_eq!(detect_xlr_single_channel(&stereo), None);
    }
}
