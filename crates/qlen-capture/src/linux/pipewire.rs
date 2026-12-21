use std::ffi::{c_char, c_int, c_void, CString};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use libloading::Library;
use parking_lot::{Condvar, Mutex};
use qlen_core::{shared_monotonic_us, ColorSpace, PixelFormat};
use tracing::{debug, warn};

use super::portal::{LinuxGpuFrame, PortalScreenCastSession};
use crate::{CaptureError, CaptureResult, CaptureStream, CapturedFrame, FrameSurface};

// PipeWire / SPA ABI constants (libpipewire-0.3 stable ABI)
const PW_DIRECTION_INPUT: u32 = 0;
const PW_STREAM_FLAG_AUTOCONNECT: u32 = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: u32 = 1 << 2;
const PW_STREAM_FLAG_RT_PROCESS: u32 = 1 << 4;

const SPA_DATA_MEM_PTR: u32 = 1;
const SPA_DATA_MEM_FD: u32 = 2;
const SPA_DATA_DMA_BUF: u32 = 3;

const SPA_PARAM_BUFFERS: u32 = 2;
const SPA_PARAM_ENUM_FORMAT: u32 = 3;
const SPA_PARAM_FORMAT: u32 = 4;
const SPA_TYPE_OBJECT_FORMAT: u32 = 0x0004_0003;
const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x0004_0004;
const SPA_TYPE_ID: u32 = 3;
const SPA_TYPE_INT: u32 = 4;
const SPA_TYPE_RECTANGLE: u32 = 10;
const SPA_TYPE_FRACTION: u32 = 11;
const SPA_TYPE_OBJECT: u32 = 15;
const SPA_TYPE_CHOICE: u32 = 19;
const SPA_CHOICE_RANGE: u32 = 1;
const SPA_CHOICE_ENUM: u32 = 3;

const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
const SPA_PARAM_BUFFERS_BLOCKS: u32 = 2;
const SPA_PARAM_BUFFERS_SIZE: u32 = 3;
const SPA_PARAM_BUFFERS_STRIDE: u32 = 4;
const SPA_PARAM_BUFFERS_ALIGN: u32 = 5;
const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
const SPA_VIDEO_FORMAT_BGRA: u32 = 12;
const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
const SPA_VIDEO_FORMAT_NV12: u32 = 23;

const DRM_FORMAT_XRGB8888: u32 = u32::from_le_bytes(*b"XR24");
const DRM_FORMAT_ARGB8888: u32 = u32::from_le_bytes(*b"AR24");
const DRM_FORMAT_XBGR8888: u32 = u32::from_le_bytes(*b"XB24");
const DRM_FORMAT_ABGR8888: u32 = u32::from_le_bytes(*b"AB24");
const DRM_FORMAT_NV12: u32 = u32::from_le_bytes(*b"NV12");

/// Safe bounds clamping for PipeWire MemPtr/MemFd chunk reads (never reads past `maxsize`).
pub(crate) fn clamp_pw_buffer_slice(maxsize: usize, chunk_off: usize, chunk_size: usize) -> usize {
    maxsize.saturating_sub(chunk_off).min(chunk_size)
}

fn spa_video_format_to_drm_fourcc(fmt: u32) -> u32 {
    match fmt {
        SPA_VIDEO_FORMAT_BGRA => DRM_FORMAT_ARGB8888,
        SPA_VIDEO_FORMAT_RGBX => DRM_FORMAT_XBGR8888,
        SPA_VIDEO_FORMAT_RGBA => DRM_FORMAT_ABGR8888,
        SPA_VIDEO_FORMAT_NV12 => DRM_FORMAT_NV12,
        _ => DRM_FORMAT_XRGB8888,
    }
}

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
type FnPwContextNew = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type FnPwContextDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwContextConnectFd =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_void, usize) -> *mut c_void;
type FnPwCoreDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnPwPropertiesNew = unsafe extern "C" fn(*const c_char, ...) -> *mut c_void;
type FnPwStreamNew = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void;
type FnPwStreamAddListener =
    unsafe extern "C" fn(*mut c_void, *mut c_void, *const PwStreamEvents, *mut c_void);
