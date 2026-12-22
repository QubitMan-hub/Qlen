use std::sync::OnceLock;

use qlen_core::VideoCodec;
use windows::core::{GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFMediaType_Video, MFStartup, MFTEnumEx, MFT_FRIENDLY_NAME_Attribute,
    MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFSTARTUP_NOSOCKET,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_LOCALMFT,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_REGISTER_TYPE_INFO, MF_VERSION,
};
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, COINIT_MULTITHREADED};

use crate::{EncodeError, EncodeResult, EncoderCapability};

static MF_INIT: OnceLock<Result<(), String>> = OnceLock::new();

/// Initializes COM (MTA) and Media Foundation once per process cleanly.
pub fn ensure_mf_started() -> EncodeResult<()> {
    let res = MF_INIT.get_or_init(|| unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET).map_err(|e| format!("MFStartup failed: {e}"))
    });
    match res {
        Ok(()) => Ok(()),
        Err(msg) => Err(EncodeError::InitFailed(msg.clone())),
    }
}

pub fn codec_to_mf_subtype(codec: VideoCodec) -> GUID {
    match codec {
        VideoCodec::H264 => MFVideoFormat_H264,
        VideoCodec::Hevc => MFVideoFormat_HEVC,
        VideoCodec::Av1 => MFVideoFormat_AV1,
    }
}

/// Clamps encoder output dimensions to codec hardware limits (e.g. H.264 Level 5.2 max 4096px
/// width so 5120x1440 super-ultrawide monitors scale down cleanly with aspect ratio preserved)
/// and guarantees even dimensions >= 16.
pub fn clamp_encoder_dimensions(codec: VideoCodec, width: u32, height: u32) -> (u32, u32) {
    let mut w = width.max(16);
    let mut h = height.max(16);
    let (max_w, max_h) = match codec {
        VideoCodec::H264 => (4096u32, 2160u32),
        VideoCodec::Hevc | VideoCodec::Av1 => (7680u32, 4320u32),
    };
    if w > max_w || h > max_h {
        let scale_w = f64::from(max_w) / f64::from(w);
        let scale_h = f64::from(max_h) / f64::from(h);
        let scale = scale_w.min(scale_h);
        w = ((f64::from(w) * scale).floor() as u32).max(16);
        h = ((f64::from(h) * scale).floor() as u32).max(16);
    }
    ((w & !1).max(16), (h & !1).max(16))
}

/// Probes available D3D11-capable Media Foundation Hardware MFT video encoders across H.264, HEVC,
/// and AV1, falling back to the built-in Windows Software H.264 MFT when no hardware encoder exists
/// (e.g. VMs, RDP, Radeon RX 6400/6500 XT, or NVIDIA MX-series GPUs).
pub fn probe_hardware_encoders() -> EncodeResult<Vec<EncoderCapability>> {
    ensure_mf_started()?;
    let mut caps = Vec::new();
    let mut seen = std::collections::HashSet::new();

    for codec in [VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1] {
        let activates = enumerate_hw_activates(codec)?;
        for act in activates {
            let name = friendly_name(&act).unwrap_or_else(|| format!("Hardware {:?} MFT", codec));
            if !seen.insert((codec, name.clone())) {
                continue;
            }
            let vendor = detect_vendor(&name);
            let supports_hdr10 = matches!(codec, VideoCodec::Hevc | VideoCodec::Av1);
            caps.push(EncoderCapability {
                codec,
                display_name: name,
                vendor,
                hardware_accelerated: true,
                zero_copy_gpu: true,
                supports_hdr10,
                max_width: 4096,
                max_height: 2160,
            });
        }
    }

    if !caps.iter().any(|c| c.codec == VideoCodec::H264) {
        if let Ok(sw_acts) = enumerate_sw_activates(VideoCodec::H264) {
            if let Some(act) = sw_acts.into_iter().next() {
                let name =
                    friendly_name(&act).unwrap_or_else(|| "Windows Software H.264 MFT".to_string());
                caps.push(EncoderCapability {
                    codec: VideoCodec::H264,
                    display_name: name,
                    vendor: "Software".to_string(),
                    hardware_accelerated: false,
                    zero_copy_gpu: false,
                    supports_hdr10: false,
                    max_width: 4096,
                    max_height: 2160,
                });
            }
        }
    }

    Ok(caps)
}

