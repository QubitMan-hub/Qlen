mod nv12;
pub mod nvenc;
pub mod vaapi;

use crate::{
    EncodeBackend, EncodeError, EncodeResult, EncoderCapability, VideoEncoder, VideoEncoderConfig,
};

/// Native Linux hardware video encoder backend (real VA-API Intel/AMD + real NVIDIA NVENC).
#[derive(Debug, Default)]
pub struct LinuxEncodeBackend;

impl EncodeBackend for LinuxEncodeBackend {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>> {
        let mut caps = nvenc::probe_nvenc_encoders();
        caps.extend(vaapi::probe_vaapi_encoders());
        Ok(caps)
    }

    fn create_encoder(&self, config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>> {
        // 1. Prefer NVIDIA NVENC if genuinely supported for the requested codec.
        let nv_caps = nvenc::probe_nvenc_encoders();
        if nv_caps.iter().any(|c| c.codec == config.codec) {
            if let Ok(enc) = nvenc::NvencVideoEncoder::new(config.clone()) {
                return Ok(Box::new(enc));
            }
        }

        // 2. Otherwise use a genuinely verified VA-API render node & entrypoint.
        let mut error = EncodeError::NoEncoderAvailable(config.codec);
        for matched in vaapi::probe_vaapi_matches() {
            if matched.capability.codec == config.codec {
                match vaapi::VaapiVideoEncoder::new(config.clone(), matched) {
                    Ok(enc) => return Ok(Box::new(enc)),
                    Err(err) => error = err,
                }
            }
        }
        Err(error)
    }
}