type FnPwStreamConnect =
    unsafe extern "C" fn(*mut c_void, u32, u32, u32, *const *const c_void, u32) -> c_int;
type FnPwStreamUpdateParams = unsafe extern "C" fn(*mut c_void, *const *const c_void, u32) -> c_int;
type FnPwStreamDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwStreamDequeueBuffer = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type FnPwStreamQueueBuffer = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;

struct PwApi {
    _lib: Library,
    pw_init: FnPwInit,
    pw_thread_loop_new: FnPwThreadLoopNew,
    pw_thread_loop_destroy: FnPwThreadLoopDestroy,
    pw_thread_loop_get_loop: FnPwThreadLoopGetLoop,
    pw_thread_loop_start: FnPwThreadLoopStart,
    pw_thread_loop_stop: FnPwThreadLoopStop,
    pw_thread_loop_lock: FnPwThreadLoopLock,
    pw_thread_loop_unlock: FnPwThreadLoopUnlock,
    pw_context_new: FnPwContextNew,
    pw_context_destroy: FnPwContextDestroy,
    pw_context_connect_fd: FnPwContextConnectFd,
    pw_core_disconnect: FnPwCoreDisconnect,
    pw_properties_new: FnPwPropertiesNew,
    pw_stream_new: FnPwStreamNew,
    pw_stream_add_listener: FnPwStreamAddListener,
    pw_stream_connect: FnPwStreamConnect,
    pw_stream_update_params: FnPwStreamUpdateParams,
    pw_stream_destroy: FnPwStreamDestroy,
    pw_stream_dequeue_buffer: FnPwStreamDequeueBuffer,
    pw_stream_queue_buffer: FnPwStreamQueueBuffer,
}

