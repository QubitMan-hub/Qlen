use serde::{Deserialize, Serialize};

/// Supported hardware/software video codecs. H.264 is default for universal playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum VideoCodec {
    #[default]
    H264,
    Hevc,
    Av1,
}

impl VideoCodec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::H264 => "h264",
            Self::Hevc => "hevc",
            Self::Av1 => "av1",
        }
    }
}

/// Supported audio codecs for MP4 / MKV tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AudioCodec {
    #[default]
    AacLc,
    Opus,
}

/// Raw GPU/CPU frame pixel formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PixelFormat {
    Bgra8Unorm,
    Nv12,
    Rgba16Float,
    Rgb10A2Unorm,
}

/// Source color space detected from compositor/swapchain metadata (Lesson #7).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
pub enum ColorSpace {
    #[default]
    SdrRec709,
    Hdr10PqRec2020,
    ScRgbLinear,
}

impl ColorSpace {
    pub fn is_hdr(self) -> bool {
        !matches!(self, Self::SdrRec709)
    }
}

/// How HDR displays are encoded (Lesson #7: tone-map to SDR by default so Discord/YouTube look right).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum HdrMode {
    #[default]
    ToneMapSdr,
    PreserveHdr10,
}

/// Codec-specific metadata needed to write an MP4 video track header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VideoTrackConfig {
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps_num: u32,
    pub fps_den: u32,
    pub color_space: ColorSpace,
    /// Codec-specific sequence headers:
    /// - H.264: raw SPS NAL unit(s) without start codes (or full avcC payload via helpers)
    /// - HEVC: VPS/SPS/PPS NAL units
    /// - AV1: Sequence Header OBU / av1C config bytes
    pub sps: Vec<Vec<u8>>,
    pub pps: Vec<Vec<u8>>,
    pub vps: Vec<Vec<u8>>,
    pub av1_config: Option<Vec<u8>>,
}

impl VideoTrackConfig {
    pub fn new_h264(width: u32, height: u32, fps_num: u32, fps_den: u32) -> Self {
        Self {
            codec: VideoCodec::H264,
            width,
            height,
            fps_num,
            fps_den,
            color_space: ColorSpace::SdrRec709,
            sps: Vec::new(),
            pps: Vec::new(),
            vps: Vec::new(),
            av1_config: None,
        }
    }
}

/// Codec-specific metadata needed to write an MP4 audio track header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioTrackConfig {
    pub track_id: u8,
    pub name: String,
    pub codec: AudioCodec,
    pub sample_rate: u32,
    pub channels: u16,
    /// Raw MPEG-4 AudioSpecificConfig bytes for AAC-LC `esds` (auto-synthesized if empty).
    pub audio_specific_config: Vec<u8>,
}

impl AudioTrackConfig {
    pub fn new_aac(track_id: u8, name: impl Into<String>, sample_rate: u32, channels: u16) -> Self {
        Self {
            track_id,
            name: name.into(),
            codec: AudioCodec::AacLc,
            sample_rate,
            channels,
            audio_specific_config: build_aac_lc_audio_specific_config(sample_rate, channels),
        }
    }
}

/// Builds a standard 2-byte MPEG-4 AudioSpecificConfig for AAC-LC.
pub fn build_aac_lc_audio_specific_config(sample_rate: u32, channels: u16) -> Vec<u8> {
    let freq_index: u8 = match sample_rate {
        96_000 => 0,
        88_200 => 1,
        64_000 => 2,
        48_000 => 3,
        44_100 => 4,
        32_000 => 5,
        24_000 => 6,
        22_050 => 7,
        16_000 => 8,
        12_000 => 9,
        11_025 => 10,
        8_000 => 11,
        7_350 => 12,
        _ => 3, // default 48 kHz
    };
    let audio_object_type: u8 = 2; // AAC-LC
    let chan_cfg: u8 = channels.clamp(1, 7) as u8;
    let b0 = (audio_object_type << 3) | (freq_index >> 1);
    let b1 = ((freq_index & 1) << 7) | (chan_cfg << 3);
    vec![b0, b1]
}
