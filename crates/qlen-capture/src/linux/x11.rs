use std::sync::Arc;
use std::time::{Duration, Instant};

use qlen_core::{shared_monotonic_us, ColorSpace, PixelFormat};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, ImageFormat};
use x11rb::rust_connection::RustConnection;

use super::displays::enumerate_linux_monitors;
use crate::{
    CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, CaptureTarget, CapturedFrame,
    FrameSurface,
};

/// Real pure-Rust X11 (`x11rb`) display/window/region capture stream for X11 sessions.
pub struct X11CaptureStream {
    conn: RustConnection,
    drawable: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    frame_period: Duration,
    next_tick: Instant,
    stopped: bool,
}

impl X11CaptureStream {
    pub fn start(config: CaptureSessionConfig) -> CaptureResult<Self> {
        let (conn, screen_num) = x11rb::connect(None)
            .map_err(|e| CaptureError::InitFailed(format!("X11 display connect failed: {e}")))?;
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;

        let monitors = enumerate_linux_monitors().unwrap_or_default();
        let (drawable, x, y, width, height) = match &config.target {
            CaptureTarget::WindowId(wid) => {
                let geom = conn
                    .get_geometry(*wid as u32)
                    .map_err(|e| CaptureError::InitFailed(format!("X11 GetGeometry failed: {e}")))?
                    .reply()
                    .map_err(|e| CaptureError::TargetNotFound(format!("X11 window {wid}: {e}")))?;
                (
                    *wid as u32,
                    0i16,
                    0i16,
                    geom.width.max(16),
                    geom.height.max(16),
                )
            }
            CaptureTarget::Region {
                x,
                y,
                width,
                height,
                ..
            } => (
                root,
                *x as i16,
                *y as i16,
                (*width).clamp(16, u32::from(screen.width_in_pixels)) as u16,
                (*height).clamp(16, u32::from(screen.height_in_pixels)) as u16,
            ),
            CaptureTarget::MonitorId(id) => {
                if let Some(m) = monitors.iter().find(|m| m.id == *id) {
                    (
                        root,
                        m.x as i16,
                        m.y as i16,
                        m.width as u16,
                        m.height as u16,
                    )
                } else {
                    (root, 0, 0, screen.width_in_pixels, screen.height_in_pixels)
                }
            }
            CaptureTarget::PrimaryMonitor => {
                if let Some(m) = monitors.iter().find(|m| m.is_primary) {
                    (
                        root,
                        m.x as i16,
                        m.y as i16,
                        m.width as u16,
                        m.height as u16,
                    )
                } else {
                    (root, 0, 0, screen.width_in_pixels, screen.height_in_pixels)
                }
            }
        };

        let even_w = (width & !1).max(16);
        let even_h = (height & !1).max(16);
        let fps = config.fps.clamp(15, 240);

        Ok(Self {
            conn,
            drawable,
            x,
            y,
            width: even_w,
            height: even_h,
            frame_period: Duration::from_nanos(1_000_000_000 / u64::from(fps)),
            next_tick: Instant::now(),
            stopped: false,
        })
    }
}

impl CaptureStream for X11CaptureStream {
    fn dimensions(&self) -> (u32, u32) {
        (u32::from(self.width), u32::from(self.height))
    }

    fn next_frame(&mut self, timeout_ms: u32) -> CaptureResult<CapturedFrame> {
        if self.stopped {
            return Err(CaptureError::StreamInterrupted("stream stopped".into()));
        }
        let now = Instant::now();
        if self.next_tick > now {
            let wait = self
                .next_tick
                .saturating_duration_since(now)
                .min(Duration::from_millis(u64::from(timeout_ms)));
            if timeout_ms == 0 {
                return Err(CaptureError::Timeout);
            }
            std::thread::sleep(wait);
        }
        self.next_tick = Instant::now() + self.frame_period;

        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                self.drawable,
                self.x,
                self.y,
                self.width,
                self.height,
                !0u32,
            )
            .map_err(|e| CaptureError::StreamInterrupted(format!("X11 GetImage send failed: {e}")))?
            .reply()
            .map_err(|e| {
                CaptureError::StreamInterrupted(format!("X11 GetImage reply failed: {e}"))
            })?;

        let stride = u32::from(self.width) * 4;
        Ok(CapturedFrame {
            width: u32::from(self.width),
            height: u32::from(self.height),
            pixel_format: PixelFormat::Bgra8Unorm,
            color_space: ColorSpace::SdrRec709,
            pts_us: shared_monotonic_us(),
            surface: FrameSurface::CpuBgra8 {
                data: Arc::from(reply.data),
                stride,
            },
        })
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}
