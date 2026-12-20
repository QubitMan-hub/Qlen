use std::collections::HashMap;
use std::mem::size_of;

use windows::core::{Interface, PCWSTR};
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW, ENUM_CURRENT_SETTINGS,
    HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use windows_core::BOOL;

use crate::{CaptureError, CaptureResult, MonitorInfo};

/// Internal handle + info pairing for starting monitor/region WGC sessions.
pub struct ResolvedMonitor {
    pub handle: HMONITOR,
    pub info: MonitorInfo,
}

/// Enumerates all attached displays with refresh rates and DXGI HDR detection (Lesson #7).
pub fn enumerate_monitors_with_handles() -> CaptureResult<Vec<ResolvedMonitor>> {
    let hdr_by_device = query_dxgi_hdr_map();
    let mut raw: Vec<(HMONITOR, MONITORINFOEXW)> = Vec::new();

    unsafe extern "system" fn enum_proc(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        lparam: LPARAM,
    ) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, MONITORINFOEXW)>) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() } {
            list.push((hmon, mi));
        }
        BOOL(1)
    }

    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_proc),
            LPARAM((&mut raw as *mut Vec<(HMONITOR, MONITORINFOEXW)>) as isize),
        )
        .as_bool()
    };
    if !ok {
        return Err(CaptureError::InitFailed(
            "EnumDisplayMonitors failed".into(),
        ));
    }

    let mut out = Vec::with_capacity(raw.len());
    for (idx, (handle, mi)) in raw.into_iter().enumerate() {
        let dev_name = utf16_z_to_string(&mi.szDevice);
        let rc = mi.monitorInfo.rcMonitor;
        let mut width = (rc.right - rc.left).max(0) as u32;
        let mut height = (rc.bottom - rc.top).max(0) as u32;
        let mut refresh_hz = 60u32;

        // Query true physical mode dimensions & refresh rate via EnumDisplaySettingsW.
        let mut dm = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        let ok_mode = unsafe {
            EnumDisplaySettingsW(PCWSTR(mi.szDevice.as_ptr()), ENUM_CURRENT_SETTINGS, &mut dm)
                .as_bool()
        };
        if ok_mode {
            if dm.dmPelsWidth > 0 && dm.dmPelsHeight > 0 {
                width = dm.dmPelsWidth;
                height = dm.dmPelsHeight;
            }
            if dm.dmDisplayFrequency > 0 {
                refresh_hz = dm.dmDisplayFrequency;
            }
        }

        let is_primary = (mi.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0;
        let is_hdr = hdr_by_device.get(&dev_name).copied().unwrap_or(false);
        let display_label = if is_primary {
            format!("Display {} (Primary)", idx + 1)
        } else {
            format!("Display {}", idx + 1)
        };

        out.push(ResolvedMonitor {
            handle,
            info: MonitorInfo {
                id: dev_name,
                name: display_label,
                width,
                height,
                refresh_hz,
                is_primary,
                is_hdr,
                x: rc.left,
                y: rc.top,
            },
        });
    }

    Ok(out)
}

fn query_dxgi_hdr_map() -> HashMap<String, bool> {
    let mut map = HashMap::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return map;
    };

    let mut adapter_idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
        adapter_idx += 1;
        let mut output_idx = 0u32;
        while let Ok(output) = unsafe { adapter.EnumOutputs(output_idx) } {
            output_idx += 1;
            if let Ok(output6) = output.cast::<IDXGIOutput6>() {
                if let Ok(desc) = unsafe { output6.GetDesc1() } {
                    let name = utf16_z_to_string(&desc.DeviceName);
                    let is_hdr = desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                    map.insert(name, is_hdr);
                }
            }
        }
    }
    map
}

fn utf16_z_to_string(slice: &[u16]) -> String {
    let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
    String::from_utf16_lossy(&slice[..end])
}
