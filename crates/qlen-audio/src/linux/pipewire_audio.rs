use std::ffi::{c_char, c_int, c_void, CString};
use std::process::Command;
use std::ptr;

use libloading::Library;
use parking_lot::Mutex;
use qlen_core::shared_monotonic_us;
use tracing::{debug, warn};

use crate::dsp::{
    AdaptiveMicGate, BurstJitterTracker, CleanMicDenoiser, XlrAutoCenter, TARGET_SAMPLE_RATE,
};
use crate::{AudioCaptureStream, AudioError, AudioPacketPcm, AudioResult, AudioSourceSpec};

const PW_DIRECTION_INPUT: u32 = 0;
const PW_ID_ANY: u32 = u32::MAX;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_STREAM_FLAG_RT_PROCESS: u32 = 1 << 4;

const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x0004_0003;
const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_AUDIO_FORMAT: u32 = 0x10001;
const SPA_FORMAT_AUDIO_RATE: u32 = 0x10003;
const SPA_FORMAT_AUDIO_CHANNELS: u32 = 0x10004;

const SPA_MEDIA_TYPE_AUDIO: u32 = 1;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;
const SPA_AUDIO_FORMAT_F32_LE: u32 = 0x11B; // SPA_AUDIO_FORMAT_F32 = F32_LE on little-endian

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    data_type: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<extern "C" fn(*mut c_void)>,
    state_changed: Option<extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<extern "C" fn(*mut c_void, u32, *const c_void)>,
    add_buffer: Option<extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<extern "C" fn(*mut c_void)>,
    drained: Option<extern "C" fn(*mut c_void)>,
    command: Option<extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<extern "C" fn(*mut c_void)>,
}

type FnPwInit = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type FnPwThreadLoopNew = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
type FnPwThreadLoopDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopGetLoop = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnPwThreadLoopStart = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnPwThreadLoopStop = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopLock = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopUnlock = unsafe extern "C" fn(*mut c_void);
type FnPwPropertiesNew = unsafe extern "C" fn(*const c_char, ...) -> *mut c_void;
type FnPwPropertiesSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char) -> c_int;
type FnPwStreamNewSimple = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    *mut c_void,
    *const PwStreamEvents,
    *mut c_void,
) -> *mut c_void;
type FnPwStreamConnect =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const *const c_void, u32) -> c_int;
type FnPwStreamDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwStreamDequeueBuffer = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type FnPwStreamQueueBuffer = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;

struct PwAudioApi {
    _lib: Library,
    pw_init: FnPwInit,
    pw_thread_loop_new: FnPwThreadLoopNew,
    pw_thread_loop_destroy: FnPwThreadLoopDestroy,
    pw_thread_loop_get_loop: FnPwThreadLoopGetLoop,
    pw_thread_loop_start: FnPwThreadLoopStart,
    pw_thread_loop_stop: FnPwThreadLoopStop,
    pw_thread_loop_lock: FnPwThreadLoopLock,
    pw_thread_loop_unlock: FnPwThreadLoopUnlock,
    pw_properties_new: FnPwPropertiesNew,
    pw_properties_set: FnPwPropertiesSet,
    pw_stream_new_simple: FnPwStreamNewSimple,
    pw_stream_connect: FnPwStreamConnect,
    pw_stream_destroy: FnPwStreamDestroy,
    pw_stream_dequeue_buffer: FnPwStreamDequeueBuffer,
    pw_stream_queue_buffer: FnPwStreamQueueBuffer,
}

