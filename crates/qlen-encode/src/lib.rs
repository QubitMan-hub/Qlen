use qlen_capture::CapturedFrame;
use qlen_core::{EncodedPacket, HdrMode, VideoCodec, VideoTrackConfig};
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(target_os = "windows")]
pub mod win;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Video/audio encoder errors.
#[derive(Debug, Error)]
pub enum EncodeError {
    #[error("encoder backend not yet implemented on this platform ({0})")]
    UnsupportedPlatform(&'static str),

    #[error("no suitable hardware encoder available for codec {0:?}")]
    NoEncoderAvailable(VideoCodec),

    #[error("encoder initialization failed: {0}")]
    InitFailed(String),

    #[error("encode step failed: {0}")]
    EncodeFailed(String),
}

pub type EncodeResult<T> = Result<T, EncodeError>;

/// Detected GPU/hardware video encoder capability exposed to UI and auto-selector.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncoderCapability {
    pub codec: VideoCodec,
    pub display_name: String,
    pub vendor: String,
    pub hardware_accelerated: bool,
    pub zero_copy_gpu: bool,
    pub supports_hdr10: bool,
    pub max_width: u32,
    pub max_height: u32,
}

/// Configuration for initializing a video encoder instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub codec: VideoCodec,
    pub bitrate_bps: u32,
    pub keyframe_interval_secs: u32,
    pub hdr_mode: HdrMode,
}

impl Default for VideoEncoderConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps_num: 60,
            fps_den: 1,
            codec: VideoCodec::H264,
            bitrate_bps: 16_000_000,
            keyframe_interval_secs: 2,
            hdr_mode: HdrMode::ToneMapSdr,
        }
    }
}

/// Active video encoder session receiving zero-copy GPU frames and emitting keyframe-tagged packets.
pub trait VideoEncoder: Send {
    fn capability(&self) -> &EncoderCapability;
    fn track_config(&self) -> VideoTrackConfig;
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> EncodeResult<Vec<EncodedPacket>>;
    /// Drains all queued frames cleanly before session stop (ZergVOD Lesson #2).
    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>>;
}

/// Cross-platform encoder factory & hardware capability prober.
pub trait EncodeBackend: Send + Sync {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>>;
    fn create_encoder(&self, config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>>;
}

/// Runs a zero-copy GPU probe with one automatic retry so transient startup compositor/driver
/// glitches never permanently downgrade a user to CPU encoding (ZergVOD Lesson #5).
pub fn probe_with_single_retry<F>(mut probe_fn: F) -> EncodeResult<Vec<EncoderCapability>>
where
    F: FnMut() -> EncodeResult<Vec<EncoderCapability>>,
{
    match probe_fn() {
        Ok(caps) if caps.iter().any(|c| c.zero_copy_gpu) => Ok(caps),
        first_attempt => {
            tracing::warn!("Zero-copy GPU encoder probe did not find a zero-copy path on attempt 1; retrying once");
            match probe_fn() {
                Ok(caps) => Ok(caps),
                Err(err) => match first_attempt {
                    Ok(caps) => Ok(caps),
                    Err(_) => Err(err),
                },
            }
        }
    }
}

#[derive(Debug, Default)]
pub struct StubEncodeBackend;

impl EncodeBackend for StubEncodeBackend {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>> {
        Err(EncodeError::UnsupportedPlatform(std::env::consts::OS))
    }

    fn create_encoder(&self, _config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>> {
        Err(EncodeError::UnsupportedPlatform(std::env::consts::OS))
    }
}

pub fn default_backend() -> Box<dyn EncodeBackend> {
    #[cfg(target_os = "windows")]
    {
        Box::new(win::WinEncodeBackend)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(mac::MacEncodeBackend)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxEncodeBackend)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Box::new(StubEncodeBackend)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retries_once_when_first_zero_copy_probe_transiently_fails() {
        let mut attempts = 0u32;
        let caps = probe_with_single_retry(|| {
            attempts += 1;
            if attempts == 1 {
                Ok(vec![EncoderCapability {
                    codec: VideoCodec::H264,
                    display_name: "CPU fallback".into(),
                    vendor: "Software".into(),
                    hardware_accelerated: false,
                    zero_copy_gpu: false,
                    supports_hdr10: false,
                    max_width: 1920,
                    max_height: 1080,
                }])
            } else {
                Ok(vec![EncoderCapability {
                    codec: VideoCodec::H264,
                    display_name: "Intel QSV H.264".into(),
                    vendor: "Intel".into(),
                    hardware_accelerated: true,
                    zero_copy_gpu: true,
                    supports_hdr10: false,
                    max_width: 4096,
                    max_height: 2160,
                }])
            }
        })
        .expect("probe retry");

        assert_eq!(attempts, 2);
        assert!(caps.iter().any(|c| c.zero_copy_gpu));
    }
}
