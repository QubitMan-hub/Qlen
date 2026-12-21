use std::ffi::{c_char, c_void, CStr};
use std::ptr;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::{Condvar, Mutex};
use qlen_core::{shared_monotonic_us, ColorSpace, PixelFormat};
use tracing::{debug, warn};

use super::displays::enumerate_macos_monitors;
use crate::{
    CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, CaptureTarget, CapturedFrame,
    FrameSurface,
};

type CFTypeRef = *const c_void;
type CVPixelBufferRef = *mut c_void;

type QlenSckVideoCallback = extern "C" fn(
    ctx: *mut c_void,
    pixel_buffer: CVPixelBufferRef,
    width: u32,
    height: u32,
    pts_us: i64,
    is_hdr: bool,
);

type QlenSckAudioCallback =
    extern "C" fn(ctx: *mut c_void, interleaved_stereo: *const f32, frame_count: u32, pts_us: i64);

type QlenSckErrorCallback = extern "C" fn(ctx: *mut c_void, err_utf8: *const c_char);

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> u32;
}

extern "C" {
    fn qlen_sck_preflight_access() -> bool;
    fn qlen_sck_request_access() -> bool;
    fn qlen_sck_start(
        target_kind: u32,
        display_id: u32,
        window_id: u32,
        target_pid: i32,
        crop_x: i32,
        crop_y: i32,
        crop_w: u32,
        crop_h: u32,
        fps: u32,
        capture_cursor: bool,
        is_hdr: bool,
        capture_video: bool,
        capture_audio: bool,
        self_pid: i32,
        video_cb: Option<QlenSckVideoCallback>,
        audio_cb: Option<QlenSckAudioCallback>,
        error_cb: Option<QlenSckErrorCallback>,
        user_ctx: *mut c_void,
        out_width: *mut u32,
        out_height: *mut u32,
        err_buf: *mut c_char,
        err_buf_len: usize,
    ) -> *mut c_void;
    fn qlen_sck_stop(raw_handle: *mut c_void);
}

/// Checks whether macOS Screen Recording permission has already been granted.
pub fn has_screen_capture_permission() -> bool {
    unsafe { qlen_sck_preflight_access() }
}

/// Prompts macOS to request Screen Recording permission (returns current grant state).
pub fn request_screen_capture_permission() -> bool {
    unsafe { qlen_sck_request_access() }
}

/// Retained macOS `CVPixelBufferRef` (`IOSurface`-backed NV12/P010) passed zero-copy to `VideoToolbox`.
pub struct MacGpuFrame {
    pixel_buffer: CVPixelBufferRef,
    pub width: u32,
    pub height: u32,
}

// SAFETY: `CVPixelBufferRef` is reference-counted via CoreFoundation (`CFRetain`/`CFRelease`)
// and passed read-only to `VTCompressionSessionEncodeFrame`.
unsafe impl Send for MacGpuFrame {}
unsafe impl Sync for MacGpuFrame {}

impl MacGpuFrame {
    /// Wraps an already-owned `CVPixelBufferRef` (takes ownership without extra retain).
    ///
    /// # Safety
    /// `pixel_buffer` must be a valid non-null `CVPixelBufferRef` owned by the caller.
    pub unsafe fn from_owned(pixel_buffer: CVPixelBufferRef, width: u32, height: u32) -> Self {
        Self {
            pixel_buffer,
            width,
            height,
        }
    }

    pub fn pixel_buffer_raw(&self) -> *mut c_void {
        self.pixel_buffer
    }

    pub fn retained_raw(&self) -> *mut c_void {
        unsafe { CFRetain(self.pixel_buffer.cast()) as *mut c_void }
    }
}

impl Drop for MacGpuFrame {
    fn drop(&mut self) {
        if !self.pixel_buffer.is_null() {
            unsafe { CFRelease(self.pixel_buffer.cast()) };
        }
    }
}

struct SckVideoMailbox {
    latest: Mutex<SckVideoSlot>,
    condvar: Condvar,
}