impl PwAudioApi {
    fn load() -> AudioResult<Self> {
        let lib = unsafe {
            Library::new("libpipewire-0.3.so.0")
                .or_else(|_| Library::new("libpipewire-0.3.so"))
                .map_err(|e| {
                    AudioError::InitFailed(format!(
                        "libpipewire-0.3.so.0 not available for Linux audio capture: {e}"
                    ))
                })?
        };
        unsafe {
            Ok(Self {
                pw_init: *lib.get(b"pw_init\0").map_err(sym_err)?,
                pw_thread_loop_new: *lib.get(b"pw_thread_loop_new\0").map_err(sym_err)?,
                pw_thread_loop_destroy: *lib.get(b"pw_thread_loop_destroy\0").map_err(sym_err)?,
                pw_thread_loop_get_loop: *lib.get(b"pw_thread_loop_get_loop\0").map_err(sym_err)?,
                pw_thread_loop_start: *lib.get(b"pw_thread_loop_start\0").map_err(sym_err)?,
                pw_thread_loop_stop: *lib.get(b"pw_thread_loop_stop\0").map_err(sym_err)?,
                pw_thread_loop_lock: *lib.get(b"pw_thread_loop_lock\0").map_err(sym_err)?,
                pw_thread_loop_unlock: *lib.get(b"pw_thread_loop_unlock\0").map_err(sym_err)?,
                pw_properties_new: *lib.get(b"pw_properties_new\0").map_err(sym_err)?,
                pw_properties_set: *lib.get(b"pw_properties_set\0").map_err(sym_err)?,
                pw_stream_new_simple: *lib.get(b"pw_stream_new_simple\0").map_err(sym_err)?,
                pw_stream_connect: *lib.get(b"pw_stream_connect\0").map_err(sym_err)?,
                pw_stream_destroy: *lib.get(b"pw_stream_destroy\0").map_err(sym_err)?,
                pw_stream_dequeue_buffer: *lib
                    .get(b"pw_stream_dequeue_buffer\0")
                    .map_err(sym_err)?,
                pw_stream_queue_buffer: *lib.get(b"pw_stream_queue_buffer\0").map_err(sym_err)?,
                _lib: lib,
            })
        }
    }
}

fn sym_err(e: libloading::Error) -> AudioError {
    AudioError::InitFailed(format!("PipeWire audio symbol lookup failed: {e}"))
}

const RT_RING_SLOTS: usize = 64;
const RT_SLOT_MAX_SAMPLES: usize = 4096 * 2; // Up to 4096 stereo f32 frames (~85 ms) pre-allocated

struct RawAudioSlot {
    pts_us: i64,
    len: usize,
    samples: Vec<f32>,
}

struct PreallocatedAudioRing {
    slots: Vec<RawAudioSlot>,
    read_idx: usize,
    write_idx: usize,
    count: usize,
}

impl PreallocatedAudioRing {
    fn new() -> Self {
        let mut slots = Vec::with_capacity(RT_RING_SLOTS);
        for _ in 0..RT_RING_SLOTS {
            slots.push(RawAudioSlot {
                pts_us: 0,
                len: 0,
                samples: vec![0.0f32; RT_SLOT_MAX_SAMPLES],
            });
        }
        Self {
            slots,
            read_idx: 0,
            write_idx: 0,
            count: 0,
        }
    }

    /// Zero-allocation write for the PipeWire RT thread.
    fn push_copy(&mut self, pts_us: i64, src: &[f32]) {
        let copy_len = src.len().min(RT_SLOT_MAX_SAMPLES) & !1;
        if copy_len < 2 {
            return;
        }
        if self.count == RT_RING_SLOTS {
            self.read_idx = (self.read_idx + 1) % RT_RING_SLOTS;
            self.count -= 1;
        }
        let slot = &mut self.slots[self.write_idx];
        slot.pts_us = pts_us;
        slot.len = copy_len;
        slot.samples[..copy_len].copy_from_slice(&src[..copy_len]);
        self.write_idx = (self.write_idx + 1) % RT_RING_SLOTS;
        self.count += 1;
    }

    fn drain_into(&mut self, out: &mut Vec<(i64, Vec<f32>)>) {
        while self.count > 0 {
            let slot = &self.slots[self.read_idx];
            out.push((slot.pts_us, slot.samples[..slot.len].to_vec()));
            self.read_idx = (self.read_idx + 1) % RT_RING_SLOTS;
            self.count -= 1;
        }
    }
}

struct PwAudioCallbackCtx {
    stream: *mut c_void,
    dequeue_fn: FnPwStreamDequeueBuffer,
    queue_fn: FnPwStreamQueueBuffer,
    ring: Mutex<PreallocatedAudioRing>,
}

