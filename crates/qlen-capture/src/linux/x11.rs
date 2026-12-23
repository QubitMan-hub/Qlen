use std::os::fd::{FromRawFd, OwnedFd};
use std::ptr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use qlen_core::{shared_monotonic_us, ColorSpace, PixelFormat};
use x11rb::connection::Connection;
use x11rb::protocol::composite::{ConnectionExt as _, Redirect};
use x11rb::protocol::randr::{ConnectionExt as _, NotifyMask};
use x11rb::protocol::shm::ConnectionExt as _;
use x11rb::protocol::xfixes::{ConnectionExt as _, GetCursorImageReply};
use x11rb::protocol::xproto::{ConnectionExt as _, ImageFormat, MapState};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;

use super::displays::enumerate_linux_monitors;
use crate::{
    CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, CaptureTarget, CapturedFrame,
    FrameSurface,
};

const ALL_PLANES: u32 = !0;

fn interrupted(what: &str, err: impl std::fmt::Display) -> CaptureError {
    CaptureError::StreamInterrupted(format!("{what}: {err}"))
}

/// Memory shared with the X server, so that pictures do not go through a socket.
struct SharedImage {
    segment: u32,
    bytes: *mut u8,
    len: usize,
}

impl SharedImage {
    fn new(conn: &RustConnection, len: usize) -> Option<Self> {
        let raw = unsafe { libc::memfd_create(c"qlen-frame".as_ptr(), libc::MFD_CLOEXEC) };
        if raw < 0 {
            return None;
        }
        let file = unsafe { OwnedFd::from_raw_fd(raw) };
        if unsafe { libc::ftruncate(raw, len as libc::off_t) } != 0 {
            return None;
        }
        let shared = libc::MAP_SHARED;
        let map = unsafe { libc::mmap(ptr::null_mut(), len, libc::PROT_READ, shared, raw, 0) };
        if map == libc::MAP_FAILED {
            return None;
        }
        let image = Self {
            segment: conn.generate_id().ok()?,
            bytes: map.cast(),
            len,
        };
        let attached = conn.shm_attach_fd(image.segment, file, false).ok()?;
        attached.check().ok()?;
        Some(image)
    }
}

impl Drop for SharedImage {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.bytes.cast(), self.len) };
    }
}

/// Where the next picture is read from.
#[derive(Clone, Copy)]
struct Area {
    drawable: u32,
    x: i16,
    y: i16,
    width: u16,
    height: u16,
    /// Place of the picture on the screen, to find the mouse pointer in it.
    screen_x: i16,
    screen_y: i16,
}

/// One window. The X server keeps its whole picture, also where other windows cover it.
struct WindowSource {
    id: u32,
    visible: bool,
    area: Area,
}

impl WindowSource {
    fn new(conn: &RustConnection, id: u32) -> CaptureResult<Self> {
        let redirect = || -> Result<(), Box<dyn std::error::Error>> {
            conn.composite_query_version(0, 4)?.reply()?;
            conn.composite_redirect_window(id, Redirect::AUTOMATIC)?
                .check()?;
            Ok(())
        };
        redirect().map_err(|e| CaptureError::TargetNotFound(format!("X11 window {id}: {e}")))?;
        let mut window = Self {
            id,
            visible: false,
            area: Area {
                drawable: 0,
                x: 0,
                y: 0,
                width: 0,
                height: 0,
                screen_x: 0,
                screen_y: 0,
            },
        };
        window.update(conn)?;
        if window.area.drawable == 0 {
            return Err(CaptureError::InitFailed("the window is minimized".into()));
        }
        Ok(window)
    }

    /// Follows the window. While it is minimized, its last picture stays.
    fn update(&mut self, conn: &RustConnection) -> CaptureResult<()> {
        let closed = |e: &dyn std::fmt::Display| interrupted("the window was closed", e);
        let geometry = conn.get_geometry(self.id).map_err(|e| closed(&e))?;
        let attributes = conn
            .get_window_attributes(self.id)
            .map_err(|e| closed(&e))?;
        let geometry = geometry.reply().map_err(|e| closed(&e))?;
        let visible = attributes.reply().map_err(|e| closed(&e))?.map_state == MapState::VIEWABLE;
        let corner = conn
            .translate_coordinates(self.id, geometry.root, 0, 0)
            .map_err(|e| closed(&e))?
            .reply()
            .map_err(|e| closed(&e))?;
        (self.area.screen_x, self.area.screen_y) = (corner.dst_x, corner.dst_y);

        let same_size = (self.area.width, self.area.height) == (geometry.width, geometry.height);
        if visible && !(self.visible && same_size) {
            // The old picture does not follow a new size.
            let pixmap = conn.generate_id().map_err(|e| closed(&e))?;
            let named = conn.composite_name_window_pixmap(self.id, pixmap);
            if named.is_ok_and(|c| c.check().is_ok()) {
                if self.area.drawable != 0 {
                    let _ = conn.free_pixmap(self.area.drawable);
                }
                self.area.drawable = pixmap;
                self.area.x = geometry.border_width as i16;
                self.area.y = geometry.border_width as i16;
                self.area.width = geometry.width;
                self.area.height = geometry.height;
                self.visible = true;
            }
        } else {
            self.visible = visible;
        }
        Ok(())
    }
}

