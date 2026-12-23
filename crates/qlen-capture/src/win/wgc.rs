use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::{Condvar, Mutex};
use qlen_core::{shared_monotonic_us, ColorSpace, PixelFormat};
use tracing::{debug, warn};
use windows::core::{factory, Interface};
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::HWND;
use windows::Win32::Graphics::Direct3D11::{
    ID3D11Device, ID3D11Texture2D, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Gdi::{MonitorFromWindow, HMONITOR, MONITOR_DEFAULTTONEAREST};
use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;

use super::d3d::{create_shared_d3d11_device_for_monitor, SharedD3d11};
use super::monitors::enumerate_monitors_with_handles;
use super::{CropRect, WinGpuFrame};
use crate::{
    CaptureError, CaptureResult, CaptureSessionConfig, CaptureStream, CaptureTarget, CapturedFrame,
    FrameSurface,
};

struct FrameSignal {
    state: Mutex<(bool, bool)>, // (pending, closed)
    condvar: Condvar,
}

impl FrameSignal {
    fn new() -> Self {
        Self {
            state: Mutex::new((false, false)),
            condvar: Condvar::new(),
        }
    }

    fn notify_frame(&self) {
        let mut s = self.state.lock();
        s.0 = true;
        self.condvar.notify_one();
    }

    fn notify_closed(&self) {
        let mut s = self.state.lock();
        s.1 = true;
        s.0 = true;
        self.condvar.notify_all();
    }
}

/// Zero-copy Windows Graphics Capture stream delivering `ID3D11Texture2D` GPU surfaces.
pub struct WgcCaptureStream {
    shared: SharedD3d11,
    _item: GraphicsCaptureItem,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    signal: Arc<FrameSignal>,
    pool_size: SizeInt32,
    wgc_format: DirectXPixelFormat,
    pixel_format: PixelFormat,
    color_space: ColorSpace,
    crop_rect: Option<CropRect>,
    output_dims: (u32, u32),
    /// Small GPU-only VRAM ring so WGC pool frames can be released immediately without CPU copy.
    vram_ring: Vec<ID3D11Texture2D>,
    vram_ring_idx: usize,
    stopped: bool,
}

// SAFETY: `WgcCaptureStream` is only accessed via `&mut self` (single consumer thread), and its
// `ID3D11Device` has `ID3D10Multithread::SetMultithreadProtected(true)` enabled.
unsafe impl Send for WgcCaptureStream {}

impl WgcCaptureStream {
    pub fn start(config: CaptureSessionConfig) -> CaptureResult<Self> {
        let (target_hmon, item, is_hdr, crop_rect) = match &config.target {
            CaptureTarget::PrimaryMonitor => {
                let monitors = enumerate_monitors_with_handles()?;
                let mon = monitors
                    .into_iter()
                    .find(|m| m.info.is_primary)
                    .ok_or_else(|| CaptureError::TargetNotFound("no primary monitor".into()))?;
                (
                    Some(mon.handle),
                    create_item_for_monitor(mon.handle)?,
                    mon.info.is_hdr,
                    None,
                )
            }
            CaptureTarget::MonitorId(id) => {
                let monitors = enumerate_monitors_with_handles()?;
                let mon = monitors
                    .into_iter()
                    .find(|m| m.info.id == *id)
                    .ok_or_else(|| CaptureError::TargetNotFound(format!("monitor {id}")))?;
                (
                    Some(mon.handle),
                    create_item_for_monitor(mon.handle)?,
                    mon.info.is_hdr,
                    None,
                )
            }
            CaptureTarget::WindowId(hwnd_val) => {
                let hwnd = HWND(*hwnd_val as usize as *mut core::ffi::c_void);
                let hmon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                let opt_hmon = if hmon.is_invalid() { None } else { Some(hmon) };
                let is_hdr = enumerate_monitors_with_handles()?
                    .iter()
                    .any(|m| m.handle == hmon && m.info.is_hdr);
                (opt_hmon, create_item_for_window(hwnd)?, is_hdr, None)
            }
            CaptureTarget::Region {
                monitor_id,
                x,
                y,
                width,
                height,
            } => {
                let monitors = enumerate_monitors_with_handles()?;
                let mon = monitors
                    .into_iter()
                    .find(|m| {
                        m.info.id == *monitor_id || (monitor_id.is_empty() && m.info.is_primary)
                    })
                    .ok_or_else(|| CaptureError::TargetNotFound(format!("monitor {monitor_id}")))?;
                let crop = CropRect {
                    x: (*x).max(0) as u32,
                    y: (*y).max(0) as u32,
                    width: (*width).max(16),
                    height: (*height).max(16),
                };
                (
                    Some(mon.handle),
                    create_item_for_monitor(mon.handle)?,
                    mon.info.is_hdr,
                    Some(crop),
                )
            }
        };

        let shared = create_shared_d3d11_device_for_monitor(target_hmon)?;

        let item_size = item.Size().map_err(|e| {
            CaptureError::InitFailed(format!("GraphicsCaptureItem::Size failed: {e}"))
        })?;
        if item_size.Width <= 0 || item_size.Height <= 0 {
            return Err(CaptureError::InitFailed(format!(
                "invalid capture item size {}x{}",
                item_size.Width, item_size.Height
            )));
        }

        // Capture HDR monitors in 16-bit linear scRGB so highlights survive to tone-mapping.
        let (wgc_format, pixel_format, color_space) = if is_hdr {
            (
                DirectXPixelFormat::R16G16B16A16Float,
                PixelFormat::Rgba16Float,
                ColorSpace::ScRgbLinear,
            )
        } else {
            (
                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                PixelFormat::Bgra8Unorm,
                ColorSpace::SdrRec709,
            )
        };

        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &shared.winrt_device,
            wgc_format,
            2,
            item_size,
        )
        .map_err(|e| {
            CaptureError::InitFailed(format!(
                "Direct3D11CaptureFramePool::CreateFreeThreaded failed: {e}"
            ))
        })?;

        let session = frame_pool
            .CreateCaptureSession(&item)
            .map_err(|e| CaptureError::InitFailed(format!("CreateCaptureSession failed: {e}")))?;

        let _ = session.SetIsCursorCaptureEnabled(config.capture_cursor);
        if let Err(e) = session.SetIsBorderRequired(false) {
            // Windows 10 cannot hide it. It is drawn on the screen and is not in the recording.
            warn!(error = %e, "Windows shows its yellow capture border on this version");
        }

        let signal = Arc::new(FrameSignal::new());
        {
            let sig = Arc::clone(&signal);
            let handler = TypedEventHandler::<
                Direct3D11CaptureFramePool,
                windows::core::IInspectable,
            >::new(move |_, _| {
                sig.notify_frame();
                Ok(())
            });
            frame_pool.FrameArrived(&handler).map_err(|e| {
                CaptureError::InitFailed(format!("FrameArrived subscribe failed: {e}"))
            })?;
        }
        {
            let sig = Arc::clone(&signal);
            let handler =
                TypedEventHandler::<GraphicsCaptureItem, windows::core::IInspectable>::new(
                    move |_, _| {
                        sig.notify_closed();
                        Ok(())
                    },
                );
            item.Closed(&handler).map_err(|e| {
                CaptureError::InitFailed(format!("Item::Closed subscribe failed: {e}"))
            })?;
        }

        session
            .StartCapture()
            .map_err(|e| CaptureError::InitFailed(format!("StartCapture failed: {e}")))?;

        let output_dims = match crop_rect {
            Some(c) => (c.width, c.height),
            None => (item_size.Width as u32, item_size.Height as u32),
        };

        let vram_ring = allocate_vram_ring(
            &shared.device,
            item_size.Width as u32,
            item_size.Height as u32,
            pixel_format,
            3,
        )?;

        debug!(
            width = output_dims.0,
            height = output_dims.1,
            hdr = is_hdr,
            "Started Windows Graphics Capture zero-copy stream"
        );

        Ok(Self {
            shared,
            _item: item,
            frame_pool,
            session,
            signal,
            pool_size: item_size,
            wgc_format,
            pixel_format,
            color_space,
            crop_rect,
            output_dims,
            vram_ring,
            vram_ring_idx: 0,
            stopped: false,
        })
    }

    fn pull_latest_wgc_frame(&mut self) -> CaptureResult<Option<Direct3D11CaptureFrame>> {
        // Drain to the most recent frame so capture latency never builds up.
        let mut latest: Option<Direct3D11CaptureFrame> = None;
        while let Ok(frame) = self.frame_pool.TryGetNextFrame() {
            if let Some(prev) = latest.replace(frame) {
                let _ = prev.Close();
            }
        }
        Ok(latest)
    }

    fn handle_resize_if_needed(&mut self, content_size: SizeInt32) -> CaptureResult<()> {
        if content_size.Width <= 0 || content_size.Height <= 0 {
            return Ok(());
        }
        if content_size.Width != self.pool_size.Width
            || content_size.Height != self.pool_size.Height
        {
            warn!(
                old_w = self.pool_size.Width,
                old_h = self.pool_size.Height,
                new_w = content_size.Width,
                new_h = content_size.Height,
                "WGC capture target resized; recreating frame pool cleanly"
            );
            self.frame_pool
                .Recreate(&self.shared.winrt_device, self.wgc_format, 2, content_size)
                .map_err(|e| {
                    CaptureError::StreamInterrupted(format!("WGC Recreate failed: {e}"))
                })?;
            self.pool_size = content_size;
            if self.crop_rect.is_none() {
                self.output_dims = (content_size.Width as u32, content_size.Height as u32);
            }
            self.vram_ring = allocate_vram_ring(
                &self.shared.device,
                content_size.Width as u32,
                content_size.Height as u32,
                self.pixel_format,
                3,
            )?;
            self.vram_ring_idx = 0;
        }
        Ok(())
    }
}