fn safe_audio_chunk_sample_count(maxsize: usize, offset: usize, byte_size: usize) -> usize {
    let clamped_bytes = maxsize.saturating_sub(offset).min(byte_size);
    (clamped_bytes / std::mem::size_of::<f32>()) & !1
}

extern "C" fn on_pw_audio_process(user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_data as *const PwAudioCallbackCtx) };
    if ctx.stream.is_null() {
        return;
    }
    let pw_buf = unsafe { (ctx.dequeue_fn)(ctx.stream) };
    if pw_buf.is_null() {
        return;
    }

    let spa_buf = unsafe { (*pw_buf).buffer };
    if !spa_buf.is_null()
        && unsafe { (*spa_buf).n_datas } > 0
        && !unsafe { (*spa_buf).datas }.is_null()
    {
        let data0 = unsafe { &*(*spa_buf).datas };
        if !data0.data.is_null() && !data0.chunk.is_null() {
            let chunk = unsafe { &*data0.chunk };
            let offset = chunk.offset as usize;
            let sample_count =
                safe_audio_chunk_sample_count(data0.maxsize as usize, offset, chunk.size as usize);
            if sample_count >= 2 {
                // Use non-blocking `try_lock` + pre-allocated ring so the PipeWire RT thread
                // never blocks, allocates, or runs RNNoise DSP!
                let raw_bytes = unsafe { data0.data.cast::<u8>().add(offset) };
                if (raw_bytes as usize).is_multiple_of(std::mem::align_of::<f32>()) {
                    let raw = unsafe {
                        std::slice::from_raw_parts(raw_bytes.cast::<f32>(), sample_count)
                    };
                    if let Some(mut ring) = ctx.ring.try_lock() {
                        ring.push_copy(shared_monotonic_us(), raw);
                    }
                }
            }
        }
    }

    unsafe {
        let _ = (ctx.queue_fn)(ctx.stream, pw_buf);
    }
}

