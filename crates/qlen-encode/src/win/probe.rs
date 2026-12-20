use std::sync::OnceLock;

use qlen_core::VideoCodec;
use windows::core::{GUID, PWSTR};
use windows::Win32::Media::MediaFoundation::{
    IMFActivate, MFMediaType_Video, MFStartup, MFTEnumEx, MFT_FRIENDLY_NAME_Attribute,
    MFVideoFormat_AV1, MFVideoFormat_H264, MFVideoFormat_HEVC, MFSTARTUP_NOSOCKET,
    MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER,
    MFT_REGISTER_TYPE_INFO, MF_VERSION,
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

/// Probes available D3D11-capable Media Foundation Hardware MFT video encoders across H.264, HEVC, and AV1.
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

    Ok(caps)
}

/// Returns the list of Hardware MFT `IMFActivate` handles for a given video codec.
pub fn enumerate_hw_activates(codec: VideoCodec) -> EncodeResult<Vec<IMFActivate>> {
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
            MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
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
                let s = String::from_utf16_lossy(slice);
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
