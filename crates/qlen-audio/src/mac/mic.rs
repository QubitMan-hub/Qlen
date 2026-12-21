use std::ffi::c_void;
use std::mem::size_of;
use std::ptr;

use parking_lot::Mutex;
use qlen_core::shared_monotonic_us;

use crate::dsp::{
    AdaptiveMicGate, BurstJitterTracker, CleanMicDenoiser, XlrAutoCenter, TARGET_SAMPLE_RATE,
};
use crate::{AudioCaptureStream, AudioError, AudioPacketPcm, AudioResult};

type OSStatus = i32;
type AudioQueueRef = *mut c_void;
type CFTypeRef = *const c_void;
type CFStringRef = *const c_void;

const K_AUDIO_FORMAT_LINEAR_PCM: u32 = u32::from_be_bytes(*b"lpcm");
const K_AUDIO_FORMAT_FLAG_IS_FLOAT: u32 = 1 << 0;
const K_AUDIO_FORMAT_FLAG_IS_PACKED: u32 = 1 << 3;
const K_AUDIO_QUEUE_PROPERTY_CURRENT_DEVICE: u32 = u32::from_be_bytes(*b"aqcd");
const K_AUDIO_DEVICE_PROP_UID: u32 = u32::from_be_bytes(*b"uid ");
const K_AUDIO_OBJECT_SCOPE_GLOBAL: u32 = u32::from_be_bytes(*b"glob");
const NUM_QUEUE_BUFFERS: usize = 4;
const BUFFER_FRAMES: usize = 960; // 20 ms at 48 kHz

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct AudioStreamBasicDescription {
    sample_rate: f64,
    format_id: u32,
    format_flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bytes_per_frame: u32,
    channels_per_frame: u32,
    bits_per_channel: u32,
    reserved: u32,
}

#[repr(C)]
struct AudioQueueBuffer {
    audio_data_bytes_capacity: u32,
    audio_data: *mut c_void,
    audio_data_byte_size: u32,
    user_data: *mut c_void,
    packet_description_capacity: u32,
    packet_descriptions: *mut c_void,
    packet_description_count: u32,
}

#[repr(C)]
struct AudioObjectPropertyAddress {
    selector: u32,
    scope: u32,
    element: u32,
}

type AudioQueueInputCallback = extern "C" fn(
    in_user_data: *mut c_void,
    in_aq: AudioQueueRef,
    in_buffer: *mut AudioQueueBuffer,
    in_start_time: *const c_void,
    in_number_packet_descriptions: u32,
    in_packet_descs: *const c_void,
);

