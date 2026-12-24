//! Native drag-to-select screen region overlay for CaptureTargetConfig::Region.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SelectedRegion {
    pub monitor_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// Converts a virtual-desktop screen rectangle `(left, top, right, bottom)` into monitor-relative
/// even-dimensioned coordinates clamped cleanly inside the monitor bounds.
#[allow(clippy::too_many_arguments)]
pub fn clamp_selection_to_monitor(
    sel_left: i32,
    sel_top: i32,
    sel_right: i32,
    sel_bottom: i32,
    mon_left: i32,
    mon_top: i32,
    mon_width: u32,
    mon_height: u32,
    monitor_id: String,
) -> Option<SelectedRegion> {
    let x1 = sel_left.min(sel_right);
    let y1 = sel_top.min(sel_bottom);
    let x2 = sel_left.max(sel_right);
    let y2 = sel_top.max(sel_bottom);

    let mon_right = mon_left.saturating_add(mon_width as i32);
    let mon_bottom = mon_top.saturating_add(mon_height as i32);

    let cx1 = x1.clamp(mon_left, mon_right);
    let cy1 = y1.clamp(mon_top, mon_bottom);
    let cx2 = x2.clamp(mon_left, mon_right);
    let cy2 = y2.clamp(mon_top, mon_bottom);

    let raw_w = (cx2 - cx1).max(0) as u32;
    let raw_h = (cy2 - cy1).max(0) as u32;
    if raw_w < 32 || raw_h < 32 {
        return None;
    }

    let even_w = (raw_w & !1).max(32).min(mon_width & !1);
    let even_h = (raw_h & !1).max(32).min(mon_height & !1);
    let rel_x = (cx1 - mon_left)
        .max(0)
        .min((mon_width.saturating_sub(even_w)) as i32);
    let rel_y = (cy1 - mon_top)
        .max(0)
        .min((mon_height.saturating_sub(even_h)) as i32);

    Some(SelectedRegion {
        monitor_id,
        x: rel_x,
        y: rel_y,
        width: even_w,
        height: even_h,
    })
}

/// Opens a native full-desktop translucent drag-to-select overlay and returns the selected
/// monitor-relative capture region, or `Ok(None)` if cancelled with Esc / right-click.
pub fn select_screen_region() -> Result<Option<SelectedRegion>, String> {
    #[cfg(target_os = "windows")]
    {
        win::select_screen_region_win()
    }
    #[cfg(not(target_os = "windows"))]
    {
        Err("Selecting an area only works on Windows.".to_string())
    }
}

#[cfg(target_os = "windows")]
mod win {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::OnceLock;

