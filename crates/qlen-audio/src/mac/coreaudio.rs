use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use crate::dsp::classify_speaker_layout;
use crate::{AudioDeviceInfo, AudioError, AudioResult};

type OSStatus = i32;
type AudioObjectID = u32;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;

const K_AUDIO_OBJECT_SYSTEM_OBJECT: AudioObjectID = 1;
const K_AUDIO_HARDWARE_PROP_DEVICES: u32 = u32::from_be_bytes(*b"dev#");
const K_AUDIO_HARDWARE_PROP_DEFAULT_INPUT: u32 = u32::from_be_bytes(*b"dIn ");
const K_AUDIO_HARDWARE_PROP_DEFAULT_OUTPUT: u32 = u32::from_be_bytes(*b"dOut");
const K_AUDIO_DEVICE_PROP_NAME_CF: u32 = u32::from_be_bytes(*b"lnam");
const K_AUDIO_DEVICE_PROP_NOMINAL_RATE: u32 = u32::from_be_bytes(*b"nsrt");
const K_AUDIO_DEVICE_PROP_TRANSPORT: u32 = u32::from_be_bytes(*b"tran");
const K_AUDIO_DEVICE_PROP_STREAM_CONFIG: u32 = u32::from_be_bytes(*b"slay");

const K_AUDIO_OBJECT_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const K_AUDIO_OBJECT_SCOPE_INPUT: u32 = u32::from_be_bytes(*b"inpt");
const K_AUDIO_OBJECT_SCOPE_OUTPUT: u32 = u32::from_be_bytes(*b"outp");
const K_AUDIO_TRANSPORT_BLUETOOTH: u32 = u32::from_be_bytes(*b"blue");
const K_AUDIO_TRANSPORT_BLUETOOTH_LE: u32 = u32::from_be_bytes(*b"blea");
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

#[repr(C)]
struct AudioBuffer {
    number_channels: u32,
    data_byte_size: u32,
    data: *mut c_void,
}

#[repr(C)]
struct AudioBufferListHeader {
    number_buffers: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyDataSize(
        object_id: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        out_size: *mut u32,
    ) -> OSStatus;
    fn AudioObjectGetPropertyData(
        object_id: AudioObjectID,
        address: *const AudioObjectPropertyAddress,
        qualifier_size: u32,
        qualifier: *const c_void,
        io_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFStringGetLength(s: CFStringRef) -> isize;
    fn CFStringGetCString(
        s: CFStringRef,
        buffer: *mut i8,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
}

/// Enumerates CoreAudio input & output devices with native sample rates, channel counts,
/// and hardware Bluetooth transport detection (ZergVOD Lesson #16).
pub fn list_coreaudio_devices() -> AudioResult<Vec<AudioDeviceInfo>> {
    let default_in = get_default_device(K_AUDIO_HARDWARE_PROP_DEFAULT_INPUT);
    let default_out = get_default_device(K_AUDIO_HARDWARE_PROP_DEFAULT_OUTPUT);

    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_HARDWARE_PROP_DEVICES,
        scope: K_AUDIO_OBJECT_SCOPE_GLOBAL,
        element: 0,
    };
    let mut byte_size = 0u32;
    let st = unsafe {
        AudioObjectGetPropertyDataSize(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut byte_size,
        )
    };
    if st != 0 || byte_size == 0 {
        return Err(AudioError::InitFailed(format!(
            "CoreAudio device list size query failed ({st})"
        )));
    }

    let count = (byte_size as usize) / size_of::<AudioObjectID>();
    let mut ids = vec![0u32; count];
    let st2 = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut byte_size,
            ids.as_mut_ptr().cast(),
        )
    };
    if st2 != 0 {
        return Err(AudioError::InitFailed(format!(
            "CoreAudio device list fetch failed ({st2})"
        )));
    }

    let mut out = Vec::new();
    for id in ids {
        let name = get_device_name(id).unwrap_or_else(|| format!("Audio Device {id}"));
        let rate = get_nominal_sample_rate(id).unwrap_or(48_000);
        let is_bt = is_bluetooth_transport(id);

        for (scope, is_input) in [
            (K_AUDIO_OBJECT_SCOPE_OUTPUT, false),
            (K_AUDIO_OBJECT_SCOPE_INPUT, true),
        ] {
            let channels = count_channels_in_scope(id, scope);
            if channels == 0 {
                continue;
            }
            let is_default = if is_input {
                default_in == Some(id)
            } else {
                default_out == Some(id)
            };
            out.push(AudioDeviceInfo {
                id: id.to_string(),
                name: name.clone(),
                is_input,
                is_default,
                is_bluetooth: is_bt,
                native_sample_rate_hz: rate,
                native_channels: channels,
                layout: classify_speaker_layout(channels, 0),
            });
        }
    }

    Ok(out)
}

