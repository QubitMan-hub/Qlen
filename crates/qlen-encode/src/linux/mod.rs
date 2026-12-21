pub mod nvenc;
pub mod vaapi;

use crate::{
    probe_with_single_retry, EncodeBackend, EncodeError, EncodeResult, EncoderCapability,
    VideoEncoder, VideoEncoderConfig,
};

/// Native Linux hardware video encoder backend (real VA-API Intel/AMD + real NVIDIA NVENC).
#[derive(Debug, Default)]
pub struct LinuxEncodeBackend;

impl EncodeBackend for LinuxEncodeBackend {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>> {
        probe_with_single_retry(probe_linux_hw_encoders)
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
        let va_matches = vaapi::probe_vaapi_matches();
        if let Some(matched) = va_matches
            .into_iter()
            .find(|m| m.capability.codec == config.codec)
        {
            let enc = vaapi::VaapiVideoEncoder::new(config, matched)?;
            return Ok(Box::new(enc));
        }

        Err(EncodeError::NoEncoderAvailable(config.codec))
    }
}

/// Honestly queries real Linux hardware encoder capabilities via NVIDIA NVENC (`nvEncGetEncodeGUIDs`)
/// and VA-API (`vaQueryConfigProfiles` + `vaQueryConfigEntrypoints`).
pub fn probe_linux_hw_encoders() -> EncodeResult<Vec<EncoderCapability>> {
    let mut caps = nvenc::probe_nvenc_encoders();
    caps.extend(vaapi::probe_vaapi_encoders());
    Ok(caps)
}
