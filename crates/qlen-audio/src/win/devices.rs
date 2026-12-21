use std::mem::size_of;

use windows::core::{GUID, PWSTR};
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Foundation::PROPERTYKEY;
use windows::Win32::Media::Audio::{
    eCapture, eConsole, eRender, IAudioClient, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
    DEVICE_STATE_ACTIVE, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
};
use windows::Win32::System::Com::StructuredStorage::PropVariantClear;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

use crate::dsp::classify_speaker_layout;
use crate::{AudioDeviceInfo, AudioError, AudioResult, SpeakerLayout};

pub fn ensure_com_mta() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
}

/// Enumerates active Windows WASAPI playback (loopback) and capture (microphone) endpoints
/// with their native mix sample rate, channel count, speaker layout, and Bluetooth flag.
pub fn list_wasapi_devices() -> AudioResult<Vec<AudioDeviceInfo>> {
    ensure_com_mta();
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| AudioError::InitFailed(format!("MMDeviceEnumerator failed: {e}")))?
    };

    let mut out = Vec::new();
    for (flow, is_input) in [(eRender, false), (eCapture, true)] {
        let default_id = unsafe {
            enumerator
                .GetDefaultAudioEndpoint(flow, eConsole)
                .ok()
                .and_then(|d| device_id(&d))
        };

        let Ok(collection) = (unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) })
        else {
            continue;
        };
        let count = unsafe { collection.GetCount().unwrap_or(0) };
        for i in 0..count {
            let Ok(dev) = (unsafe { collection.Item(i) }) else {
                continue;
            };
            let Some(id) = device_id(&dev) else {
                continue;
            };
            let name = device_friendly_name(&dev).unwrap_or_else(|| "Audio Device".into());
            let (rate, channels, mask) = query_native_mix_format(&dev).unwrap_or((48_000, 2, 0x3));
            let is_bluetooth = is_bluetooth_endpoint(&dev, &id, &name);
            let is_default = default_id.as_deref() == Some(id.as_str());

            out.push(AudioDeviceInfo {
                id,
                name,
                is_input,
                is_default,
                is_bluetooth,
                native_sample_rate_hz: rate,
                native_channels: channels,
                layout: classify_speaker_layout(channels, mask),
            });
        }
    }

    Ok(out)
}

pub fn device_id(dev: &IMMDevice) -> Option<String> {
    unsafe {
        let pwstr: PWSTR = dev.GetId().ok()?;
        let s = pwstr.to_string().ok();
        CoTaskMemFree(Some(pwstr.0.cast()));
        s
    }
}

pub fn device_friendly_name(dev: &IMMDevice) -> Option<String> {
    unsafe {
        let store = dev.OpenPropertyStore(STGM_READ).ok()?;
        let mut prop = store.GetValue(&PKEY_Device_FriendlyName).ok()?;
        let text = prop.to_string();
        let _ = PropVariantClear(&mut prop);
        if text.trim().is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

pub fn query_native_mix_format(dev: &IMMDevice) -> Option<(u32, u16, u32)> {
    unsafe {
        let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).ok()?;
        let fmt_ptr = client.GetMixFormat().ok()?;
        if fmt_ptr.is_null() {
            return None;
        }
        let wf = &*fmt_ptr;
        let rate = wf.nSamplesPerSec;
        let channels = wf.nChannels;
        let mask = extract_channel_mask(wf);
        CoTaskMemFree(Some(fmt_ptr.cast()));
        Some((rate, channels, mask))
    }
}

pub fn extract_channel_mask(wf: &WAVEFORMATEX) -> u32 {
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    if wf.wFormatTag == WAVE_FORMAT_EXTENSIBLE
        && usize::from(wf.cbSize) >= size_of::<WAVEFORMATEXTENSIBLE>() - size_of::<WAVEFORMATEX>()
    {
        let ext = unsafe { &*(wf as *const WAVEFORMATEX).cast::<WAVEFORMATEXTENSIBLE>() };
        ext.dwChannelMask
    } else {
        match wf.nChannels {
            1 => 0x4,
            2 => 0x3,
            _ => 0,
        }
    }
}

/// DEVPKEY_Device_EnumeratorName (`{A45C254E-DF1C-4EFD-8020-67D146A850E0}`, pid 24).
const PKEY_DEVICE_ENUMERATOR_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: GUID::from_u128(0xa45c_254e_df1c_4efd_8020_67d1_46a8_50e0),
    pid: 24,
};