    use parking_lot::Mutex;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, EndPaint,
        FillRect, GetMonitorInfoW, GetStockObject, InvalidateRect, MonitorFromPoint, Rectangle,
        SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_NOPREFIX, DT_SINGLELINE, DT_VCENTER,
        FF_DONTCARE, FW_SEMIBOLD, MONITORINFOEXW, MONITOR_DEFAULTTONEAREST, NULL_BRUSH,
        OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForSystem;
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        RegisterHotKey, ReleaseCapture, SetCapture, MOD_NOREPEAT, VK_ESCAPE,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, LoadCursorW, PostQuitMessage, RegisterClassW, SetForegroundWindow,
        SetLayeredWindowAttributes, ShowWindow, TranslateMessage, IDC_CROSS, LWA_ALPHA, MSG,
        SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOW,
        WM_DESTROY, WM_HOTKEY, WM_KEYDOWN, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_PAINT,
        WM_RBUTTONDOWN, WNDCLASSW, WS_EX_COMPOSITED, WS_EX_LAYERED, WS_EX_TOOLWINDOW,
        WS_EX_TOPMOST, WS_POPUP,
    };

    use super::{clamp_selection_to_monitor, SelectedRegion};

    #[derive(Default)]
    struct DragState {
        origin_x: i32,
        origin_y: i32,
        dragging: bool,
        start_x: i32,
        start_y: i32,
        cur_x: i32,
        cur_y: i32,
        confirmed: Option<(i32, i32, i32, i32)>,
    }

    /// Smaller drags are treated as a slip of the hand.
    const MIN_DRAG: i32 = 32;
    const HOTKEY_ESC: i32 = 1;

    static PICKER_OPEN: AtomicBool = AtomicBool::new(false);
    struct PickerOpenGuard;
    impl Drop for PickerOpenGuard {
        fn drop(&mut self) {
            PICKER_OPEN.store(false, Ordering::Release);
        }
    }

    static DRAG_STATE: OnceLock<Mutex<DragState>> = OnceLock::new();
    fn drag_state() -> &'static Mutex<DragState> {
        DRAG_STATE.get_or_init(|| Mutex::new(DragState::default()))
    }

    pub fn select_screen_region_win() -> Result<Option<SelectedRegion>, String> {
        if PICKER_OPEN.swap(true, Ordering::AcqRel) {
            return Err("The region picker is already open.".to_string());
        }
        let _open = PickerOpenGuard;
        let vx = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
        let vy = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
        let vw = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) }.max(320);
        let vh = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) }.max(240);

        {
            let mut st = drag_state().lock();
            *st = DragState {
                origin_x: vx,
                origin_y: vy,
                ..Default::default()
            };
        }

        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class_name: Vec<u16> = "QlenRegionPickerOverlay\0".encode_utf16().collect();
            let cursor = LoadCursorW(None, IDC_CROSS).unwrap_or_default();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(picker_wnd_proc),
                hInstance: hinst.into(),
                hCursor: cursor,
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let hwnd = CreateWindowExW(
                WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_LAYERED | WS_EX_COMPOSITED,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_POPUP,
                vx,
                vy,
                vw,
                vh,
                None,
                None,
                Some(hinst.into()),
                None,
            )
            .map_err(|e| format!("failed to create region picker overlay: {e}"))?;

            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 148, LWA_ALPHA);
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            // Windows may refuse the keyboard focus to a background app, so Esc is also a hotkey.
            // It ends together with the window.
            let _ = RegisterHotKey(Some(hwnd), HOTKEY_ESC, MOD_NOREPEAT, u32::from(VK_ESCAPE.0));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }

        let confirmed = drag_state().lock().confirmed.take();
        let Some((x1, y1, x2, y2)) = confirmed else {
            return Ok(None);
        };

        let mid = POINT {
            x: (x1 + x2) / 2,
            y: (y1 + y2) / 2,
        };
        let hmon = unsafe { MonitorFromPoint(mid, MONITOR_DEFAULTTONEAREST) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { !GetMonitorInfoW(hmon, &mut mi.monitorInfo).as_bool() } {
            return Err("unable to query target monitor bounds".to_string());
        }
        let end = mi
            .szDevice
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(mi.szDevice.len());
        let mon_id = String::from_utf16_lossy(&mi.szDevice[..end]);
        let mr = mi.monitorInfo.rcMonitor;
        let mon_w = (mr.right - mr.left).max(64) as u32;
        let mon_h = (mr.bottom - mr.top).max(64) as u32;

        Ok(clamp_selection_to_monitor(
            x1, y1, x2, y2, mr.left, mr.top, mon_w, mon_h, mon_id,
        ))
    }

    fn loword_i32(lp: LPARAM) -> i32 {
        (lp.0 as u32 & 0xFFFF) as i16 as i32
    }

    fn hiword_i32(lp: LPARAM) -> i32 {
        ((lp.0 as u32 >> 16) & 0xFFFF) as i16 as i32
    }

    fn scaled(v: i32) -> i32 {
        v * unsafe { GetDpiForSystem() }.max(96) as i32 / 96
    }

    /// The selection with its frame and the size written above it.
    fn drawn_area(st: &DragState) -> RECT {
        let (left, top) = (st.start_x.min(st.cur_x), st.start_y.min(st.cur_y));
        let (right, bottom) = (st.start_x.max(st.cur_x), st.start_y.max(st.cur_y));
        RECT {
            left: left - 2,
            top: top - scaled(28),
            right: right.max(left + scaled(160)) + 2,
            bottom: bottom.max(top + scaled(32)) + 2,
        }
    }

    unsafe extern "system" fn picker_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_KEYDOWN | WM_HOTKEY => {
                if msg == WM_HOTKEY || wparam.0 == usize::from(VK_ESCAPE.0) {
                    drag_state().lock().confirmed = None;
                    unsafe {
                        let _ = DestroyWindow(hwnd);
                    }
                }
                LRESULT(0)
            }
            WM_RBUTTONDOWN => {
                drag_state().lock().confirmed = None;
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
                LRESULT(0)
            }
            WM_LBUTTONDOWN => {
                let x = loword_i32(lparam);
                let y = hiword_i32(lparam);
                {
                    let mut st = drag_state().lock();
                    st.dragging = true;
                    st.start_x = x;
                    st.start_y = y;
                    st.cur_x = x;
                    st.cur_y = y;
                }
                unsafe {
                    let _ = SetCapture(hwnd);
                    let _ = InvalidateRect(Some(hwnd), None, true);
                }
                LRESULT(0)
            }
            WM_MOUSEMOVE => {
                let changed = {
                    let mut st = drag_state().lock();
                    st.dragging.then(|| {
                        let before = drawn_area(&st);
                        st.cur_x = loword_i32(lparam);
                        st.cur_y = hiword_i32(lparam);
                        [before, drawn_area(&st)]
                    })
                };
                // Not the whole window: it covers every screen.
                for area in changed.iter().flatten() {
                    unsafe {
                        let _ = InvalidateRect(Some(hwnd), Some(area), false);
                    }
                }
                LRESULT(0)
            }
            WM_LBUTTONUP => {
                let end_x = loword_i32(lparam);
                let end_y = hiword_i32(lparam);
                let finish = {
                    let mut st = drag_state().lock();
                    if st.dragging {
                        st.dragging = false;
                        st.cur_x = end_x;
                        st.cur_y = end_y;
                        let big_enough = (end_x - st.start_x).abs() >= MIN_DRAG
                            && (end_y - st.start_y).abs() >= MIN_DRAG;
                        if big_enough {
                            let ox = st.origin_x;
                            let oy = st.origin_y;
                            st.confirmed =
                                Some((ox + st.start_x, oy + st.start_y, ox + end_x, oy + end_y));
                        }
                        big_enough
                    } else {
                        false
                    }
                };
                unsafe {
                    let _ = ReleaseCapture();
                    if finish {
                        let _ = DestroyWindow(hwnd);
                    } else {
                        // Stay open for another try.
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    }
                }
                LRESULT(0)
            }
            WM_PAINT => {
                unsafe {
                    let mut ps = PAINTSTRUCT::default();
                    let hdc = BeginPaint(hwnd, &mut ps);
                    let mut rc = RECT::default();
                    let _ = windows::Win32::UI::WindowsAndMessaging::GetClientRect(hwnd, &mut rc);

                    // Dark translucent obsidian scrim
                    let bg = CreateSolidBrush(COLORREF(0x0011_0E0D));
                    FillRect(hdc, &rc, bg);
                    let _ = DeleteObject(bg.into());

                    let (dragging, sx, sy, cx, cy) = {
                        let st = drag_state().lock();
                        (st.dragging, st.start_x, st.start_y, st.cur_x, st.cur_y)
                    };

                    let font_face: Vec<u16> = "Segoe UI\0".encode_utf16().collect();
                    let font = CreateFontW(
                        scaled(18),
                        0,
                        0,
                        0,
                        FW_SEMIBOLD.0 as i32,
                        0,
                        0,
                        0,
                        DEFAULT_CHARSET,
                        OUT_DEFAULT_PRECIS,
                        CLIP_DEFAULT_PRECIS,
                        CLEARTYPE_QUALITY,
                        (DEFAULT_PITCH.0 | FF_DONTCARE.0) as u32,
                        PCWSTR(font_face.as_ptr()),
                    );
                    let old_font = SelectObject(hdc, font.into());
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, COLORREF(0x00F5_F4F4));

                    let hint = "Drag to select capture region   |   Esc or Right-click to cancel";
                    let mut hint_w: Vec<u16> = hint.encode_utf16().collect();
                    let hint_len = hint_w.len();
                    hint_w.push(0);
                    let mut hint_rc = RECT {
                        left: 0,
                        top: scaled(28),
                        right: rc.right,
                        bottom: scaled(64),
                    };
                    let _ = DrawTextW(
                        hdc,
                        &mut hint_w[..hint_len],
                        &mut hint_rc,
                        DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                    );

                    if dragging {
                        let l = sx.min(cx);
                        let t = sy.min(cy);
                        let r = sx.max(cx);
                        let b = sy.max(cy);
                        let fill = CreateSolidBrush(COLORREF(0x0026_211E));
                        let sel_rc = RECT {
                            left: l,
                            top: t,
                            right: r,
                            bottom: b,
                        };
                        FillRect(hdc, &sel_rc, fill);
                        let _ = DeleteObject(fill.into());

                        let pen = CreatePen(PS_SOLID, 2, COLORREF(0x0030_3BFF)); // #FF3B30
                        let old_pen = SelectObject(hdc, pen.into());
                        let old_brush = SelectObject(hdc, GetStockObject(NULL_BRUSH));
                        let _ = Rectangle(hdc, l, t, r, b);
                        SelectObject(hdc, old_pen);
                        SelectObject(hdc, old_brush);
                        let _ = DeleteObject(pen.into());

                        let w = (r - l).max(0);
                        let h = (b - t).max(0);
                        let dims = format!("{w} x {h}");
                        let mut dims_w: Vec<u16> = dims.encode_utf16().collect();
                        let dims_len = dims_w.len();
                        dims_w.push(0);
                        let mut dims_rc = RECT {
                            left: l,
                            top: (t - scaled(28)).max(scaled(8)),
                            right: (l + scaled(160)).max(r),
                            bottom: (t - scaled(4)).max(scaled(32)),
                        };
                        let _ = DrawTextW(
                            hdc,
                            &mut dims_w[..dims_len],
                            &mut dims_rc,
                            DT_CENTER | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX,
                        );
                    }

                    SelectObject(hdc, old_font);
                    let _ = DeleteObject(font.into());
                    let _ = EndPaint(hwnd, &ps);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                unsafe {
                    PostQuitMessage(0);
                }
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamps_region_selection_to_monitor_even_bounds() {
        let sel = clamp_selection_to_monitor(
            1950,
            50,
            2601,
            551,
            1920,
            0,
            1920,
            1080,
            "\\\\.\\DISPLAY2".to_string(),
        )
        .expect("valid region");
        assert_eq!(sel.monitor_id, "\\\\.\\DISPLAY2");
        assert_eq!(sel.x, 30);
        assert_eq!(sel.y, 50);
        assert_eq!(sel.width, 650);
        assert_eq!(sel.height, 500);
        assert_eq!(sel.width % 2, 0);
        assert_eq!(sel.height % 2, 0);

        // Tiny accidental click (< 32px) is ignored cleanly.
        assert!(clamp_selection_to_monitor(10, 10, 20, 20, 0, 0, 1920, 1080, "m".into()).is_none());
    }
}