/// Screen, window or region capture for X11 sessions.
pub struct X11CaptureStream {
    conn: RustConnection,
    screen: Area,
    window: Option<WindowSource>,
    shared: Option<SharedImage>,
    show_cursor: bool,
    frame_period: Duration,
    next_tick: Instant,
    stopped: bool,
}

// The shared memory is only read here, and unmapped once.
unsafe impl Send for X11CaptureStream {}

impl X11CaptureStream {
    pub fn start(config: CaptureSessionConfig) -> CaptureResult<Self> {
        let (conn, screen_num) = x11rb::connect(None)
            .map_err(|e| CaptureError::InitFailed(format!("X11 display connect failed: {e}")))?;
        let root = &conn.setup().roots[screen_num];
        if !matches!(root.root_depth, 24 | 32) {
            return Err(CaptureError::InitFailed(format!(
                "the screen uses {}-bit color, Qlen needs 24-bit on X11",
                root.root_depth
            )));
        }
        let (root_id, root_w, root_h) = (root.root, root.width_in_pixels, root.height_in_pixels);

        let monitors = enumerate_linux_monitors().unwrap_or_default();
        let wanted = match &config.target {
            CaptureTarget::Region {
                x,
                y,
                width,
                height,
                ..
            } => Some((*x, *y, *width, *height)),
            CaptureTarget::MonitorId(id) => monitors
                .iter()
                .find(|m| m.id == *id)
                .map(|m| (m.x, m.y, m.width, m.height)),
            CaptureTarget::PrimaryMonitor | CaptureTarget::WindowId(_) => monitors
                .iter()
                .find(|m| m.is_primary)
                .map(|m| (m.x, m.y, m.width, m.height)),
        };
        let (x, y, width, height) = wanted.unwrap_or((0, 0, u32::from(root_w), u32::from(root_h)));
        // The X server refuses a picture that reaches over the edge.
        let fit = |at: i32, len: u32, edge: u16| {
            let at = at.clamp(0, i32::from(edge) - 16);
            let room = u32::from(edge) - at as u32;
            (at as i16, (len.min(room) & !1).max(16) as u16)
        };
        let (x, width) = fit(x, width, root_w);
        let (y, height) = fit(y, height, root_h);
        let screen = Area {
            drawable: root_id,
            x,
            y,
            width,
            height,
            screen_x: x,
            screen_y: y,
        };

        let window = match &config.target {
            CaptureTarget::WindowId(id) => Some(WindowSource::new(&conn, *id as u32)?),
            _ => {
                let _ = conn.randr_select_input(root_id, NotifyMask::SCREEN_CHANGE);
                None
            }
        };
        let cursor_ready = || conn.xfixes_query_version(5, 0).ok()?.reply().ok();
        let show_cursor = config.capture_cursor && cursor_ready().is_some();
        let shared = SharedImage::new(&conn, usize::from(root_w) * usize::from(root_h) * 4);

        let fps = config.fps.clamp(15, 240);
        Ok(Self {
            conn,
            screen,
            window,
            shared,
            show_cursor,
            frame_period: Duration::from_nanos(1_000_000_000 / u64::from(fps)),
            next_tick: Instant::now(),
            stopped: false,
        })
    }

    fn area(&self) -> Area {
        self.window.as_ref().map_or(self.screen, |w| w.area)
    }

    fn read_pixels(&self, area: Area) -> CaptureResult<Arc<[u8]>> {
        let failed = |e: &dyn std::fmt::Display| interrupted("X11 gave no picture", e);
        let len = usize::from(area.width) * usize::from(area.height) * 4;
        if let Some(shared) = self.shared.as_ref().filter(|s| len <= s.len) {
            self.conn
                .shm_get_image(
                    area.drawable,
                    area.x,
                    area.y,
                    area.width,
                    area.height,
                    ALL_PLANES,
                    ImageFormat::Z_PIXMAP.into(),
                    shared.segment,
                    0,
                )
                .map_err(|e| failed(&e))?
                .reply()
                .map_err(|e| failed(&e))?;
            return Ok(Arc::from(unsafe {
                std::slice::from_raw_parts(shared.bytes, len)
            }));
        }
        let reply = self
            .conn
            .get_image(
                ImageFormat::Z_PIXMAP,
                area.drawable,
                area.x,
                area.y,
                area.width,
                area.height,
                ALL_PLANES,
            )
            .map_err(|e| failed(&e))?
            .reply()
            .map_err(|e| failed(&e))?;
        Ok(Arc::from(reply.data))
    }
}