impl CaptureStream for WgcCaptureStream {
    fn dimensions(&self) -> (u32, u32) {
        self.output_dims
    }

    fn next_frame(&mut self, timeout_ms: u32) -> CaptureResult<CapturedFrame> {
        if self.stopped {
            return Err(CaptureError::StreamInterrupted("stream stopped".into()));
        }

        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        let frame = loop {
            if self.signal.state.lock().1 {
                return Err(CaptureError::StreamInterrupted(
                    "capture target window/monitor closed".into(),
                ));
            }
            if let Some(f) = self.pull_latest_wgc_frame()? {
                break f;
            }
            let now = Instant::now();
            if now >= deadline {
                return Err(CaptureError::Timeout);
            }
            let mut state = self.signal.state.lock();
            if state.1 {
                return Err(CaptureError::StreamInterrupted(
                    "capture target window/monitor closed".into(),
                ));
            }
            if !state.0 {
                let remaining = deadline.saturating_duration_since(now);
                let _ = self.signal.condvar.wait_for(&mut state, remaining);
            }
            state.0 = false;
        };

        let content_size = frame
            .ContentSize()
            .map_err(|e| CaptureError::StreamInterrupted(format!("ContentSize failed: {e}")))?;
        self.handle_resize_if_needed(content_size)?;

        let surface = frame
            .Surface()
            .map_err(|e| CaptureError::StreamInterrupted(format!("Surface failed: {e}")))?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(|e| {
            CaptureError::StreamInterrupted(format!("DXGI surface cast failed: {e}"))
        })?;
        let src_tex: ID3D11Texture2D = unsafe {
            access
                .GetInterface()
                .map_err(|e| CaptureError::StreamInterrupted(format!("GetInterface failed: {e}")))?
        };

        // Guard CopyResource against WGC frames still carrying the pre-resize texture dimensions.
        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        let mut dst_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe {
            src_tex.GetDesc(&mut src_desc);
            self.vram_ring[self.vram_ring_idx].GetDesc(&mut dst_desc);
        }
        if src_desc.Width != dst_desc.Width || src_desc.Height != dst_desc.Height {
            self.vram_ring = allocate_vram_ring(
                &self.shared.device,
                src_desc.Width,
                src_desc.Height,
                self.pixel_format,
                3,
            )?;
            self.vram_ring_idx = 0;
        }

        // GPU-to-GPU VRAM copy into our private 3-texture ring (<0.05 ms, 0% CPU, zero PCIe readback)
        // so we can immediately release the WGC pool frame back to Windows compositor.
        let dst_tex = self.vram_ring[self.vram_ring_idx].clone();
        self.vram_ring_idx = (self.vram_ring_idx + 1) % self.vram_ring.len();
        unsafe {
            self.shared.context.CopyResource(&dst_tex, &src_tex);
        }
        let _ = frame.Close();

        let pts_us = shared_monotonic_us();
        let gpu_frame = Arc::new(WinGpuFrame {
            device: self.shared.device.clone(),
            context: self.shared.context.clone(),
            texture: dst_tex,
            crop_rect: self.crop_rect,
        });

        Ok(CapturedFrame {
            width: self.output_dims.0,
            height: self.output_dims.1,
            pixel_format: self.pixel_format,
            color_space: self.color_space,
            pts_us,
            surface: FrameSurface::NativeGpu(gpu_frame),
        })
    }

