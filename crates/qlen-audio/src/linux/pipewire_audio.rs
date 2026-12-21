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

struct PwAudioCallbackCtx {
    stream: *mut c_void,
    dequeue_fn: FnPwStreamDequeueBuffer,
    queue_fn: FnPwStreamQueueBuffer,
    queue: Mutex<Vec<AudioPacketPcm>>,
    xlr: Mutex<XlrAutoCenter>,
    gate: Mutex<AdaptiveMicGate>,
    denoiser: Mutex<CleanMicDenoiser>,
    jitter: Mutex<BurstJitterTracker>,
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
            let byte_size = chunk.size as usize;
            let offset = chunk.offset as usize;
            let sample_count = byte_size / std::mem::size_of::<f32>();
            if sample_count >= 2 {
                let raw = unsafe {
                    std::slice::from_raw_parts(
                        data0.data.cast::<u8>().add(offset).cast::<f32>(),
                        sample_count,
                    )
                };
                let mut stereo = raw.to_vec();
                let frames = stereo.len() / 2;

                ctx.xlr.lock().process_in_place(&mut stereo);
                ctx.denoiser.lock().process_in_place(&mut stereo);
                ctx.gate.lock().process_in_place(&mut stereo);
                let is_silent = stereo.iter().all(|&s| s.abs() < 1e-5);
                let pts_us =
                    ctx.jitter
                        .lock()
                        .align_pts_us(shared_monotonic_us(), frames, is_silent);

                let mut q = ctx.queue.lock();
                if q.len() >= 128 {
                    q.remove(0);
                }
                q.push(AudioPacketPcm {
                    pts_us,
                    sample_rate: TARGET_SAMPLE_RATE,
                    stereo_f32: stereo,
                });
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
    let mut pod: Vec<u32> = Vec::with_capacity(32);
    pod.push(0); // size patched at end
    pod.push(SPA_TYPE_OBJECT);
    pod.push(SPA_TYPE_OBJECT_FORMAT);
    pod.push(SPA_PARAM_ENUM_FORMAT);

    // mediaType = audio
    pod.push(SPA_FORMAT_MEDIA_TYPE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_ID);
    pod.push(SPA_MEDIA_TYPE_AUDIO);
    pod.push(0);

    // mediaSubtype = raw
    pod.push(SPA_FORMAT_MEDIA_SUBTYPE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_ID);
    pod.push(SPA_MEDIA_SUBTYPE_RAW);
    pod.push(0);

    // format = F32_LE
    pod.push(SPA_FORMAT_AUDIO_FORMAT);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_ID);
    pod.push(SPA_AUDIO_FORMAT_F32_LE);
    pod.push(0);

    // rate = 48000
    pod.push(SPA_FORMAT_AUDIO_RATE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(TARGET_SAMPLE_RATE);
    pod.push(0);

    // channels = 2
    pod.push(SPA_FORMAT_AUDIO_CHANNELS);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(2);
    pod.push(0);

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
            queue: Mutex::new(Vec::with_capacity(64)),
            xlr: Mutex::new(XlrAutoCenter::new(is_mic && xlr_auto_center)),
            gate: Mutex::new(AdaptiveMicGate::new(
                TARGET_SAMPLE_RATE,
                is_mic && mic_gate_enabled,
            )),
            denoiser: Mutex::new(CleanMicDenoiser::new(is_mic && clean_mic_rnnoise)),
            jitter: Mutex::new(BurstJitterTracker::new(TARGET_SAMPLE_RATE)),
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
            stopped: false,
        })
    }
}

impl AudioCaptureStream for PipeWireAudioStream {
    fn drain_packets(&mut self) -> Vec<AudioPacketPcm> {
        let mut q = self.cb_ctx.queue.lock();
        std::mem::take(&mut *q)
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
