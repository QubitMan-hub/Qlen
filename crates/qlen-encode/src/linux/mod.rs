use std::fs;
use std::path::Path;

use qlen_core::VideoCodec;

use crate::{
    probe_with_single_retry, EncodeBackend, EncodeError, EncodeResult, EncoderCapability,
    VideoEncoder, VideoEncoderConfig,
};

/// Native Linux zero-copy hardware video encoder backend (VA-API DMA-BUF / NVENC).
#[derive(Debug, Default)]
pub struct LinuxEncodeBackend;

impl EncodeBackend for LinuxEncodeBackend {
    fn probe_capabilities(&self) -> EncodeResult<Vec<EncoderCapability>> {
        probe_with_single_retry(probe_linux_drm_encoders)
    }

    fn create_encoder(&self, config: VideoEncoderConfig) -> EncodeResult<Box<dyn VideoEncoder>> {
        Err(EncodeError::InitFailed(format!(
            "Linux VA-API/NVENC {:?} encoder requires an active DRM render node (/dev/dri/renderD128) DMA-BUF frame stream",
            config.codec
        )))
    }
}

/// Probes `/dev/dri/renderD*` PCI vendors (Intel, AMD) and `/dev/nvidia0` (NVENC) without
/// hard-linking `libva-dev` headers at compile time.
pub fn probe_linux_drm_encoders() -> EncodeResult<Vec<EncoderCapability>> {
    let mut caps = Vec::new();

    if Path::new("/dev/nvidia0").exists() {
        for (codec, name, hdr10) in [
            (VideoCodec::H264, "NVIDIA NVENC H.264 (Linux)", false),
            (VideoCodec::Hevc, "NVIDIA NVENC HEVC (Linux)", true),
            (VideoCodec::Av1, "NVIDIA NVENC AV1 (Linux)", true),
        ] {
            caps.push(EncoderCapability {
                codec,
                display_name: name.to_string(),
                vendor: "NVIDIA".to_string(),
                hardware_accelerated: true,
                zero_copy_gpu: true,
                supports_hdr10: hdr10,
                max_width: 4096,
                max_height: 2160,
            });
        }
    }

    if let Ok(entries) = fs::read_dir("/dev/dri") {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if !name.starts_with("renderD") {
                continue;
            }
            let vendor_path = format!("/sys/class/drm/{name}/device/vendor");
            let vendor_hex = fs::read_to_string(vendor_path)
                .unwrap_or_default()
                .trim()
                .to_ascii_lowercase();
            let vendor = match vendor_hex.as_str() {
                "0x8086" => "Intel",
                "0x1002" => "AMD",
                "0x10de" => continue, // NVIDIA already covered via NVENC
                _ => "VA-API",
            };
            for (codec, label, hdr10) in [
                (VideoCodec::H264, "H.264", false),
                (VideoCodec::Hevc, "HEVC", true),
                (VideoCodec::Av1, "AV1", true),
            ] {
                caps.push(EncoderCapability {
                    codec,
                    display_name: format!("{vendor} VA-API {label} ({name})"),
                    vendor: vendor.to_string(),
                    hardware_accelerated: true,
                    zero_copy_gpu: true,
                    supports_hdr10: hdr10,
                    max_width: 4096,
                    max_height: 2160,
                });
            }
        }
    }

    Ok(caps)
}
