use std::ffi::c_void;
use std::ptr;

use crate::{CaptureError, CaptureResult, MonitorInfo, WindowInfo};

type CGDirectDisplayID = u32;
type CGError = i32;
type CFTypeRef = *const c_void;
type CFArrayRef = *const c_void;
type CFDictionaryRef = *const c_void;
type CFStringRef = *const c_void;
type CFNumberRef = *const c_void;
type CGDisplayModeRef = *const c_void;
type CGColorSpaceRef = *const c_void;

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Debug, Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: i32 = 4;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGMainDisplayID() -> CGDirectDisplayID;
    fn CGGetActiveDisplayList(
        max_displays: u32,
        active_displays: *mut CGDirectDisplayID,
        display_count: *mut u32,
    ) -> CGError;
    fn CGDisplayBounds(display: CGDirectDisplayID) -> CGRect;
    fn CGDisplayCopyDisplayMode(display: CGDirectDisplayID) -> CGDisplayModeRef;
    fn CGDisplayModeGetPixelWidth(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: CGDisplayModeRef) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: CGDisplayModeRef) -> f64;
    fn CGDisplayModeRelease(mode: CGDisplayModeRef);
    fn CGDisplayCopyColorSpace(display: CGDirectDisplayID) -> CGColorSpaceRef;
    fn CGColorSpaceIsHDR(space: CGColorSpaceRef) -> bool;
    fn CGColorSpaceRelease(space: CGColorSpaceRef);
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRelease(cf: CFTypeRef);
    fn CFArrayGetCount(array: CFArrayRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFArrayRef, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: CFDictionaryRef, key: *const c_void) -> *const c_void;
    fn CFStringCreateWithBytes(
        alloc: CFTypeRef,
        bytes: *const u8,
        num_bytes: isize,
        encoding: u32,
        is_external: bool,
    ) -> CFStringRef;
    fn CFStringGetLength(s: CFStringRef) -> isize;
    fn CFStringGetCString(
        s: CFStringRef,
        buffer: *mut i8,
        buffer_size: isize,
        encoding: u32,
    ) -> bool;
    fn CFNumberGetValue(number: CFNumberRef, the_type: i32, value_ptr: *mut c_void) -> bool;
}

/// Enumerates attached macOS displays via CoreGraphics with physical Retina pixel resolution,
/// refresh rate, and HDR/EDR color-space detection (ZergVOD Lesson #7).
pub fn enumerate_macos_monitors() -> CaptureResult<Vec<MonitorInfo>> {
    let main_id = unsafe { CGMainDisplayID() };
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut count) };
    if err != 0 {
        return Err(CaptureError::InitFailed(format!(
            "CGGetActiveDisplayList failed with CGError {err}"
        )));
    }

    let mut out = Vec::with_capacity(count as usize);
    for (idx, &did) in ids.iter().take(count as usize).enumerate() {
        let bounds = unsafe { CGDisplayBounds(did) };
        let mut width = bounds.size.width.max(1.0) as u32;
        let mut height = bounds.size.height.max(1.0) as u32;
        let mut refresh_hz = 60u32;

        let mode = unsafe { CGDisplayCopyDisplayMode(did) };
        if !mode.is_null() {
            let pw = unsafe { CGDisplayModeGetPixelWidth(mode) } as u32;
            let ph = unsafe { CGDisplayModeGetPixelHeight(mode) } as u32;
            let hz = unsafe { CGDisplayModeGetRefreshRate(mode) };
            if pw > 0 && ph > 0 {
                width = pw;
                height = ph;
            }
            if hz > 1.0 {
                refresh_hz = hz.round() as u32;
            }
            unsafe { CGDisplayModeRelease(mode) };
        }

        let is_hdr = unsafe {
            let cs = CGDisplayCopyColorSpace(did);
            if cs.is_null() {
                false
            } else {
                let hdr = CGColorSpaceIsHDR(cs);
                CGColorSpaceRelease(cs);
                hdr
            }
        };

        let is_primary = did == main_id;
        let name = if is_primary {
            format!("Display {} (Primary)", idx + 1)
        } else {
            format!("Display {}", idx + 1)
        };

        out.push(MonitorInfo {
            id: did.to_string(),
            name,
            width,
            height,
            refresh_hz,
            is_primary,
            is_hdr,
            x: bounds.origin.x as i32,
            y: bounds.origin.y as i32,
        });
    }

    Ok(out)
}

