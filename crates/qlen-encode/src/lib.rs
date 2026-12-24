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
    #[cfg_attr(
        not(target_os = "linux"),
        error("this PC has no encoder for {0:?} video")
    )]
    #[cfg_attr(
        target_os = "linux",
        error(
            "no encoder for {0:?} video found. Qlen needs FFmpeg, and the VA-API or NVIDIA driver of your graphics card"
        )
    )]
    NoEncoderAvailable(VideoCodec),

    #[error("{0}")]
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

/// Active video encoder session receiving zero-copy GPU frames and emitting keyframe-tagged packets.
pub trait VideoEncoder: Send {
    fn capability(&self) -> &EncoderCapability;
    fn track_config(&self) -> VideoTrackConfig;
    fn encode(
        &mut self,
        frame: &CapturedFrame,
        force_keyframe: bool,
    ) -> EncodeResult<Vec<EncodedPacket>>;
    /// Drains all queued frames cleanly before session stop.
    fn flush(&mut self) -> EncodeResult<Vec<EncodedPacket>>;
}

/// Cross-platform encoder factory & hardware capability prober.
pub trait EncodeBackend: Send + Sync {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>>;
    fn create_encoder(&self, config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>>;
}

/// Where a picture goes in the output, as x, y, width and height: centred, with its own
/// proportions. A window that was resized during a recording gets black bars instead of being
/// stretched. Differences of a pixel or two come from rounding to even sizes, so the picture then
/// fills the output.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn fit_picture(from: (u32, u32), to: (u32, u32)) -> (u32, u32, u32, u32) {
    let (sw, sh) = (u64::from(from.0.max(1)), u64::from(from.1.max(1)));
    let (ow, oh) = (u64::from(to.0), u64::from(to.1));
    let (mut w, mut h) = if sw * oh > ow * sh {
        (ow, (ow * sh / sw) & !1)
    } else {
        ((oh * sw / sh) & !1, oh)
    };
    if ow - w <= 4 {
        w = ow;
    }
    if oh - h <= 4 {
        h = oh;
    }
    let (w, h) = (w.max(2), h.max(2));
    // Even offsets keep the colour planes aligned.
    let (x, y) = (((ow - w) / 2) & !1, ((oh - h) / 2) & !1);
    (x as u32, y as u32, w as u32, h as u32)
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
}
