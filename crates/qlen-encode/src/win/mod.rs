pub mod gpu_convert;
pub mod mf_encoder;
pub mod probe;

use crate::{EncodeBackend, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig};

/// Production Windows zero-copy GPU encoder backend (Media Foundation D3D11 Hardware MFTs).
#[derive(Debug, Default)]
pub struct WinEncodeBackend;

impl EncodeBackend for WinEncodeBackend {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>> {
        probe::probe_hardware_encoders()
    }

    fn create_encoder(&self, config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>> {
        let enc = mf_encoder::WinMfVideoEncoder::new(config)?;
        Ok(Box::new(enc))
    }
}