/// Returns the list of Hardware MFT `IMFActivate` handles for a given video codec.
pub fn enumerate_hw_activates(codec: VideoCodec) -> EncodeResult<Vec<IMFActivate>> {
    enumerate_activates_with_flags(codec, MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER)
}

/// Returns the list of built-in Synchronous/Local Software MFT `IMFActivate` handles for a codec.
pub fn enumerate_sw_activates(codec: VideoCodec) -> EncodeResult<Vec<IMFActivate>> {
    enumerate_activates_with_flags(
        codec,
        MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
    )
}

fn enumerate_activates_with_flags(
    codec: VideoCodec,
    flags: windows::Win32::Media::MediaFoundation::MFT_ENUM_FLAG,
) -> EncodeResult<Vec<IMFActivate>> {
    ensure_mf_started()?;
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: codec_to_mf_subtype(codec),
    };

    let mut raw_ptr: *mut Option<IMFActivate> = std::ptr::null_mut();
    let mut count: u32 = 0;

    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            None,
            Some(&output_type),
            &mut raw_ptr,
            &mut count,
        )
        .map_err(|e| EncodeError::InitFailed(format!("MFTEnumEx({codec:?}) failed: {e}")))?;
    }

    let mut out = Vec::with_capacity(count as usize);
    if !raw_ptr.is_null() && count > 0 {
        unsafe {
            let slice = std::slice::from_raw_parts_mut(raw_ptr, count as usize);
            for slot in slice {
                if let Some(act) = slot.take() {
                    out.push(act);
                }
            }
            CoTaskMemFree(Some(raw_ptr.cast()));
        }
    }
    Ok(out)
}

pub fn friendly_name(activate: &IMFActivate) -> Option<String> {
    unsafe {
        let mut len: u32 = 0;
        if activate
            .GetStringLength(&MFT_FRIENDLY_NAME_Attribute)
            .is_ok()
        {
            let mut ptr = PWSTR::null();
            if activate
                .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut ptr, &mut len)
                .is_ok()
                && !ptr.is_null()
            {
                let slice = std::slice::from_raw_parts(ptr.0, len as usize);
                // Intel's driver stores its (R) sign with a stray character in front.
                let s = String::from_utf16_lossy(slice).replace('Â', "");
                CoTaskMemFree(Some(ptr.0.cast()));
                return Some(s);
            }
        }
    }
    None
}

pub fn detect_vendor(name: &str) -> String {
    let lower = name.to_ascii_lowercase();
    if lower.contains("nvidia") || lower.contains("nvenc") {
        "NVIDIA".to_string()
    } else if lower.contains("intel") || lower.contains("quick sync") || lower.contains("qsv") {
        "Intel".to_string()
    } else if lower.contains("amd") || lower.contains("amf") || lower.contains("radeon") {
        "AMD".to_string()
    } else if lower.contains("qualcomm") || lower.contains("snapdragon") {
        "Qualcomm".to_string()
    } else {
        "Hardware".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_super_ultrawide_h264_preserving_aspect_and_even_dims() {
        // 5120x1440 (32:9 Odyssey G9) must scale cleanly to <= 4096 wide with even dims.
        let (w, h) = clamp_encoder_dimensions(VideoCodec::H264, 5120, 1440);
        assert_eq!(w, 4096);
        assert_eq!(h, 1152);
        assert_eq!(w % 2, 0);
        assert_eq!(h % 2, 0);

        // Standard 1080p and 1440p remain untouched.
        assert_eq!(
            clamp_encoder_dimensions(VideoCodec::H264, 1920, 1080),
            (1920, 1080)
        );
        assert_eq!(
            clamp_encoder_dimensions(VideoCodec::H264, 2560, 1440),
            (2560, 1440)
        );
        // Odd window dimensions snap to even.
        assert_eq!(
            clamp_encoder_dimensions(VideoCodec::H264, 1281, 721),
            (1280, 720)
        );
    }
}
