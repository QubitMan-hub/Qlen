pub mod videotoolbox;

use crate::{
    probe_with_single_retry, EncodeBackend, EncodeResult, EncoderCapability, VideoEncoder,
    VideoEncoderConfig,
};

/// Native macOS Apple Silicon / Intel VideoToolbox zero-copy GPU encoder backend.
#[derive(Debug, Default)]
pub struct MacEncodeBackend;

impl EncodeBackend for MacEncodeBackend {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>> {
        probe_with_single_retry(videotoolbox::probe_videotoolbox_encoders)
    }

    fn create_encoder(&self, config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>> {
        let enc = videotoolbox::MacVtVideoEncoder::new(config)?;
        Ok(Box::new(enc))
    }
}