    fn stop(&mut self) {
        if !self.stopped {
            self.stopped = true;
            let _ = self.session.Close();
            let _ = self.frame_pool.Close();
        }
    }
}

impl Drop for WgcCaptureStream {
    fn drop(&mut self) {
        self.stop();
    }
}

fn create_item_for_monitor(hmon: HMONITOR) -> CaptureResult<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
        CaptureError::InitFailed(format!("IGraphicsCaptureItemInterop factory failed: {e}"))
    })?;
    unsafe {
        interop
            .CreateForMonitor(hmon)
            .map_err(|e| CaptureError::InitFailed(format!("CreateForMonitor failed: {e}")))
    }
}

fn create_item_for_window(hwnd: HWND) -> CaptureResult<GraphicsCaptureItem> {
    let interop = factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(|e| {
        CaptureError::InitFailed(format!("IGraphicsCaptureItemInterop factory failed: {e}"))
    })?;
    unsafe {
        interop
            .CreateForWindow(hwnd)
            .map_err(|e| CaptureError::InitFailed(format!("CreateForWindow failed: {e}")))
    }
}

fn allocate_vram_ring(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    pixel_format: PixelFormat,
    count: usize,
) -> CaptureResult<Vec<ID3D11Texture2D>> {
    let dxgi_format = match pixel_format {
        PixelFormat::Rgba16Float => DXGI_FORMAT_R16G16B16A16_FLOAT,
        _ => DXGI_FORMAT_B8G8R8A8_UNORM,
    };
    let desc = D3D11_TEXTURE2D_DESC {
        // Exactly as large as the picture: Windows silently skips a copy between other sizes.
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: dxgi_format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_DEFAULT,
        BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
        CPUAccessFlags: 0,
        MiscFlags: 0,
    };

    let mut textures = Vec::with_capacity(count);
    for _ in 0..count {
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut tex))
                .map_err(|e| CaptureError::InitFailed(format!("CreateTexture2D failed: {e}")))?;
        }
        textures.push(
            tex.ok_or_else(|| CaptureError::InitFailed("CreateTexture2D returned null".into()))?,
        );
    }
    Ok(textures)
}
