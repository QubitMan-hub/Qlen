pub mod dsp;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod mac;
#[cfg(target_os = "windows")]
pub mod win;

use qlen_core::{AudioTrackConfig, EncodedPacket};
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub use dsp::{
    classify_speaker_layout, AdaptiveMicGate, BurstJitterTracker, ChannelDownmixer,
    CleanMicDenoiser, HighPass80Hz, PhaseContinuousResampler, SoftKneeLimiter, XlrAutoCenter,
    TARGET_SAMPLE_RATE,
};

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

/// What audio source to capture on a track.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioSourceSpec {
    /// Default system output loopback (all desktop/game/music audio).
    SystemLoopback,
    /// Specific playback endpoint loopback by OS device ID.
    LoopbackDevice(String),
    /// Per-app isolated audio loopback by process ID (Win10 2004+ / macOS SCK / Linux PipeWire).
    ProcessLoopback { pid: u32, include_tree: bool },
    /// Only this app's audio (`include`), or everything except it. Found by process name, so the
    /// app may start later or restart while the stream runs.
    #[cfg(target_os = "windows")]
    AppLoopback { process_name: String, include: bool },
    /// Default microphone input.
    DefaultMic,
    /// Specific microphone input by OS device ID.
    MicDevice(String),
}

impl AudioSourceSpec {
    pub fn role(&self) -> AudioTrackRole {
        match self {
            Self::SystemLoopback | Self::LoopbackDevice(_) => AudioTrackRole::SystemMix,
            Self::ProcessLoopback { .. } => AudioTrackRole::Game,
            #[cfg(target_os = "windows")]
            Self::AppLoopback { .. } => AudioTrackRole::Comms,
            Self::DefaultMic | Self::MicDevice(_) => AudioTrackRole::Microphone,
        }
    }
}

/// Timestamped 48 kHz interleaved stereo `f32` PCM chunk emitted by an audio capture stream.
#[derive(Debug, Clone)]
pub struct AudioPacketPcm {
    pub pts_us: i64,
    pub sample_rate: u32,
    pub stereo_f32: Vec<f32>,
}

/// Running OS audio capture stream yielding normalized 48 kHz stereo `f32` chunks.
pub trait AudioCaptureStream: Send {
    fn drain_packets(&mut self) -> Vec<AudioPacketPcm>;
    fn stop(&mut self);
}

/// In-process audio encoder converting 48 kHz stereo `f32` PCM into MP4-ready `EncodedPacket`s.
pub trait AudioEncoder: Send {
    fn track_config(&self) -> AudioTrackConfig;
    fn encode_stereo_f32(
        &mut self,
        interleaved_stereo: &[f32],
        pts_us: i64,
    ) -> AudioResult<Vec<EncodedPacket>>;
    fn flush(&mut self) -> AudioResult<Vec<EncodedPacket>>;
}

/// Cross-platform audio capture & encode backend contract.
pub trait AudioBackend: Send + Sync {
    fn name(&self) -> &'static str;
    fn list_devices(&self) -> AudioResult<Vec<AudioDeviceInfo>>;
    fn bluetooth_headset_warning(&self) -> Option<String> {
        None
    }
    fn start_capture(
        &self,
        source: AudioSourceSpec,
        xlr_auto_center: bool,
        mic_gate_enabled: bool,
        clean_mic_rnnoise: bool,
    ) -> AudioResult<Box<dyn AudioCaptureStream>>;
    fn create_aac_encoder(
        &self,
        track_id: u8,
        track_name: &str,
        sample_rate: u32,
        bitrate_bps: u32,
    ) -> AudioResult<Box<dyn AudioEncoder>>;
}

#[derive(Debug, Default)]
pub struct StubAudioBackend;

impl AudioBackend for StubAudioBackend {
    fn name(&self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            "macos-coreaudio-sck-stub"
        }
        #[cfg(target_os = "linux")]
        {
            "linux-pipewire-stub"
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux")))]
        {
            "unsupported-audio-stub"
        }
    }

    fn list_devices(&self) -> AudioResult<Vec<AudioDeviceInfo>> {
        Err(AudioError::UnsupportedPlatform(std::env::consts::OS))
    }

    fn start_capture(
        &self,
        _source: AudioSourceSpec,
        _xlr_auto_center: bool,
        _mic_gate_enabled: bool,
        _clean_mic_rnnoise: bool,
    ) -> AudioResult<Box<dyn AudioCaptureStream>> {
        Err(AudioError::UnsupportedPlatform(std::env::consts::OS))
    }

    fn create_aac_encoder(
        &self,
        _track_id: u8,
        _track_name: &str,
        _sample_rate: u32,
        _bitrate_bps: u32,
    ) -> AudioResult<Box<dyn AudioEncoder>> {
        Err(AudioError::UnsupportedPlatform(std::env::consts::OS))
    }
}

pub fn default_backend() -> Box<dyn AudioBackend> {
    #[cfg(target_os = "windows")]
    {
        Box::new(win::WinAudioBackend)
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(mac::MacAudioBackend)
    }
    #[cfg(target_os = "linux")]
    {
        Box::new(linux::LinuxAudioBackend)
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        Box::new(StubAudioBackend)
    }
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
    const ACTIVE_FLOOR: f64 = 1e-4;
    const RATIO_20DB: f64 = 10.0;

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