#[link(name = "AudioToolbox", kind = "framework")]
extern "C" {
    fn AudioQueueNewInput(
        in_format: *const AudioStreamBasicDescription,
        in_callback_proc: AudioQueueInputCallback,
        in_user_data: *mut c_void,
        in_callback_run_loop: CFTypeRef,
        in_callback_run_loop_mode: CFStringRef,
        in_flags: u32,
        out_aq: *mut AudioQueueRef,
    ) -> OSStatus;
    fn AudioQueueSetProperty(
        in_aq: AudioQueueRef,
        in_id: u32,
        in_data: *const c_void,
        in_data_size: u32,
    ) -> OSStatus;
    fn AudioQueueAllocateBuffer(
        in_aq: AudioQueueRef,
        in_buffer_byte_size: u32,
        out_buffer: *mut *mut AudioQueueBuffer,
    ) -> OSStatus;
    fn AudioQueueEnqueueBuffer(
        in_aq: AudioQueueRef,
        in_buffer: *mut AudioQueueBuffer,
        in_num_packet_descs: u32,
        in_packet_descs: *const c_void,
    ) -> OSStatus;
    fn AudioQueueStart(in_aq: AudioQueueRef, in_start_time: *const c_void) -> OSStatus;
    fn AudioQueueStop(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
    fn AudioQueueDispose(in_aq: AudioQueueRef, in_immediate: u8) -> OSStatus;
}

#[link(name = "CoreAudio", kind = "framework")]
extern "C" {
    fn AudioObjectGetPropertyData(
        object_id: u32,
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
}

struct MicCallbackState {
    queue: Mutex<Vec<AudioPacketPcm>>,
    xlr: Mutex<XlrAutoCenter>,
    gate: Mutex<AdaptiveMicGate>,
    denoiser: Mutex<CleanMicDenoiser>,
    jitter: Mutex<BurstJitterTracker>,
}

extern "C" fn on_mic_buffer(
    in_user_data: *mut c_void,
    in_aq: AudioQueueRef,
    in_buffer: *mut AudioQueueBuffer,
    _in_start_time: *const c_void,
    _in_num_packets: u32,
    _in_packet_descs: *const c_void,
) {
    if in_user_data.is_null() || in_buffer.is_null() {
        return;
    }
    let state = unsafe { &*(in_user_data as *const MicCallbackState) };
    let buf = unsafe { &*in_buffer };
    let sample_count = (buf.audio_data_byte_size as usize) / size_of::<f32>();
    if sample_count >= 2 && !buf.audio_data.is_null() {
        let raw = unsafe { std::slice::from_raw_parts(buf.audio_data.cast::<f32>(), sample_count) };
        let mut stereo = raw.to_vec();
        let frames = stereo.len() / 2;

        state.xlr.lock().process_in_place(&mut stereo);
        state.denoiser.lock().process_in_place(&mut stereo);
        state.gate.lock().process_in_place(&mut stereo);
        let is_silent = stereo.iter().all(|&s| s.abs() < 1e-5);
        let pts_us = state
            .jitter
            .lock()
            .align_pts_us(shared_monotonic_us(), frames, is_silent);

        let mut q = state.queue.lock();
        if q.len() >= 128 {
            q.remove(0);
        }
        q.push(AudioPacketPcm {
            pts_us,
            sample_rate: TARGET_SAMPLE_RATE,
            stereo_f32: stereo,
        });
    }

    unsafe {
        let _ = AudioQueueEnqueueBuffer(in_aq, in_buffer, 0, ptr::null());
    }
}

/// Real CoreAudio `AudioQueueNewInput` microphone capture stream routed through Qlen's
/// `XlrAutoCenter`, `CleanMicDenoiser` (nnnoiseless), `AdaptiveMicGate`, and `BurstJitterTracker`.
pub struct CoreAudioMicStream {
    aq: AudioQueueRef,
    state: Box<MicCallbackState>,
    stopped: bool,
}

unsafe impl Send for CoreAudioMicStream {}

impl CoreAudioMicStream {
    pub fn start(
        device_id: Option<&str>,
        xlr_auto_center: bool,
        mic_gate_enabled: bool,
        clean_mic_rnnoise: bool,
    ) -> AudioResult<Self> {
        let asbd = AudioStreamBasicDescription {
            sample_rate: f64::from(TARGET_SAMPLE_RATE),
            format_id: K_AUDIO_FORMAT_LINEAR_PCM,
            format_flags: K_AUDIO_FORMAT_FLAG_IS_FLOAT | K_AUDIO_FORMAT_FLAG_IS_PACKED,
            bytes_per_packet: (2 * size_of::<f32>()) as u32,
            frames_per_packet: 1,
            bytes_per_frame: (2 * size_of::<f32>()) as u32,
            channels_per_frame: 2,
            bits_per_channel: 32,
            reserved: 0,
        };

        let state = Box::new(MicCallbackState {
            queue: Mutex::new(Vec::with_capacity(64)),
            xlr: Mutex::new(XlrAutoCenter::new(xlr_auto_center)),
            gate: Mutex::new(AdaptiveMicGate::new(TARGET_SAMPLE_RATE, mic_gate_enabled)),
            denoiser: Mutex::new(CleanMicDenoiser::new(clean_mic_rnnoise)),
            jitter: Mutex::new(BurstJitterTracker::new(TARGET_SAMPLE_RATE)),
        });
        let user_data = (state.as_ref() as *const MicCallbackState) as *mut c_void;

        let mut aq: AudioQueueRef = ptr::null_mut();
        let st = unsafe {
            AudioQueueNewInput(
                &asbd,
                on_mic_buffer,
                user_data,
                ptr::null(),
                ptr::null(),
                0,
                &mut aq,
            )
        };
        if st != 0 || aq.is_null() {
            return Err(AudioError::InitFailed(format!(
                "CoreAudio AudioQueueNewInput failed ({st}); check macOS Microphone permission"
            )));
        }

        if let Some(dev_str) = device_id {
            if let Ok(obj_id) = dev_str.parse::<u32>() {
                if let Some(uid_cf) = copy_device_uid_cf(obj_id) {
                    unsafe {
                        let _ = AudioQueueSetProperty(
                            aq,
                            K_AUDIO_QUEUE_PROPERTY_CURRENT_DEVICE,
                            (&uid_cf as *const CFStringRef).cast(),
                            size_of::<CFStringRef>() as u32,
                        );
                        CFRelease(uid_cf);
                    }
                }
            }
        }

        let buf_bytes = (BUFFER_FRAMES * 2 * size_of::<f32>()) as u32;
        for _ in 0..NUM_QUEUE_BUFFERS {
            let mut buf_ptr: *mut AudioQueueBuffer = ptr::null_mut();
            let ast = unsafe { AudioQueueAllocateBuffer(aq, buf_bytes, &mut buf_ptr) };
            if ast != 0 || buf_ptr.is_null() {
                unsafe {
                    let _ = AudioQueueDispose(aq, 1);
                }
                return Err(AudioError::InitFailed(format!(
                    "AudioQueueAllocateBuffer failed ({ast})"
                )));
            }
            unsafe {
                let _ = AudioQueueEnqueueBuffer(aq, buf_ptr, 0, ptr::null());
            }
        }

        let start_st = unsafe { AudioQueueStart(aq, ptr::null()) };
        if start_st != 0 {
            unsafe {
                let _ = AudioQueueDispose(aq, 1);
            }
            return Err(AudioError::InitFailed(format!(
                "AudioQueueStart failed ({start_st})"
            )));
        }

        Ok(Self {
            aq,
            state,
            stopped: false,
        })
    }
}

impl AudioCaptureStream for CoreAudioMicStream {
    fn drain_packets(&mut self) -> Vec<AudioPacketPcm> {
        let mut q = self.state.queue.lock();
        std::mem::take(&mut *q)
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            if !self.aq.is_null() {
                unsafe {
                    let _ = AudioQueueStop(self.aq, 1);
                    let _ = AudioQueueDispose(self.aq, 1);
                }
                self.aq = ptr::null_mut();
            }
        }
    }
}

impl Drop for CoreAudioMicStream {
    fn drop(&mut self) {
        self.stop();
    }
}

fn copy_device_uid_cf(device_id: u32) -> Option<CFStringRef> {
    let addr = AudioObjectPropertyAddress {
        selector: K_AUDIO_DEVICE_PROP_UID,
        scope: K_AUDIO_OBJECT_SCOPE_GLOBAL,
        element: 0,
    };
    let mut cf: CFStringRef = ptr::null();
    let mut sz = size_of::<CFStringRef>() as u32;
    let st = unsafe {
        AudioObjectGetPropertyData(
            device_id,
            &addr,
            0,
            ptr::null(),
            &mut sz,
            (&mut cf as *mut CFStringRef).cast(),
        )
    };
    (st == 0 && !cf.is_null()).then_some(cf)
}