fn is_bluetooth_endpoint(dev: &IMMDevice, id: &str, friendly_name: &str) -> bool {
    if looks_like_bluetooth(friendly_name) || looks_like_bluetooth(id) {
        return true;
    }
    unsafe {
        if let Ok(store) = dev.OpenPropertyStore(STGM_READ) {
            if let Ok(mut prop) = store.GetValue(&PKEY_DEVICE_ENUMERATOR_NAME) {
                let text = prop.to_string();
                let _ = PropVariantClear(&mut prop);
                let upper = text.to_ascii_uppercase();
                if upper.contains("BTHENUM")
                    || upper.contains("BTHHFENUM")
                    || upper.starts_with("BTH")
                {
                    return true;
                }
            }
        }
    }
    false
}

pub fn looks_like_bluetooth(name: &str) -> bool {
    let l = name.to_ascii_lowercase();
    l.contains("bluetooth")
        || l.contains("hands-free")
        || l.contains("bthhf")
        || l.contains("bthenum")
        || l.contains("a2dp")
        || l.contains("airpods")
        || l.contains("wh-1000")
        || l.contains("wf-1000")
        || l.contains("bose qc")
        || l.contains("quietcomfort")
        || l.contains("buds")
        || l.contains("soundcore")
        || l.contains("momentum")
}

/// Checks whether the active default playback & mic devices belong to the same Bluetooth headset
/// (ZergVOD Lesson #16: warns user so they can pick `Microphone: None` to preserve A2DP Hi-Fi).
pub fn detect_same_bluetooth_headset(devices: &[AudioDeviceInfo]) -> Option<String> {
    let def_out = devices
        .iter()
        .find(|d| !d.is_input && d.is_default && d.is_bluetooth)?;
    let def_in = devices
        .iter()
        .find(|d| d.is_input && d.is_default && d.is_bluetooth)?;
    // Match shared headset model prefix (e.g. "AirPods Pro" / "WH-1000XM5").
    let out_tok = def_out.name.split('(').nth(1).unwrap_or(&def_out.name);
    let in_tok = def_in.name.split('(').nth(1).unwrap_or(&def_in.name);
    let out_clean = out_tok.trim_end_matches(')').trim();
    let in_clean = in_tok.trim_end_matches(')').trim();
    if !out_clean.is_empty()
        && (out_clean.eq_ignore_ascii_case(in_clean)
            || out_clean
                .to_ascii_lowercase()
                .contains(&in_clean.to_ascii_lowercase())
            || in_clean
                .to_ascii_lowercase()
                .contains(&out_clean.to_ascii_lowercase()))
    {
        return Some(format!(
            "Playback ({}) and Microphone ({}) appear to be the same Bluetooth headset. Opening the mic may force muffled Hands-Free audio; set Microphone to None to preserve Hi-Fi stereo.",
            def_out.name, def_in.name
        ));
    }
    None
}

/// Returns human-readable layout label for UI diagnostics ("Test audio").
pub fn format_layout_label(layout: SpeakerLayout) -> &'static str {
    match layout {
        SpeakerLayout::Mono => "Mono",
        SpeakerLayout::Stereo => "Stereo",
        SpeakerLayout::Surround21 => "2.1",
        SpeakerLayout::Quad => "Quad",
        SpeakerLayout::Surround51 => "5.1",
        SpeakerLayout::Surround51Side => "5.1 Side",
        SpeakerLayout::Surround71 => "7.1",
        SpeakerLayout::Atmos714 => "7.1.4 Atmos",
        SpeakerLayout::Unknown(_) => "Multi-Ch",
    }
}
