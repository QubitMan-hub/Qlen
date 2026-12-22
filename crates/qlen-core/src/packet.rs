use bytes::Bytes;

/// Distinguishes video and audio tracks in the unified encoded packet ring.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MediaKind {
    Video,
    Audio,
}

/// Bitstream framing format produced by hardware/software video encoders.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BitstreamFormat {
    /// Start-code delimited NAL units (`00 00 00 01` or `00 00 01`) as emitted by MF/NVENC/VA-API.
    #[default]
    AnnexB,
    /// 4-byte big-endian length-prefixed NAL units as emitted by VideoToolbox or MP4 containers.
    LengthPrefixed4,
    /// Raw OBU frames (AV1) or raw audio frames (AAC/Opus).
    Raw,
}

/// A single compressed video or audio access unit emitted directly by an encoder.
///
/// `is_keyframe` is tagged explicitly by the encoder (never guessed
/// from container cadence or wall-clock intervals) so every replay clip begins on byte 0
/// of an IDR keyframe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedPacket {
    /// Logical track identifier (`0` is primary video; `1..` are audio tracks).
    pub track_id: u8,
    pub media: MediaKind,
    /// Presentation timestamp in microseconds on the capture monotonic timeline.
    pub pts_us: i64,
    /// Decode timestamp in microseconds (equals `pts_us` when B-frames are disabled).
    pub dts_us: i64,
    /// Frame/sample duration in microseconds.
    pub duration_us: u32,
    /// Explicit encoder keyframe / IDR indicator.
    pub is_keyframe: bool,
    pub format: BitstreamFormat,
    /// Reference-counted compressed payload bytes.
    pub data: Bytes,
}

impl EncodedPacket {
    pub fn byte_len(&self) -> usize {
        self.data.len()
    }

    pub fn is_video_keyframe(&self) -> bool {
        self.media == MediaKind::Video && self.is_keyframe
    }

    /// Whether this belongs in a file whose first picture is at `start_us`. Sound cannot be cut at
    /// that exact point, so the file starts with the packet that is closest to it.
    pub(crate) fn plays_after(&self, start_us: i64) -> bool {
        match self.media {
            MediaKind::Video => self.pts_us >= start_us,
            MediaKind::Audio => self.pts_us + i64::from(self.duration_us / 2) >= start_us,
        }
    }
}