/// Draws the mouse pointer. Its colors are already multiplied with its opacity.
fn draw_cursor(bgra: &mut [u8], area: Area, cursor: &GetCursorImageReply) {
    let left = i32::from(cursor.x) - i32::from(cursor.xhot) - i32::from(area.screen_x);
    let top = i32::from(cursor.y) - i32::from(cursor.yhot) - i32::from(area.screen_y);
    let (width, height) = (i32::from(area.width), i32::from(area.height));
    for (i, argb) in cursor.cursor_image.iter().enumerate() {
        let x = left + i as i32 % i32::from(cursor.width.max(1));
        let y = top + i as i32 / i32::from(cursor.width.max(1));
        if argb >> 24 == 0 || !(0..width).contains(&x) || !(0..height).contains(&y) {
            continue;
        }
        let at = (y * width + x) as usize * 4;
        let Some(pixel) = bgra.get_mut(at..at + 3) else {
            return;
        };
        for (below, above) in pixel.iter_mut().zip(argb.to_le_bytes()) {
            let see_through = 255 - (argb >> 24);
            *below = above.saturating_add((u32::from(*below) * see_through / 255) as u8);
        }
    }
}

impl CaptureStream for X11CaptureStream {
    fn dimensions(&self) -> (u32, u32) {
        let area = self.area();
        (
            u32::from(area.width.max(16)),
            u32::from(area.height.max(16)),
        )
    }

    fn next_frame(&mut self, timeout_ms: u32) -> CaptureResult<CapturedFrame> {
        if self.stopped {
            return Err(CaptureError::StreamInterrupted("stream stopped".into()));
        }
        let wait = self.next_tick.saturating_duration_since(Instant::now());
        let limit = Duration::from_millis(u64::from(timeout_ms));
        std::thread::sleep(wait.min(limit));
        if wait > limit {
            return Err(CaptureError::Timeout);
        }
        self.next_tick = (self.next_tick + self.frame_period).max(Instant::now());

        while let Ok(Some(event)) = self.conn.poll_for_event() {
            if matches!(event, Event::RandrScreenChangeNotify(_)) {
                return Err(CaptureError::StreamInterrupted(
                    "the screen resolution changed".into(),
                ));
            }
        }
        if let Some(window) = &mut self.window {
            window.update(&self.conn)?;
        }
        let area = self.area();
        let mut data = self.read_pixels(area)?;
        if self.show_cursor {
            let cursor = self.conn.xfixes_get_cursor_image();
            let cursor = cursor.ok().and_then(|c| c.reply().ok());
            if let (Some(cursor), Some(pixels)) = (cursor, Arc::get_mut(&mut data)) {
                draw_cursor(pixels, area, &cursor);
            }
        }
        Ok(CapturedFrame {
            width: u32::from(area.width),
            height: u32::from(area.height),
            pixel_format: PixelFormat::Bgra8Unorm,
            color_space: ColorSpace::SdrRec709,
            pts_us: shared_monotonic_us(),
            surface: FrameSurface::CpuBgra8 {
                data,
                stride: u32::from(area.width) * 4,
            },
        })
    }

    fn stop(&mut self) {
        self.stopped = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_pointer_is_drawn_at_its_tip_and_cut_at_the_edge() {
        let area = Area {
            drawable: 0,
            x: 0,
            y: 0,
            width: 3,
            height: 2,
            screen_x: 100,
            screen_y: 50,
        };
        // Two by two, with the tip in the lower right pixel: solid red, half white, nothing, solid blue.
        let cursor = GetCursorImageReply {
            x: 101,
            y: 50,
            width: 2,
            height: 2,
            xhot: 1,
            yhot: 1,
            cursor_image: vec![0xFFFF_0000, 0x8080_8080, 0, 0xFF00_00FF],
            ..Default::default()
        };
        let mut picture = [100u8; 3 * 2 * 4];
        draw_cursor(&mut picture, area, &cursor);
        // Its upper half is above the picture.
        assert_eq!(
            picture[..12],
            [100, 100, 100, 100, 255, 0, 0, 100, 100, 100, 100, 100]
        );
        assert!(picture[12..].iter().all(|&b| b == 100));

        let lower = GetCursorImageReply { y: 51, ..cursor };
        draw_cursor(&mut picture, area, &lower);
        assert_eq!(picture[..4], [0, 0, 255, 100]);
        // Half of the blue that is there, plus the half white.
        assert_eq!(picture[4..8], [255, 128, 128, 100]);
        assert_eq!(picture[16..20], [255, 0, 0, 100]);
    }
}