impl PwApi {
    fn load() -> CaptureResult<Self> {
        let lib = unsafe {
            Library::new("libpipewire-0.3.so.0")
                .or_else(|_| Library::new("libpipewire-0.3.so"))
                .map_err(|e| {
                    CaptureError::InitFailed(format!(
                        "libpipewire-0.3.so.0 not available on this system: {e}"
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
                pw_context_new: *lib.get(b"pw_context_new\0").map_err(sym_err)?,
                pw_context_destroy: *lib.get(b"pw_context_destroy\0").map_err(sym_err)?,
                pw_context_connect_fd: *lib.get(b"pw_context_connect_fd\0").map_err(sym_err)?,
                pw_core_disconnect: *lib.get(b"pw_core_disconnect\0").map_err(sym_err)?,
                pw_properties_new: *lib.get(b"pw_properties_new\0").map_err(sym_err)?,
                pw_stream_new: *lib.get(b"pw_stream_new\0").map_err(sym_err)?,
                pw_stream_add_listener: *lib.get(b"pw_stream_add_listener\0").map_err(sym_err)?,
                pw_stream_connect: *lib.get(b"pw_stream_connect\0").map_err(sym_err)?,
                pw_stream_update_params: *lib.get(b"pw_stream_update_params\0").map_err(sym_err)?,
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

fn sym_err(e: libloading::Error) -> CaptureError {
    CaptureError::InitFailed(format!("PipeWire symbol lookup failed: {e}"))
}

struct PwVideoCallbackCtx {
    stream: *mut c_void,
    dequeue_fn: FnPwStreamDequeueBuffer,
    queue_fn: FnPwStreamQueueBuffer,
    update_params_fn: FnPwStreamUpdateParams,
    width: AtomicU32,
    height: AtomicU32,
    spa_format: AtomicU32,
    mailbox: Mutex<PwVideoSlot>,
    condvar: Condvar,
}

struct PwVideoSlot {
    frame: Option<CapturedFrame>,
    closed: bool,
    error: Option<String>,
}

extern "C" fn on_pw_video_process(user_data: *mut c_void) {
    if user_data.is_null() {
        return;
    }
    let ctx = unsafe { &*(user_data as *const PwVideoCallbackCtx) };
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
        let width = ctx.width.load(Ordering::Acquire).max(16);
        let height = ctx.height.load(Ordering::Acquire).max(16);
        let spa_fmt = ctx.spa_format.load(Ordering::Acquire);
        let data0 = unsafe { &*(*spa_buf).datas };
        let stride = if !data0.chunk.is_null() && unsafe { (*data0.chunk).stride } > 0 {
            unsafe { (*data0.chunk).stride as u32 }
        } else {
            width * 4
        };
        let chunk_size = if !data0.chunk.is_null() {
            unsafe { (*data0.chunk).size as usize }
        } else {
            (stride * height) as usize
        };
        let chunk_off = if !data0.chunk.is_null() {
            unsafe { (*data0.chunk).offset as usize }
        } else {
            0
        };

        let surface = if data0.data_type == SPA_DATA_DMA_BUF && data0.fd >= 0 {
            let dup_fd = unsafe { libc::dup(data0.fd as c_int) };
            let owned = if dup_fd >= 0 {
                Some(unsafe { OwnedFd::from_raw_fd(dup_fd) })
            } else {
                None
            };
            Some(FrameSurface::NativeGpu(Arc::new(LinuxGpuFrame {
                dmabuf_fd: owned,
                width,
                height,
                fourcc: spa_video_format_to_drm_fourcc(spa_fmt),
                modifier: 0,
                stride,
            })))
        } else if (data0.data_type == SPA_DATA_MEM_PTR || data0.data_type == SPA_DATA_MEM_FD)
            && !data0.data.is_null()
            && chunk_size > 0
        {
            let avail = clamp_pw_buffer_slice(data0.maxsize as usize, chunk_off, chunk_size);
            if avail > 0 {
                let bytes = unsafe {
                    std::slice::from_raw_parts(data0.data.cast::<u8>().add(chunk_off), avail)
                };
                Some(FrameSurface::CpuBgra8 {
                    data: Arc::from(bytes),
                    stride,
                })
            } else {
                None
            }
        } else {
            None
        };

        if let Some(surf) = surface {
            let pixel_format = if spa_fmt == SPA_VIDEO_FORMAT_NV12 {
                PixelFormat::Nv12
            } else {
                PixelFormat::Bgra8Unorm
            };
            let frame = CapturedFrame {
                width,
                height,
                pixel_format,
                color_space: ColorSpace::SdrRec709,
                pts_us: shared_monotonic_us(),
                surface: surf,
            };
            let mut slot = ctx.mailbox.lock();
            slot.frame = Some(frame);
            ctx.condvar.notify_one();
        }
    }

    unsafe {
        let _ = (ctx.queue_fn)(ctx.stream, pw_buf);
    }
}

extern "C" fn on_pw_state_changed(
    user_data: *mut c_void,
    _old: c_int,
    new_state: c_int,
    error: *const c_char,
) {
    if user_data.is_null() {
        return;
    }
    // PW_STREAM_STATE_ERROR = -1
    if new_state < 0 {
        let msg = if error.is_null() {
            "PipeWire video stream entered error state".to_string()
        } else {
            unsafe {
                std::ffi::CStr::from_ptr(error)
                    .to_string_lossy()
                    .into_owned()
            }
        };
        warn!(error = %msg, "PipeWire video stream error");
        let ctx = unsafe { &*(user_data as *const PwVideoCallbackCtx) };
        let mut slot = ctx.mailbox.lock();
        slot.error = Some(msg);
        slot.closed = true;
        ctx.condvar.notify_all();
    }
}

/// Builds a SPA Pod `SPA_PARAM_Buffers` response after compositor format negotiation so
/// PipeWire / xdg-desktop-portal allocates DMA-BUF / MemFd / MemPtr video buffers cleanly.
fn build_video_buffers_param_pod(width: u32, height: u32, spa_fmt: u32) -> Vec<u32> {
    let bpp = if spa_fmt == SPA_VIDEO_FORMAT_NV12 {
        1
    } else {
        4
    };
    let stride = width.saturating_mul(bpp).max(64);
    let size = if spa_fmt == SPA_VIDEO_FORMAT_NV12 {
        stride.saturating_mul(height).saturating_mul(3) / 2
    } else {
        stride.saturating_mul(height)
    }
    .max(4096);
    let data_types =
        (1u32 << SPA_DATA_DMA_BUF) | (1u32 << SPA_DATA_MEM_FD) | (1u32 << SPA_DATA_MEM_PTR);

    let mut pod: Vec<u32> = Vec::with_capacity(48);
    pod.push(0); // size patched at end
    pod.push(SPA_TYPE_OBJECT);
    pod.push(SPA_TYPE_OBJECT_PARAM_BUFFERS);
    pod.push(SPA_PARAM_BUFFERS);

    // Property: buffers = Range(default=4, min=2, max=16)
    pod.push(SPA_PARAM_BUFFERS_BUFFERS);
    pod.push(0);
    pod.push(28); // choice header (8) + child pod header (8) + 3 * i32 (12)
    pod.push(SPA_TYPE_CHOICE);
    pod.push(SPA_CHOICE_RANGE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(4);
    pod.push(2);
    pod.push(16);
    pod.push(0); // pad to 8-byte boundary

    // Property: blocks = 1
    pod.push(SPA_PARAM_BUFFERS_BLOCKS);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(1);
    pod.push(0);

    // Property: size
    pod.push(SPA_PARAM_BUFFERS_SIZE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(size);
    pod.push(0);

    // Property: stride
    pod.push(SPA_PARAM_BUFFERS_STRIDE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(stride);
    pod.push(0);

    // Property: align = 16
    pod.push(SPA_PARAM_BUFFERS_ALIGN);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(16);
    pod.push(0);

    // Property: dataType bitmask (DMA-BUF | MemFd | MemPtr)
    pod.push(SPA_PARAM_BUFFERS_DATA_TYPE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_INT);
    pod.push(data_types);
    pod.push(0);

    pod[0] = ((pod.len() - 2) * 4) as u32;
    pod
}

/// Parses negotiated `SPA_FORMAT_VIDEO_FORMAT` and `SPA_FORMAT_VIDEO_SIZE` from a SPA Object Pod.
fn parse_spa_format_pod(pod_bytes: &[u8]) -> (Option<u32>, Option<(u32, u32)>) {
    if pod_bytes.len() < 16 {
        return (None, None);
    }
    let body_size =
        u32::from_ne_bytes([pod_bytes[0], pod_bytes[1], pod_bytes[2], pod_bytes[3]]) as usize;
    let pod_type = u32::from_ne_bytes([pod_bytes[4], pod_bytes[5], pod_bytes[6], pod_bytes[7]]);
    if pod_type != SPA_TYPE_OBJECT || body_size < 8 || 8 + body_size > pod_bytes.len() {
        return (None, None);
    }
    let mut fmt_out = None;
    let mut size_out = None;
    // Skip outer pod header (8) + object type/id (8) = 16.
    let mut off = 16usize;
    let limit = 8 + body_size;
    while off + 16 <= limit {
        let prop_key = u32::from_ne_bytes([
            pod_bytes[off],
            pod_bytes[off + 1],
            pod_bytes[off + 2],
            pod_bytes[off + 3],
        ]);
        let val_size = u32::from_ne_bytes([
            pod_bytes[off + 8],
            pod_bytes[off + 9],
            pod_bytes[off + 10],
            pod_bytes[off + 11],
        ]) as usize;
        let val_type = u32::from_ne_bytes([
            pod_bytes[off + 12],
            pod_bytes[off + 13],
            pod_bytes[off + 14],
            pod_bytes[off + 15],
        ]);
        let val_off = off + 16;
        if val_off + val_size > limit {
            break;
        }
        if prop_key == SPA_FORMAT_VIDEO_FORMAT && val_type == SPA_TYPE_ID && val_size >= 4 {
            fmt_out = Some(u32::from_ne_bytes([
                pod_bytes[val_off],
                pod_bytes[val_off + 1],
                pod_bytes[val_off + 2],
                pod_bytes[val_off + 3],
            ]));
        } else if prop_key == SPA_FORMAT_VIDEO_SIZE
            && val_type == SPA_TYPE_RECTANGLE
            && val_size >= 8
        {
            let w = u32::from_ne_bytes([
                pod_bytes[val_off],
                pod_bytes[val_off + 1],
                pod_bytes[val_off + 2],
                pod_bytes[val_off + 3],
            ]);
            let h = u32::from_ne_bytes([
                pod_bytes[val_off + 4],
                pod_bytes[val_off + 5],
                pod_bytes[val_off + 6],
                pod_bytes[val_off + 7],
            ]);
            if w >= 16 && h >= 16 {
                size_out = Some((w, h));
            }
        }
        let aligned_val = (val_size + 7) & !7;
        off = val_off + aligned_val;
    }
    (fmt_out, size_out)
}

extern "C" fn on_pw_param_changed(user_data: *mut c_void, id: u32, param: *const c_void) {
    if user_data.is_null() || param.is_null() || id != SPA_PARAM_FORMAT {
        return;
    }
    let ctx = unsafe { &*(user_data as *const PwVideoCallbackCtx) };
    if ctx.stream.is_null() {
        return;
    }
    let hdr = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), 8) };
    let body_size = u32::from_ne_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]) as usize;
    if body_size > 64 * 1024 {
        return;
    }
    let total = 8 + body_size;
    let pod_bytes = unsafe { std::slice::from_raw_parts(param.cast::<u8>(), total) };
    let (fmt_opt, size_opt) = parse_spa_format_pod(pod_bytes);
    if let Some(fmt) = fmt_opt {
        ctx.spa_format.store(fmt, Ordering::Release);
    }
    if let Some((w, h)) = size_opt {
        ctx.width.store(w, Ordering::Release);
        ctx.height.store(h, Ordering::Release);
    }

    let w = ctx.width.load(Ordering::Acquire).max(16);
    let h = ctx.height.load(Ordering::Acquire).max(16);
    let fmt = ctx.spa_format.load(Ordering::Acquire);
    let buf_pod = build_video_buffers_param_pod(w, h, fmt);
    let ptrs = [buf_pod.as_ptr().cast::<c_void>()];
    unsafe {
        let _ = (ctx.update_params_fn)(ctx.stream, ptrs.as_ptr(), 1);
    }
}

/// Builds a valid 8-byte-aligned SPA Pod `EnumFormat` announcing raw video formats
/// (`BGRx`, `BGRA`, `RGBx`, `RGBA`, `NV12`), size range, and framerate range for `pw_stream_connect`.
fn build_video_enum_format_pod() -> Vec<u32> {
    let mut pod: Vec<u32> = Vec::with_capacity(64);
    // Outer Object header: size (patched at end), type = SPA_TYPE_OBJECT (15)
    pod.push(0);
    pod.push(SPA_TYPE_OBJECT);
    // Object body: type = SPA_TYPE_OBJECT_FORMAT, id = SPA_PARAM_ENUM_FORMAT
    pod.push(SPA_TYPE_OBJECT_FORMAT);
    pod.push(SPA_PARAM_ENUM_FORMAT);

    // Property 1: mediaType = video
    pod.push(SPA_FORMAT_MEDIA_TYPE);
    pod.push(0); // flags
    pod.push(4); // pod size = 4
    pod.push(SPA_TYPE_ID);
    pod.push(SPA_MEDIA_TYPE_VIDEO);
    pod.push(0); // pad to 8 bytes

    // Property 2: mediaSubtype = raw
    pod.push(SPA_FORMAT_MEDIA_SUBTYPE);
    pod.push(0);
    pod.push(4);
    pod.push(SPA_TYPE_ID);
    pod.push(SPA_MEDIA_SUBTYPE_RAW);
    pod.push(0);

    // Property 3: video format choice enum (default BGRx + BGRA, RGBx, RGBA, NV12)
    let formats = [
        SPA_VIDEO_FORMAT_BGRX,
        SPA_VIDEO_FORMAT_BGRX,
        SPA_VIDEO_FORMAT_BGRA,
        SPA_VIDEO_FORMAT_RGBX,
        SPA_VIDEO_FORMAT_RGBA,
        SPA_VIDEO_FORMAT_NV12,
    ];
    let choice_body_bytes = (4 * 2 + 4 * 2 + formats.len() * 4) as u32;
    pod.push(SPA_FORMAT_VIDEO_FORMAT);
    pod.push(0);
    pod.push(choice_body_bytes);
    pod.push(SPA_TYPE_CHOICE);
    pod.push(SPA_CHOICE_ENUM);
    pod.push(0); // choice flags
    pod.push(4); // child size
    pod.push(SPA_TYPE_ID);
    pod.extend_from_slice(&formats);
    if !pod.len().is_multiple_of(2) {
        pod.push(0);
    }

    // Property 4: video size range (default 1920x1080, min 16x16, max 8192x8192)
    pod.push(SPA_FORMAT_VIDEO_SIZE);
    pod.push(0);
    pod.push(40); // choice header (8) + child header (8) + 3 * SpaRectangle (24)
    pod.push(SPA_TYPE_CHOICE);
    pod.push(SPA_CHOICE_RANGE);
    pod.push(0);
    pod.push(8); // sizeof(SpaRectangle)
    pod.push(SPA_TYPE_RECTANGLE);
    pod.push(1920);
    pod.push(1080);
    pod.push(16);
    pod.push(16);
    pod.push(8192);
    pod.push(8192);

    // Property 5: video framerate range (default 60/1, min 0/1, max 240/1)
    pod.push(SPA_FORMAT_VIDEO_FRAMERATE);
    pod.push(0);
    pod.push(40); // choice header (8) + child header (8) + 3 * SpaFraction (24)
    pod.push(SPA_TYPE_CHOICE);
    pod.push(SPA_CHOICE_RANGE);
    pod.push(0);
    pod.push(8); // sizeof(SpaFraction)
    pod.push(SPA_TYPE_FRACTION);
    pod.push(60);
    pod.push(1);
    pod.push(0);
    pod.push(1);
    pod.push(240);
    pod.push(1);

    let body_bytes = ((pod.len() - 2) * 4) as u32;
    pod[0] = body_bytes;
    pod
}

/// Real PipeWire Wayland ScreenCast video stream receiving DMA-BUF / MemFd frames cleanly.
pub struct PipeWireVideoStream {
    api: PwApi,
    _portal: PortalScreenCastSession,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _listener_hook: Box<[u64; 8]>,
    _events: Box<PwStreamEvents>,
    cb_ctx: Box<PwVideoCallbackCtx>,
    stopped: bool,
}

unsafe impl Send for PipeWireVideoStream {}

impl PipeWireVideoStream {
    pub fn start(portal: PortalScreenCastSession) -> CaptureResult<Self> {
        let api = PwApi::load()?;
        unsafe {
            (api.pw_init)(ptr::null_mut(), ptr::null_mut());
        }

        let loop_name = CString::new("qlen-pw-video").unwrap_or_default();
        let thread_loop = unsafe { (api.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null()) };
        if thread_loop.is_null() {
            return Err(CaptureError::InitFailed("pw_thread_loop_new failed".into()));
        }

        let pw_loop = unsafe { (api.pw_thread_loop_get_loop)(thread_loop) };
        let context = unsafe { (api.pw_context_new)(pw_loop, ptr::null_mut(), 0) };
        if context.is_null() {
            unsafe { (api.pw_thread_loop_destroy)(thread_loop) };
            return Err(CaptureError::InitFailed("pw_context_new failed".into()));
        }

        let dup_fd = unsafe { libc::dup(portal.pw_fd.as_raw_fd()) };
        if dup_fd < 0 {
            unsafe {
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(CaptureError::InitFailed(
                "dup(OpenPipeWireRemote fd) failed".into(),
            ));
        }

        let core = unsafe { (api.pw_context_connect_fd)(context, dup_fd, ptr::null_mut(), 0) };
        if core.is_null() {
            unsafe {
                libc::close(dup_fd);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(CaptureError::InitFailed(
                "pw_context_connect_fd to portal PipeWire remote failed".into(),
            ));
        }

        let k_type = CString::new("media.type").unwrap_or_default();
        let v_type = CString::new("Video").unwrap_or_default();
        let k_cat = CString::new("media.category").unwrap_or_default();
        let v_cat = CString::new("Capture").unwrap_or_default();
        let k_role = CString::new("media.role").unwrap_or_default();
        let v_role = CString::new("Screen").unwrap_or_default();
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

        let sname = CString::new("qlen-screen-capture").unwrap_or_default();
        let stream = unsafe { (api.pw_stream_new)(core, sname.as_ptr(), props) };
        if stream.is_null() {
            unsafe {
                let _ = (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
            }
            return Err(CaptureError::InitFailed("pw_stream_new failed".into()));
        }

        let cb_ctx = Box::new(PwVideoCallbackCtx {
            stream,
            dequeue_fn: api.pw_stream_dequeue_buffer,
            queue_fn: api.pw_stream_queue_buffer,
            update_params_fn: api.pw_stream_update_params,
            width: AtomicU32::new(portal.width.max(16)),
            height: AtomicU32::new(portal.height.max(16)),
            spa_format: AtomicU32::new(SPA_VIDEO_FORMAT_BGRX),
            mailbox: Mutex::new(PwVideoSlot {
                frame: None,
                closed: false,
                error: None,
            }),
            condvar: Condvar::new(),
        });
        let events = Box::new(PwStreamEvents {
            version: 2,
            destroy: None,
            state_changed: Some(on_pw_state_changed),
            control_info: None,
            io_changed: None,
            param_changed: Some(on_pw_param_changed),
            add_buffer: None,
            remove_buffer: None,
            process: Some(on_pw_video_process),
            drained: None,
            command: None,
            trigger_done: None,
        });
        let mut listener_hook = Box::new([0u64; 8]);
        let ctx_ptr = (cb_ctx.as_ref() as *const PwVideoCallbackCtx) as *mut c_void;

        let format_pod = build_video_enum_format_pod();
        let param_ptrs = [format_pod.as_ptr().cast::<c_void>()];

        unsafe {
            (api.pw_stream_add_listener)(
                stream,
                listener_hook.as_mut_ptr().cast(),
                events.as_ref(),
                ctx_ptr,
            );
            let st = (api.pw_stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                portal.node_id,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS | PW_STREAM_FLAG_RT_PROCESS,
                param_ptrs.as_ptr(),
                1,
            );
            if st < 0 {
                (api.pw_stream_destroy)(stream);
                let _ = (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
                return Err(CaptureError::InitFailed(format!(
                    "pw_stream_connect(node {}) failed ({st})",
                    portal.node_id
                )));
            }
            if (api.pw_thread_loop_start)(thread_loop) < 0 {
                (api.pw_stream_destroy)(stream);
                let _ = (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
                return Err(CaptureError::InitFailed(
                    "pw_thread_loop_start failed".into(),
                ));
            }
        }

        debug!(
            node_id = portal.node_id,
            width = portal.width,
            height = portal.height,
            "Started PipeWire DMA-BUF/MemFd video capture stream"
        );

        Ok(Self {
            api,
            _portal: portal,
            thread_loop,
            context,
            core,
            stream,
            _listener_hook: listener_hook,
            _events: events,
            cb_ctx,
            stopped: false,
        })
    }
}

impl CaptureStream for PipeWireVideoStream {
    fn dimensions(&self) -> (u32, u32) {
        (
            self.cb_ctx.width.load(Ordering::Acquire).max(16),
            self.cb_ctx.height.load(Ordering::Acquire).max(16),
        )
    }

    fn next_frame(&mut self, timeout_ms: u32) -> CaptureResult<CapturedFrame> {
        if self.stopped {
            return Err(CaptureError::StreamInterrupted("stream stopped".into()));
        }
        let mut slot = self.cb_ctx.mailbox.lock();
        if let Some(frame) = slot.frame.take() {
            return Ok(frame);
        }
        if slot.closed {
            return Err(CaptureError::StreamInterrupted(
                slot.error
                    .clone()
                    .unwrap_or_else(|| "PipeWire stream closed".into()),
            ));
        }
        if timeout_ms == 0 {
            return Err(CaptureError::Timeout);
        }
        let _ = self
            .cb_ctx
            .condvar
            .wait_for(&mut slot, Duration::from_millis(u64::from(timeout_ms)));
        if let Some(frame) = slot.frame.take() {
            return Ok(frame);
        }
        if slot.closed {
            return Err(CaptureError::StreamInterrupted(
                slot.error
                    .clone()
                    .unwrap_or_else(|| "PipeWire stream closed".into()),
            ));
        }
        Err(CaptureError::Timeout)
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
                if !self.core.is_null() {
                    let _ = (self.api.pw_core_disconnect)(self.core);
                    self.core = ptr::null_mut();
                }
                if !self.context.is_null() {
                    (self.api.pw_context_destroy)(self.context);
                    self.context = ptr::null_mut();
                }
                (self.api.pw_thread_loop_unlock)(self.thread_loop);
                if !self.thread_loop.is_null() {
                    (self.api.pw_thread_loop_destroy)(self.thread_loop);
                    self.thread_loop = ptr::null_mut();
                }
            }
            let mut slot = self.cb_ctx.mailbox.lock();
            slot.closed = true;
            self.cb_ctx.condvar.notify_all();
        }
    }
}

impl Drop for PipeWireVideoStream {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamp_pw_buffer_slice_never_exceeds_maxsize() {
        // Normal in-bounds chunk
        assert_eq!(clamp_pw_buffer_slice(4096, 0, 1024), 1024);
        assert_eq!(clamp_pw_buffer_slice(4096, 512, 1024), 1024);
        // Oversized chunk_size must clamp down to remaining bytes (never OOB!)
        assert_eq!(clamp_pw_buffer_slice(4096, 3000, 2000), 1096);
        // Offset past maxsize must clamp to 0
        assert_eq!(clamp_pw_buffer_slice(4096, 5000, 100), 0);
        // Zero maxsize must clamp to 0
        assert_eq!(clamp_pw_buffer_slice(0, 0, 1000), 0);
    }

    #[test]
    fn builds_aligned_enum_format_and_buffers_pods() {
        let enum_pod = build_video_enum_format_pod();
        assert_eq!(enum_pod[1], SPA_TYPE_OBJECT);
        assert_eq!(enum_pod[0] as usize, (enum_pod.len() - 2) * 4);
        assert!(enum_pod.len().is_multiple_of(2));

        let buf_pod = build_video_buffers_param_pod(1920, 1080, SPA_VIDEO_FORMAT_BGRX);
        assert_eq!(buf_pod[1], SPA_TYPE_OBJECT);
        assert_eq!(buf_pod[3], SPA_PARAM_BUFFERS);
        assert_eq!(buf_pod[0] as usize, (buf_pod.len() - 2) * 4);
        assert!(buf_pod.len().is_multiple_of(2));
    }
}
