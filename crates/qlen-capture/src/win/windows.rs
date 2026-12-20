use std::ffi::c_void;
use std::mem::size_of;
use std::path::Path;

use windows::core::PWSTR;
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED};
use windows::Win32::System::Threading::{
    OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowLongPtrW, GetWindowRect, GetWindowTextLengthW,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindowVisible, GWL_EXSTYLE,
    WS_EX_TOOLWINDOW,
};
use windows_core::BOOL;

use crate::{CaptureError, CaptureResult, WindowInfo};

/// Known Windows 10/11 ghost, shell, and UAC/IME helper window classes to ignore (Lesson #8).
const IGNORED_CLASSES: &[&str] = &[
    "Progman",
    "WorkerW",
    "Shell_TrayWnd",
    "Shell_SecondaryTrayWnd",
    "UAC_InputIndicatorOverlayWnd",
    "Windows.UI.Core.CoreWindow",
    "MultitaskingViewFrame",
    "ForegroundStaging",
    "ApplicationManager_DesktopShellWindow",
    "EdgeUiInputTopWndClass",
];

/// Enumerates real visible, non-cloaked, non-iconic top-level windows (ZergVOD Lesson #8).
pub fn enumerate_real_windows() -> CaptureResult<Vec<WindowInfo>> {
    let mut results: Vec<WindowInfo> = Vec::new();

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        let list = unsafe { &mut *(lparam.0 as *mut Vec<WindowInfo>) };
        if let Some(info) = inspect_capturable_window(hwnd) {
            list.push(info);
        }
        BOOL(1)
    }

    let ok = unsafe {
        EnumWindows(
            Some(enum_proc),
            LPARAM((&mut results as *mut Vec<WindowInfo>) as isize),
        )
        .is_ok()
    };
    if !ok {
        return Err(CaptureError::InitFailed("EnumWindows failed".into()));
    }

    Ok(results)
}

fn inspect_capturable_window(hwnd: HWND) -> Option<WindowInfo> {
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }

        // Ignore tool-window overlays.
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex_style & WS_EX_TOOLWINDOW.0) != 0 {
            return None;
        }

        // Ignore DWM-cloaked UWP/virtual-desktop/background helper windows.
        let mut cloaked: u32 = 0;
        let _ = DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            (&mut cloaked as *mut u32).cast::<c_void>(),
            size_of::<u32>() as u32,
        );
        if cloaked != 0 {
            return None;
        }

        // Must have meaningful non-zero size (filters 0x0 IME/UAC helpers).
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return None;
        }
        let width = (rect.right - rect.left).max(0) as u32;
        let height = (rect.bottom - rect.top).max(0) as u32;
        if width < 64 || height < 64 {
            return None;
        }

        // Filter known OS shell/ghost classes.
        let mut class_buf = [0u16; 128];
        let class_len = GetClassNameW(hwnd, &mut class_buf) as usize;
        let class_name = String::from_utf16_lossy(&class_buf[..class_len]);
        if IGNORED_CLASSES.contains(&class_name.as_str()) {
            return None;
        }

        // Must have a non-empty title.
        let title_len = GetWindowTextLengthW(hwnd);
        if title_len <= 0 {
            return None;
        }
        let mut title_buf = vec![0u16; (title_len as usize) + 1];
        let written = GetWindowTextW(hwnd, &mut title_buf) as usize;
        let title = String::from_utf16_lossy(&title_buf[..written]);
        if title.trim().is_empty() {
            return None;
        }

        let mut pid: u32 = 0;
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let process_name = query_process_basename(pid).unwrap_or_else(|| "unknown.exe".into());

        Some(WindowInfo {
            id: hwnd.0 as usize as u64,
            title,
            process_name,
            pid,
            width,
            height,
        })
    }
}

fn query_process_basename(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            handle,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(handle);
        if !ok || len == 0 {
            return None;
        }
        let full = String::from_utf16_lossy(&buf[..len as usize]);
        Path::new(&full)
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
    }
}
