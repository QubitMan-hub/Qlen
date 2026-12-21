use std::ffi::c_void;
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use qlen_core::{ColorSpace, PixelFormat};

use super::displays::enumerate_macos_monitors;
use crate::{
    CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, CaptureTarget, CapturedFrame,
    FrameSurface,
};

type CGDirectDisplayID = u32;
type CGImageRef = *const c_void;
type CFTypeRef = *const c_void;
type CFDataRef = *const c_void;
type CGDataProviderRef = *const c_void;
type CVPixelBufferRef = *mut c_void;
type CVReturn = i32;

const K_CV_PIXEL_FORMAT_TYPE_32_BGRA: u32 = 0x4247_5241; // 'BGRA'

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGDisplayCreateImage(display_id: CGDirectDisplayID) -> CGImageRef;
    fn CGImageGetWidth(image: CGImageRef) -> usize;
    fn CGImageGetHeight(image: CGImageRef) -> usize;
    fn CGImageGetBytesPerRow(image: CGImageRef) -> usize;
    fn CGImageGetDataProvider(image: CGImageRef) -> CGDataProviderRef;
    fn CGDataProviderCopyData(provider: CGDataProviderRef) -> CFDataRef;
    fn CGImageRelease(image: CGImageRef);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(cf: CFTypeRef) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
    fn CFDataGetBytePtr(data: CFDataRef) -> *const u8;
    fn CFDataGetLength(data: CFDataRef) -> isize;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVPixelBufferCreate(
        allocator: CFTypeRef,
        width: usize,
        height: usize,
        pixel_format_type: u32,
        pixel_buffer_attributes: CFTypeRef,
        pixel_buffer_out: *mut CVPixelBufferRef,
    ) -> CVReturn;
    fn CVPixelBufferLockBaseAddress(pixel_buffer: CVPixelBufferRef, lock_flags: u64) -> CVReturn;
    fn CVPixelBufferUnlockBaseAddress(
        pixel_buffer: CVPixelBufferRef,
        unlock_flags: u64,
    ) -> CVReturn;
    fn CVPixelBufferGetBaseAddress(pixel_buffer: CVPixelBufferRef) -> *mut u8;
    fn CVPixelBufferGetBytesPerRow(pixel_buffer: CVPixelBufferRef) -> usize;
}

/// Retained macOS `CVPixelBufferRef` (`IOSurface`-compatible) passed zero-copy to `VideoToolbox`.
pub struct MacGpuFrame {
    pixel_buffer: CVPixelBufferRef,
    pub width: u32,
    pub height: u32,
}

// SAFETY: `CVPixelBufferRef` is reference-counted via CoreFoundation (`CFRetain`/`CFRelease`)
// and handed read-only to `VTCompressionSessionEncodeFrame`.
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

/// Native macOS display/window capture stream delivering `CVPixelBufferRef` surfaces ready for
/// Apple Silicon / Intel `VideoToolbox` hardware encoding.
pub struct MacCaptureStream {
    display_id: CGDirectDisplayID,
    width: u32,
    height: u32,
    is_hdr: bool,
    frame_period: Duration,
    start_instant: Instant,
    next_frame_at: Instant,
    stopped: bool,
}

impl MacCaptureStream {
    pub fn start(config: CaptureSessionConfig) -> CaptureResult<Self> {
        let monitors = enumerate_macos_monitors()?;
        let chosen = match &config.target {
            CaptureTarget::PrimaryMonitor => monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first()),
            CaptureTarget::MonitorId(id) | CaptureTarget::Region { monitor_id: id, .. } => monitors
                .iter()
                .find(|m| m.id == *id)
                .or_else(|| monitors.first()),
            CaptureTarget::WindowId(_) => monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first()),
        };

        let (display_id, width, height, is_hdr) = match chosen {
            Some(m) => (
                m.id.parse::<u32>()
                    .unwrap_or_else(|_| unsafe { CGMainDisplayID() }),
                m.width,
                m.height,
                m.is_hdr,
            ),
            None => (unsafe { CGMainDisplayID() }, 1920, 1080, false),
        };

        let fps = config.fps.clamp(15, 240);
        let now = Instant::now();
        Ok(Self {
            display_id,
            width,
            height,
            is_hdr,
            frame_period: Duration::from_nanos(1_000_000_000 / u64::from(fps)),
            start_instant: now,
            next_frame_at: now,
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

        let now = Instant::now();
        if self.next_frame_at > now {
            let wait = self
                .next_frame_at
                .saturating_duration_since(now)
                .min(Duration::from_millis(u64::from(timeout_ms)));
            std::thread::sleep(wait);
        }
        self.next_frame_at = Instant::now() + self.frame_period;

        let image = unsafe { CGDisplayCreateImage(self.display_id) };
        if image.is_null() {
            return Err(CaptureError::InitFailed(
                "macOS Screen Recording permission required (Grant Qlen in System Settings -> Privacy & Security -> Screen Recording)".into(),
            ));
        }

        let w = unsafe { CGImageGetWidth(image) } as u32;
        let h = unsafe { CGImageGetHeight(image) } as u32;
        let src_stride = unsafe { CGImageGetBytesPerRow(image) };
        let provider = unsafe { CGImageGetDataProvider(image) };
        let cf_data = unsafe { CGDataProviderCopyData(provider) };

        let mut pb: CVPixelBufferRef = ptr::null_mut();
        let status = unsafe {
            CVPixelBufferCreate(
                ptr::null(),
                w as usize,
                h as usize,
                K_CV_PIXEL_FORMAT_TYPE_32_BGRA,
                ptr::null(),
                &mut pb,
            )
        };

        if status != 0 || pb.is_null() || cf_data.is_null() {
            if !cf_data.is_null() {
                unsafe { CFRelease(cf_data) };
            }
            if !pb.is_null() {
                unsafe { CFRelease(pb.cast()) };
            }
            unsafe { CGImageRelease(image) };
            return Err(CaptureError::StreamInterrupted(format!(
                "CVPixelBufferCreate failed ({status})"
            )));
        }

        unsafe {
            let _ = CVPixelBufferLockBaseAddress(pb, 0);
            let dst = CVPixelBufferGetBaseAddress(pb);
            let dst_stride = CVPixelBufferGetBytesPerRow(pb);
            let src = CFDataGetBytePtr(cf_data);
            let src_len = CFDataGetLength(cf_data).max(0) as usize;
            let row_copy = src_stride.min(dst_stride);
            if !dst.is_null() && !src.is_null() {
                for row in 0..(h as usize) {
                    let src_off = row * src_stride;
                    if src_off + row_copy > src_len {
                        break;
                    }
                    ptr::copy_nonoverlapping(src.add(src_off), dst.add(row * dst_stride), row_copy);
                }
            }
            let _ = CVPixelBufferUnlockBaseAddress(pb, 0);
            CFRelease(cf_data);
            CGImageRelease(image);
        }

        let gpu_frame = Arc::new(unsafe { MacGpuFrame::from_owned(pb, w, h) });
        let pts_us = self.start_instant.elapsed().as_micros() as i64;
        self.width = w;
        self.height = h;

        Ok(CapturedFrame {
            width: w,
            height: h,
            pixel_format: PixelFormat::Bgra8Unorm,
            color_space: if self.is_hdr {
                ColorSpace::Hdr10PqRec2020
            } else {
                ColorSpace::SdrRec709
            },
            pts_us,
            surface: FrameSurface::NativeGpu(gpu_frame),
        })
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}