fn get_default_device(selector: u32) -> Option<AudioObjectID> {
    let addr = AudioObjectPropertyAddress {
        selector,
        scope: K_AUDIO_OBJECT_SCOPE_GLOBAL,
        element: 0,
    };
    let mut id: AudioObjectID = 0;
    let mut sz = size_of::<AudioObjectID>() as u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            K_AUDIO_OBJECT_SYSTEM_OBJECT,
            &addr,
            0,
            ptr::null(),
            &mut sz,
            (&mut id as *mut AudioObjectID).cast(),
        )
    };
    (st == 0 && id != 0).then_some(id)
}

fn get_device_name(id: AudioObjectID) -> Option<String> {
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROP_NAME_CF,
        scope: K_AUDIO_OBJECT_SCOPE_GLOBAL,
        element: 0,
    };
    let mut cf: CFStringRef = ptr::null();
    let mut sz = size_of::<CFStringRef>() as u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut sz,
            (&mut cf as *mut CFStringRef).cast(),
        )
    };
    if st != 0 || cf.is_null() {
        return None;
    }
    let len = unsafe { CFStringGetLength(cf) };
    let mut out = None;
    if len > 0 {
        let cap = (len as usize) * 4 + 1;
        let mut buf = vec![0i8; cap];
        if unsafe {
            CFStringGetCString(
                cf,
                buf.as_mut_ptr(),
                cap as isize,
                K_CF_STRING_ENCODING_UTF8,
            )
        } {
            let bytes: Vec<u8> = buf
                .into_iter()
                .take_while(|&b| b != 0)
                .map(|b| b as u8)
                .collect();
            out = String::from_utf8(bytes).ok();
        }
    }
    unsafe { CFRelease(cf) };
    out
}

fn get_nominal_sample_rate(id: AudioObjectID) -> Option<u32> {
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROP_NOMINAL_RATE,
        scope: K_AUDIO_OBJECT_SCOPE_GLOBAL,
        element: 0,
    };
    let mut rate = 0.0f64;
    let mut sz = size_of::<f64>() as u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut sz,
            (&mut rate as *mut f64).cast(),
        )
    };
    (st == 0 && rate > 1000.0).then_some(rate.round() as u32)
}

fn is_bluetooth_transport(id: AudioObjectID) -> bool {
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROP_TRANSPORT,
        scope: K_AUDIO_OBJECT_SCOPE_GLOBAL,
        element: 0,
    };
    let mut transport = 0u32;
    let mut sz = size_of::<u32>() as u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            id,
            &addr,
            0,
            ptr::null(),
            &mut sz,
            (&mut transport as *mut u32).cast(),
        )
    };
    st == 0
        && (transport == K_AUDIO_TRANSPORT_BLUETOOTH || transport == K_AUDIO_TRANSPORT_BLUETOOTH_LE)
}

fn count_channels_in_scope(id: AudioObjectID, scope: u32) -> u16 {
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROP_STREAM_CONFIG,
        scope,
        element: 0,
    };
    let mut sz = 0u32;
    if unsafe { AudioObjectGetPropertyDataSize(id, &addr, 0, ptr::null(), &mut sz) } != 0
        || (sz as usize) < size_of::<AudioBufferListHeader>()
    {
        return 0;
    }
    let mut raw = vec![0u64; (sz as usize).div_ceil(8)];
    if unsafe {
        AudioObjectGetPropertyData(id, &addr, 0, ptr::null(), &mut sz, raw.as_mut_ptr().cast())
    } != 0
    {
        return 0;
    }
    let header = unsafe { &*(raw.as_ptr().cast::<AudioBufferListHeader>()) };
    let num_buffers = header.number_buffers as usize;
    let buffers_offset = size_of::<u64>(); // 8-byte aligned mBuffers[0] on 64-bit macOS
    let mut channels = 0u32;
    for i in 0..num_buffers {
        let off = buffers_offset + i * size_of::<AudioBuffer>();
        if off + size_of::<AudioBuffer>() > (sz as usize) {
            break;
        }
        let ab = unsafe { &*((raw.as_ptr().cast::<u8>()).add(off).cast::<AudioBuffer>()) };
        channels = channels.saturating_add(ab.number_channels);
    }
    channels.min(u32::from(u16::MAX)) as u16
}