struct SckVideoSlot {
    frame: Option<CapturedFrame>,
    error: Option<String>,
    closed: bool,
}

impl SckVideoMailbox {
    fn new() -> Self {
        Self {
            latest: Mutex::new(SckVideoSlot {
                frame: None,
                error: None,
                closed: false,
            }),
            condvar: Condvar::new(),
        }
    }
}

extern "C" fn on_sck_video_frame(
    ctx: *mut c_void,
    pixel_buffer: CVPixelBufferRef,
    width: u32,
    height: u32,
    _sck_pts_us: i64,
    is_hdr: bool,
) {
    if ctx.is_null() || pixel_buffer.is_null() {
        if !pixel_buffer.is_null() {
            unsafe { CFRelease(pixel_buffer.cast()) };
        }
        return;
    }
    let mailbox = unsafe { &*(ctx as *const SckVideoMailbox) };
    let gpu_frame = Arc::new(unsafe { MacGpuFrame::from_owned(pixel_buffer, width, height) });
    let captured = CapturedFrame {
        width,
        height,
        pixel_format: if is_hdr {
            PixelFormat::Rgb10A2Unorm
        } else {
            PixelFormat::Nv12
        },
        color_space: if is_hdr {
            ColorSpace::Hdr10PqRec2020
        } else {
            ColorSpace::SdrRec709
        },
        // Shared process-wide monotonic clock keeps video and SCK/CoreAudio audio strictly locked.
        pts_us: shared_monotonic_us(),
        surface: FrameSurface::NativeGpu(gpu_frame),
    };

    let mut slot = mailbox.latest.lock();
    slot.frame = Some(captured);
    mailbox.condvar.notify_one();
}

extern "C" fn on_sck_video_error(ctx: *mut c_void, err_utf8: *const c_char) {
    if ctx.is_null() {
        return;
    }
    let msg = if err_utf8.is_null() {
        "ScreenCaptureKit stream stopped".to_string()
    } else {
        unsafe { CStr::from_ptr(err_utf8).to_string_lossy().into_owned() }
    };
    warn!(error = %msg, "ScreenCaptureKit video stream stopped with error");
    let mailbox = unsafe { &*(ctx as *const SckVideoMailbox) };
    let mut slot = mailbox.latest.lock();
    slot.error = Some(msg);
    slot.closed = true;
    mailbox.condvar.notify_all();
}

/// Real zero-copy macOS `ScreenCaptureKit` capture stream delivering `IOSurface`-backed
/// NV12/P010 `CVPixelBuffer` frames directly to `VideoToolbox` with Qlen's own HUD excluded.
pub struct MacCaptureStream {
    handle: *mut c_void,
    mailbox: Box<SckVideoMailbox>,
    width: u32,
    height: u32,
    stopped: bool,
}

// SAFETY: `MacCaptureStream` is accessed exclusively via `&mut self` on the capture worker thread;
// `qlen_sck_stop` synchronizes shutdown before `mailbox` is dropped.
unsafe impl Send for MacCaptureStream {}