/// Enumerates real on-screen normal-layer macOS windows (filtering Dock, Menu Bar, and tiny helpers).
pub fn enumerate_macos_windows() -> CaptureResult<Vec<WindowInfo>> {
    let arr = unsafe {
        CGWindowListCopyWindowInfo(
            K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS,
            0,
        )
    };
    if arr.is_null() {
        return Ok(Vec::new());
    }

    let k_num = cf_str("kCGWindowNumber");
    let k_owner = cf_str("kCGWindowOwnerName");
    let k_name = cf_str("kCGWindowName");
    let k_pid = cf_str("kCGWindowOwnerPID");
    let k_layer = cf_str("kCGWindowLayer");
    let k_bounds = cf_str("kCGWindowBounds");
    let k_w = cf_str("Width");
    let k_h = cf_str("Height");

    let mut out = Vec::new();
    let count = unsafe { CFArrayGetCount(arr) };
    for i in 0..count {
        let dict = unsafe { CFArrayGetValueAtIndex(arr, i) };
        if dict.is_null() {
            continue;
        }
        let layer = dict_i64(dict, k_layer).unwrap_or(-1);
        if layer != 0 {
            continue;
        }
        let id = dict_i64(dict, k_num).unwrap_or(0) as u64;
        let pid = dict_i64(dict, k_pid).unwrap_or(0) as u32;
        let owner = dict_string(dict, k_owner).unwrap_or_default();
        let title = dict_string(dict, k_name).unwrap_or_default();
        if owner.is_empty() && title.is_empty() {
            continue;
        }

        let (width, height) = unsafe {
            let bdict = CFDictionaryGetValue(dict, k_bounds);
            if bdict.is_null() {
                (0u32, 0u32)
            } else {
                (
                    dict_i64(bdict, k_w).unwrap_or(0).max(0) as u32,
                    dict_i64(bdict, k_h).unwrap_or(0).max(0) as u32,
                )
            }
        };
        if width < 64 || height < 64 {
            continue;
        }

        let display_title = if title.trim().is_empty() {
            owner.clone()
        } else {
            title
        };

        out.push(WindowInfo {
            id,
            title: display_title,
            process_name: owner,
            pid,
            width,
            height,
        });
    }

    unsafe {
        for key in [k_num, k_owner, k_name, k_pid, k_layer, k_bounds, k_w, k_h] {
            if !key.is_null() {
                CFRelease(key);
            }
        }
        CFRelease(arr);
    }

    Ok(out)
}

fn cf_str(s: &str) -> CFStringRef {
    unsafe {
        CFStringCreateWithBytes(
            ptr::null(),
            s.as_ptr(),
            s.len() as isize,
            K_CF_STRING_ENCODING_UTF8,
            false,
        )
    }
}

fn dict_i64(dict: CFDictionaryRef, key: CFStringRef) -> Option<i64> {
    if key.is_null() {
        return None;
    }
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() {
        return None;
    }
    let mut num: i64 = 0;
    let ok =
        unsafe { CFNumberGetValue(val, K_CF_NUMBER_SINT64_TYPE, (&mut num as *mut i64).cast()) };
    ok.then_some(num)
}

fn dict_string(dict: CFDictionaryRef, key: CFStringRef) -> Option<String> {
    if key.is_null() {
        return None;
    }
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    if val.is_null() {
        return None;
    }
    let len = unsafe { CFStringGetLength(val) };
    if len <= 0 {
        return None;
    }
    let cap = (len as usize) * 4 + 1;
    let mut buf = vec![0i8; cap];
    let ok = unsafe {
        CFStringGetCString(
            val,
            buf.as_mut_ptr(),
            cap as isize,
            K_CF_STRING_ENCODING_UTF8,
        )
    };
    if !ok {
        return None;
    }
    let bytes: Vec<u8> = buf
        .into_iter()
        .take_while(|&b| b != 0)
        .map(|b| b as u8)
        .collect();
    String::from_utf8(bytes).ok()
}