extern "C" fn on_pw_audio_state(
    _user_data: *mut c_void,
    _old: c_int,
    new_state: c_int,
    error: *const c_char,
) {
    if new_state < 0 {
        let msg = if error.is_null() {
            "PipeWire audio stream error".to_string()
        } else {
            unsafe {
                std::ffi::CStr::from_ptr(error)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        warn!(error = %msg, "PipeWire audio capture state error");
    }
}

fn build_audio_f32_stereo_48k_pod() -> Vec<u32> {
    let mut pod: Vec<u32> = vec![
        0, // size patched at end
        SPA_TYPE_OBJECT,
        SPA_TYPE_OBJECT_FORMAT,
        SPA_PARAM_ENUM_FORMAT,
        // mediaType = audio
        SPA_FORMAT_MEDIA_TYPE,
        0,
        4,
        SPA_TYPE_ID,
        SPA_MEDIA_TYPE_AUDIO,
        0,
        // mediaSubtype = raw
        SPA_FORMAT_MEDIA_SUBTYPE,
        0,
        4,
        SPA_TYPE_ID,
        SPA_MEDIA_SUBTYPE_RAW,
        0,
        // format = F32_LE
        SPA_FORMAT_AUDIO_FORMAT,
        0,
        4,
        SPA_TYPE_ID,
        SPA_AUDIO_FORMAT_F32_LE,
        0,
        // rate = 48000
        SPA_FORMAT_AUDIO_RATE,
        0,
        4,
        SPA_TYPE_INT,
        TARGET_SAMPLE_RATE,
        0,
        // channels = 2
        SPA_FORMAT_AUDIO_CHANNELS,
        0,
        4,
        SPA_TYPE_INT,
        2,
        0,
    ];
    pod[0] = ((pod.len() - 2) * 4) as u32;
    pod
}

/// Resolves a PipeWire node target name for a specific application PID (for per-app audio capture).
fn find_pipewire_app_node_for_pid(pid: u32) -> Option<String> {
    let out = Command::new("pw-dump").output().ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let pid_needle = format!("\"application.process.id\": {pid}");
    let pid_needle_str = format!("\"application.process.id\": \"{pid}\"");
    for block in text.split("\"type\": \"PipeWire:Interface:Node\"") {
        if block.contains(&pid_needle) || block.contains(&pid_needle_str) {
            if let Some(pos) = block.find("\"node.name\": \"") {
                let rest = &block[pos + 14..];
                if let Some(end) = rest.find('"') {
                    return Some(rest[..end].to_string());
                }
            }
        }
    }
    None
}

/// Real Linux PipeWire audio capture stream (system sink monitor, per-app node isolation, or mic)
/// routed through `XlrAutoCenter`, `CleanMicDenoiser` (nnnoiseless), `AdaptiveMicGate`, and
/// `BurstJitterTracker`.
pub struct PipeWireAudioStream {
    api: PwAudioApi,
    thread_loop: *mut c_void,
    stream: *mut c_void,
    _events: Box<PwStreamEvents>,
    cb_ctx: Box<PwAudioCallbackCtx>,
    xlr: XlrAutoCenter,
    gate: AdaptiveMicGate,
    denoiser: CleanMicDenoiser,
    jitter: BurstJitterTracker,
    stopped: bool,
}

unsafe impl Send for PipeWireAudioStream {}

impl PipeWireAudioStream {
    pub fn start(
        source: AudioSourceSpec,
        xlr_auto_center: bool,
        mic_gate_enabled: bool,
        clean_mic_rnnoise: bool,
    ) -> AudioResult<Self> {
        let api = PwAudioApi::load()?;
        unsafe {
            (api.pw_init)(ptr::null_mut(), ptr::null_mut());
        }

        let is_mic = matches!(
            source,
            AudioSourceSpec::DefaultMic | AudioSourceSpec::MicDevice(_)
        );
        let loop_name = CString::new("qlen-pw-audio").unwrap_or_default();
        let thread_loop = unsafe { (api.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null()) };
        if thread_loop.is_null() {
            return Err(AudioError::InitFailed(
                "pw_thread_loop_new(audio) failed".into(),
            ));
        }
        let pw_loop = unsafe { (api.pw_thread_loop_get_loop)(thread_loop) };

        let k_type = CString::new("media.type").unwrap_or_default();
        let v_type = CString::new("Audio").unwrap_or_default();
        let k_cat = CString::new("media.category").unwrap_or_default();
        let v_cat = CString::new("Capture").unwrap_or_default();
        let k_role = CString::new("media.role").unwrap_or_default();
        let v_role =
            CString::new(if is_mic { "Communication" } else { "Screen" }).unwrap_or_default();
        let props = unsafe {
            (api.pw_properties_new)(
                k_type.as_ptr(),
                v_type.as_ptr(),
                k_cat.as_ptr(),
                v_cat.as_ptr(),
                k_role.as_ptr(),
                v_role.as_ptr(),
                ptr::null::<c_char>(),
            )
        };

        let set_prop = |k: &str, v: &str| {
            let ck = CString::new(k).unwrap_or_default();
            let cv = CString::new(v).unwrap_or_default();
            unsafe {
                let _ = (api.pw_properties_set)(props, ck.as_ptr(), cv.as_ptr());
            }
        };

        match &source {
            AudioSourceSpec::SystemLoopback => {
                set_prop("stream.capture.sink", "true");
            }
            AudioSourceSpec::LoopbackDevice(id) => {
                set_prop("stream.capture.sink", "true");
                set_prop("target.object", id);
            }
            AudioSourceSpec::ProcessLoopback { pid, .. } => {
                set_prop("stream.capture.sink", "true");
                if let Some(node_name) = find_pipewire_app_node_for_pid(*pid) {
                    set_prop("target.object", &node_name);
                }
            }
            AudioSourceSpec::DefaultMic => {}
            AudioSourceSpec::MicDevice(id) => {
                set_prop("target.object", id);
            }
        }

        let mut cb_ctx = Box::new(PwAudioCallbackCtx {
            stream: ptr::null_mut(),
            dequeue_fn: api.pw_stream_dequeue_buffer,
            queue_fn: api.pw_stream_queue_buffer,
            ring: Mutex::new(PreallocatedAudioRing::new()),
        });

        let events = Box::new(PwStreamEvents {
            version: 2,
            destroy: None,
            state_changed: Some(on_pw_audio_state),
            control_info: None,
            io_changed: None,
            param_changed: None,
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_pw_audio_process),
            drained: None,
            command: None,
            trigger_done: None,
        });

        let ctx_ptr = (cb_ctx.as_mut() as *mut PwAudioCallbackCtx) as *mut c_void;
        let stream_name =
            CString::new(format!("qlen-audio-{:?}", source.role())).unwrap_or_default();
        let stream = unsafe {
            (api.pw_stream_new_simple)(
                pw_loop,
                stream_name.as_ptr(),
                props,
                events.as_ref(),
                ctx_ptr,
            )
        };
        if stream.is_null() {
            unsafe { (api.pw_thread_loop_destroy)(thread_loop) };
            return Err(AudioError::InitFailed(
                "pw_stream_new_simple(audio) failed (is PipeWire running?)".into(),
            ));
        }
        cb_ctx.stream = stream;

        let pod = build_audio_f32_stereo_48k_pod();
        let params = [pod.as_ptr().cast::<c_void>()];
        let conn_rc = unsafe {
            (api.pw_stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                PW_ID_ANY,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
                params.as_ptr(),
                1,
            )
        };
        if conn_rc < 0 {
            unsafe {
                (api.pw_stream_destroy)(stream);
                (api.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(AudioError::InitFailed(format!(
                "pw_stream_connect(audio) failed ({conn_rc})"
            )));
        }

        if unsafe { (api.pw_thread_loop_start)(thread_loop) } < 0 {
            unsafe {
                (api.pw_stream_destroy)(stream);
                (api.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(AudioError::InitFailed(
                "pw_thread_loop_start(audio) failed".into(),
            ));
        }

        debug!(source = ?source, "Started Linux PipeWire 48 kHz stereo audio stream");

        Ok(Self {
            api,
            thread_loop,
            stream,
            _events: events,
            cb_ctx,
            xlr: XlrAutoCenter::new(is_mic && xlr_auto_center),
            gate: AdaptiveMicGate::new(TARGET_SAMPLE_RATE, is_mic && mic_gate_enabled),
            denoiser: CleanMicDenoiser::new(is_mic && clean_mic_rnnoise),
            jitter: BurstJitterTracker::new(TARGET_SAMPLE_RATE),
            stopped: false,
        })
    }
}

impl AudioCaptureStream for PipeWireAudioStream {
    fn drain_packets(&mut self) -> Vec<AudioPacketPcm> {
        let mut raw_chunks = Vec::new();
        {
            let mut ring = self.cb_ctx.ring.lock();
            ring.drain_into(&mut raw_chunks);
        }
        let mut out = Vec::with_capacity(raw_chunks.len());
        for (raw_pts_us, mut stereo) in raw_chunks {
            let frames = stereo.len() / 2;
            self.xlr.process_in_place(&mut stereo);
            self.denoiser.process_in_place(&mut stereo);
            self.gate.process_in_place(&mut stereo);
            let is_silent = stereo.iter().all(|&s| s.abs() < 1e-5);
            let pts_us = self.jitter.align_pts_us(raw_pts_us, frames, is_silent);
            out.push(AudioPacketPcm {
                pts_us,
                sample_rate: TARGET_SAMPLE_RATE,
                stereo_f32: stereo,
            });
        }
        out
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            unsafe {
                (self.api.pw_thread_loop_stop)(self.thread_loop);
                (self.api.pw_thread_loop_lock)(self.thread_loop);
                if !self.stream.is_null() {
                    (self.api.pw_stream_destroy)(self.stream);
                    self.stream = ptr::null_mut();
                }
                (self.api.pw_thread_loop_unlock)(self.thread_loop);
                if !self.thread_loop.is_null() {
                    (self.api.pw_thread_loop_destroy)(self.thread_loop);
                    self.thread_loop = ptr::null_mut();
                }
            }
        }
    }
}

impl Drop for PipeWireAudioStream {
    fn drop(&mut self) {
        self.stop();
    }
}