impl MacCaptureStream {
    pub fn start(config: CaptureSessionConfig) -> CaptureResult<Self> {
        let monitors = enumerate_macos_monitors().unwrap_or_default();
        let main_display = unsafe { CGMainDisplayID() };

        let (target_kind, display_id, window_id, crop_x, crop_y, crop_w, crop_h, is_hdr) =
            match &config.target {
                CaptureTarget::PrimaryMonitor => {
                    let m = monitors
                        .iter()
                        .find(|m| m.is_primary)
                        .or_else(|| monitors.first());
                    let did = m
                        .and_then(|d| d.id.parse::<u32>().ok())
                        .unwrap_or(main_display);
                    (
                        0u32,
                        did,
                        0u32,
                        0i32,
                        0i32,
                        0u32,
                        0u32,
                        m.is_some_and(|d| d.is_hdr),
                    )
                }
                CaptureTarget::MonitorId(id) => {
                    let m = monitors
                        .iter()
                        .find(|m| m.id == *id)
                        .or_else(|| monitors.first());
                    let did = m
                        .and_then(|d| d.id.parse::<u32>().ok())
                        .unwrap_or(main_display);
                    (
                        0u32,
                        did,
                        0u32,
                        0i32,
                        0i32,
                        0u32,
                        0u32,
                        m.is_some_and(|d| d.is_hdr),
                    )
                }
                CaptureTarget::WindowId(wid) => (
                    1u32,
                    main_display,
                    *wid as u32,
                    0i32,
                    0i32,
                    0u32,
                    0u32,
                    false,
                ),
                CaptureTarget::Region {
                    monitor_id,
                    x,
                    y,
                    width,
                    height,
                } => {
                    let m = monitors
                        .iter()
                        .find(|m| m.id == *monitor_id)
                        .or_else(|| monitors.iter().find(|m| m.is_primary))
                        .or_else(|| monitors.first());
                    let did = m
                        .and_then(|d| d.id.parse::<u32>().ok())
                        .unwrap_or(main_display);
                    (
                        3u32,
                        did,
                        0u32,
                        *x,
                        *y,
                        *width,
                        *height,
                        m.is_some_and(|d| d.is_hdr),
                    )
                }
            };

        let mailbox = Box::new(SckVideoMailbox::new());
        let ctx_ptr = (mailbox.as_ref() as *const SckVideoMailbox) as *mut c_void;
        let mut out_w: u32 = 0;
        let mut out_h: u32 = 0;
        let mut err_buf = [0 as c_char; 512];

        // Respect user's HdrMode: only request 10-bit P010 HDR from ScreenCaptureKit when
        // both the target display is HDR and the user selected PreserveHdr10.
        let want_hdr = is_hdr && config.hdr_mode == qlen_core::HdrMode::PreserveHdr10;

        let handle = unsafe {
            qlen_sck_start(
                target_kind,
                display_id,
                window_id,
                0,
                crop_x,
                crop_y,
                crop_w,
                crop_h,
                config.fps.clamp(15, 240),
                config.capture_cursor,
                want_hdr,
                true,
                false,
                std::process::id() as i32,
                Some(on_sck_video_frame),
                None,
                Some(on_sck_video_error),
                ctx_ptr,
                &mut out_w,
                &mut out_h,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if handle.is_null() {
            let msg = unsafe {
                CStr::from_ptr(err_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(CaptureError::InitFailed(msg));
        }

        debug!(
            width = out_w,
            height = out_h,
            hdr = is_hdr,
            target_kind,
            "Started macOS ScreenCaptureKit zero-copy IOSurface stream"
        );

        Ok(Self {
            handle,
            mailbox,
            width: out_w.max(16),
            height: out_h.max(16),
            stopped: false,
        })
    }
}

impl CaptureStream for MacCaptureStream {
    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn next_frame(&mut self, timeout_ms: u32) -> CaptureResult<CapturedFrame> {
        if self.stopped {
            return Err(CaptureError::StreamInterrupted("stream stopped".into()));
        }
        let mut slot = self.mailbox.latest.lock();
        if let Some(frame) = slot.frame.take() {
            self.width = frame.width;
            self.height = frame.height;
            return Ok(frame);
        }
        if slot.closed {
            return Err(CaptureError::StreamInterrupted(
                slot.error
                    .clone()
                    .unwrap_or_else(|| "ScreenCaptureKit stream closed".into()),
            ));
        }
        if timeout_ms == 0 {
            return Err(CaptureError::Timeout);
        }

        let res = self
            .mailbox
            .condvar
            .wait_for(&mut slot, Duration::from_millis(u64::from(timeout_ms)));
        if let Some(frame) = slot.frame.take() {
            self.width = frame.width;
            self.height = frame.height;
            return Ok(frame);
        }
        if slot.closed {
            return Err(CaptureError::StreamInterrupted(
                slot.error
                    .clone()
                    .unwrap_or_else(|| "ScreenCaptureKit stream closed".into()),
            ));
        }
        if res.timed_out() {
            return Err(CaptureError::Timeout);
        }
        Err(CaptureError::Timeout)
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            if !self.handle.is_null() {
                unsafe { qlen_sck_stop(self.handle) };
                self.handle = ptr::null_mut();
            }
            let mut slot = self.mailbox.latest.lock();
            slot.closed = true;
            self.mailbox.condvar.notify_all();
        }
    }
}

impl Drop for MacCaptureStream {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Raw interleaved stereo 48 kHz f32 PCM chunk emitted by driver-free ScreenCaptureKit audio.
#[derive(Debug, Clone)]
pub struct MacSckAudioChunk {
    pub pts_us: i64,
    pub stereo_f32: Vec<f32>,
}

struct SckAudioMailbox {
    chunks: Mutex<Vec<MacSckAudioChunk>>,
}

extern "C" fn on_sck_audio_chunk(
    ctx: *mut c_void,
    interleaved_stereo: *const f32,
    frame_count: u32,
    _sck_pts_us: i64,
) {
    if ctx.is_null() || interleaved_stereo.is_null() || frame_count == 0 {
        return;
    }
    let mailbox = unsafe { &*(ctx as *const SckAudioMailbox) };
    let samples =
        unsafe { std::slice::from_raw_parts(interleaved_stereo, (frame_count as usize) * 2) };
    let mut guard = mailbox.chunks.lock();
    if guard.len() >= 128 {
        guard.remove(0);
    }
    guard.push(MacSckAudioChunk {
        pts_us: shared_monotonic_us(),
        stereo_f32: samples.to_vec(),
    });
}

/// Driver-free macOS system or per-app audio capture powered by `ScreenCaptureKit`
/// (`capturesAudio = YES`, `excludesCurrentProcessAudio = YES` — zero BlackHole needed).
pub struct MacSckAudioTap {
    handle: *mut c_void,
    mailbox: Box<SckAudioMailbox>,
    stopped: bool,
}

unsafe impl Send for MacSckAudioTap {}

impl MacSckAudioTap {
    /// Starts system audio (`target_pid == None`) or isolated per-app audio (`target_pid == Some(pid)`).
    pub fn start(target_pid: Option<u32>) -> CaptureResult<Self> {
        let main_display = unsafe { CGMainDisplayID() };
        let mailbox = Box::new(SckAudioMailbox {
            chunks: Mutex::new(Vec::with_capacity(64)),
        });
        let ctx_ptr = (mailbox.as_ref() as *const SckAudioMailbox) as *mut c_void;
        let (target_kind, pid_i32) = match target_pid {
            Some(pid) => (2u32, pid as i32),
            None => (0u32, 0i32),
        };
        let mut out_w: u32 = 0;
        let mut out_h: u32 = 0;
        let mut err_buf = [0 as c_char; 512];

        let handle = unsafe {
            qlen_sck_start(
                target_kind,
                main_display,
                0,
                pid_i32,
                0,
                0,
                0,
                0,
                2,
                false,
                false,
                false,
                true,
                std::process::id() as i32,
                None,
                Some(on_sck_audio_chunk),
                None,
                ctx_ptr,
                &mut out_w,
                &mut out_h,
                err_buf.as_mut_ptr(),
                err_buf.len(),
            )
        };

        if handle.is_null() {
            let msg = unsafe {
                CStr::from_ptr(err_buf.as_ptr())
                    .to_string_lossy()
                    .into_owned()
            };
            return Err(CaptureError::InitFailed(msg));
        }

        Ok(Self {
            handle,
            mailbox,
            stopped: false,
        })
    }

    pub fn drain_chunks(&mut self) -> Vec<MacSckAudioChunk> {
        let mut guard = self.mailbox.chunks.lock();
        std::mem::take(&mut *guard)
    }

    pub fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            if !self.handle.is_null() {
                unsafe { qlen_sck_stop(self.handle) };
                self.handle = ptr::null_mut();
            }
        }
    }
}

impl Drop for MacSckAudioTap {
    fn drop(&mut self) {
        self.stop();
    }
}
