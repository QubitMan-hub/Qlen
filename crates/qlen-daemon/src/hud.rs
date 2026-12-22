//! Capture-excluded floating recording/replay HUD pill (DESIGN.md Section 4B + ZergVOD Lesson #6).
//!
//! Renders a minimal 28px obsidian pill (`#171A21`) with a 1px rim border, tabular monospace timer,
//! and semantic status dot (`#FF3B30` recording, `#F59E0B` replay armed, `#22C55E` saved toast),
//! excluded from screen capture via `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`.

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HudMode {
    Hidden,
    #[allow(dead_code)]
    Armed,
    Recording {
        elapsed_secs: u64,
    },
    SavedToast {
        message: String,
    },
}

#[cfg(target_os = "windows")]
pub mod win {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{mpsc, Arc, OnceLock};
    use std::thread::{self, JoinHandle};

    use parking_lot::Mutex;
    use tracing::warn;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM};
    use windows::Win32::Graphics::Dwm::{
        DwmSetWindowAttribute, DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND,
    };
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CreateFontW, CreatePen, CreateSolidBrush, DeleteObject, DrawTextW, Ellipse,
        EndPaint, FillRect, GetDC, GetTextExtentPoint32W, InvalidateRect, ReleaseDC, RoundRect,
        SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS,
        DEFAULT_CHARSET, DEFAULT_PITCH, DT_END_ELLIPSIS, DT_LEFT, DT_NOPREFIX, DT_SINGLELINE,
        DT_VCENTER, FF_DONTCARE, FW_SEMIBOLD, HFONT, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID,
        TRANSPARENT,
    };
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        GetSystemMetrics, KillTimer, PostMessageW, PostQuitMessage, RegisterClassW,
        SetLayeredWindowAttributes, SetTimer, SetWindowDisplayAffinity, SetWindowPos, ShowWindow,
        TranslateMessage, HWND_TOPMOST, LWA_ALPHA, MSG, SM_CXSCREEN, SWP_NOACTIVATE, SW_HIDE,
        SW_SHOWNOACTIVATE, WDA_EXCLUDEFROMCAPTURE, WM_APP, WM_CLOSE, WM_DESTROY, WM_PAINT,
        WM_TIMER, WNDCLASSW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST,
        WS_EX_TRANSPARENT, WS_POPUP,
    };

    use super::HudMode;

    const WM_HUD_UPDATE: u32 = WM_APP + 10;
    const TIMER_TOAST_DISMISS: usize = 1;

    // DESIGN.md colors in Win32 COLORREF (0x00BBGGRR)
    const BG_ELEVATED: COLORREF = COLORREF(0x0021_1A17); // #171A21
    const BORDER_RIM: COLORREF = COLORREF(0x003D_332F); // subtle hairline rim
    const TEXT_SNOW: COLORREF = COLORREF(0x00F5_F4F4); // #F4F4F5
    const ACCENT_RED: COLORREF = COLORREF(0x0030_3BFF); // #FF3B30
    const ARMED_AMBER: COLORREF = COLORREF(0x000B_9EF5); // #F59E0B
    const SAVED_GREEN: COLORREF = COLORREF(0x005E_C522); // #22C55E

    /// The size on a 100% display. Wider when a message needs more room.
    const PILL_WIDTH: i32 = 136;
    const PILL_HEIGHT: i32 = 28;
    const MAX_PILL_WIDTH: i32 = 560;
    const EDGE_GAP: i32 = 18;
    const TEXT_LEFT: i32 = 24;
    const TEXT_RIGHT_PAD: i32 = 12;

    /// Design pixels to screen pixels at the display's scale.
    fn px(design: i32, dpi: u32) -> i32 {
        design * dpi as i32 / 96
    }

    pub(super) fn pill_width(text_width: i32, dpi: u32) -> i32 {
        (px(TEXT_LEFT + TEXT_RIGHT_PAD, dpi) + text_width)
            .clamp(px(PILL_WIDTH, dpi), px(MAX_PILL_WIDTH, dpi))
    }

    fn pill_font(dpi: u32) -> HFONT {
        let font_face: Vec<u16> = "Consolas\0".encode_utf16().collect();
        unsafe {
            CreateFontW(
                px(15, dpi),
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
            )
        }
    }

    fn dot_and_label(mode: HudMode) -> (COLORREF, String) {
        match mode {
            HudMode::Hidden => (ARMED_AMBER, String::new()),
            HudMode::Armed => (ARMED_AMBER, "ARMED".to_string()),
            HudMode::Recording { elapsed_secs } => {
                let m = elapsed_secs / 60;
                let s = elapsed_secs % 60;
                (ACCENT_RED, format!("REC  {m:02}:{s:02}"))
            }
            HudMode::SavedToast { message } => {
                let lower = message.to_ascii_lowercase();
                let dot = if lower.contains("fail") || lower.contains("error") {
                    ACCENT_RED
                } else if lower.starts_with("waiting") {
                    ARMED_AMBER
                } else {
                    SAVED_GREEN
                };
                (dot, message)
            }
        }
    }

    /// Sizes the pill for its text and puts it in the top right corner of the main display.
    fn place_pill(hwnd: HWND, label: &str) {
        unsafe {
            let dpi = GetDpiForWindow(hwnd).max(96);
            let mut size = SIZE::default();
            let hdc = GetDC(Some(hwnd));
            let font = pill_font(dpi);
            let old_font = SelectObject(hdc, font.into());
            let wide: Vec<u16> = label.encode_utf16().collect();
            let _ = GetTextExtentPoint32W(hdc, &wide, &mut size);
            SelectObject(hdc, old_font);
            let _ = DeleteObject(font.into());
            ReleaseDC(Some(hwnd), hdc);

            let width = pill_width(size.cx, dpi);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                (GetSystemMetrics(SM_CXSCREEN) - width - px(EDGE_GAP, dpi)).max(0),
                px(EDGE_GAP, dpi),
                width,
                px(PILL_HEIGHT, dpi),
                SWP_NOACTIVATE,
            );
        }
    }

    struct HudShared {
        current: HudMode,
        restore_after_toast: HudMode,
    }

    static HUD_STATE: OnceLock<Mutex<HudShared>> = OnceLock::new();
    fn hud_state() -> &'static Mutex<HudShared> {
        HUD_STATE.get_or_init(|| {
            Mutex::new(HudShared {
                current: HudMode::Hidden,
                restore_after_toast: HudMode::Hidden,
            })
        })
    }

    pub struct FloatingHud {
        hwnd: Arc<Mutex<isize>>,
        excluded: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl FloatingHud {
        pub fn start() -> Self {
            let hwnd = Arc::new(Mutex::new(0isize));
            let excluded = Arc::new(AtomicBool::new(false));
            let hwnd_c = Arc::clone(&hwnd);
            let exc_c = Arc::clone(&excluded);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);

            let worker = thread::Builder::new()
                .name("qlen-hud".into())
                .spawn(move || hud_thread_main(hwnd_c, exc_c, ready_tx))
                .ok();

            // Wait until HWND exists so an immediate `set_mode()` never drops due to hwnd == 0.
            let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(2));

            Self {
                hwnd,
                excluded,
                worker,
            }
        }

        pub fn set_mode(&self, mode: HudMode) {
            let should_post = {
                let mut st = hud_state().lock();
                if matches!(mode, HudMode::SavedToast { .. }) {
                    if !matches!(st.current, HudMode::SavedToast { .. }) {
                        st.restore_after_toast = st.current.clone();
                    }
                    st.current = mode;
                    true
                } else if matches!(st.current, HudMode::SavedToast { .. }) {
                    // Preserve an active 2s SavedToast instead of letting the 1s recording timer
                    // cancel it; when the toast expires it will restore directly to this mode.
                    st.restore_after_toast = mode;
                    false
                } else {
                    st.restore_after_toast = mode.clone();
                    st.current = mode;
                    true
                }
            };
            if !should_post {
                return;
            }
            let raw = *self.hwnd.lock();
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut core::ffi::c_void)),
                        WM_HUD_UPDATE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }

        pub fn is_excluded_from_capture(&self) -> bool {
            self.excluded.load(Ordering::SeqCst)
        }

        pub fn stop(&mut self) {
            let raw = *self.hwnd.lock();
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut core::ffi::c_void)),
                        WM_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
        }
    }

    impl Drop for FloatingHud {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn hud_thread_main(
        hwnd_slot: Arc<Mutex<isize>>,
        excluded: Arc<AtomicBool>,
        ready_tx: mpsc::SyncSender<()>,
    ) {
        unsafe {
            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class_name: Vec<u16> = "QlenFloatingHudPill\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(hud_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let Ok(hwnd) = CreateWindowExW(
                WS_EX_TOPMOST
                    | WS_EX_TOOLWINDOW
                    | WS_EX_NOACTIVATE
                    | WS_EX_LAYERED
                    | WS_EX_TRANSPARENT,
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_POPUP,
                0,
                0,
                PILL_WIDTH,
                PILL_HEIGHT,
                None,
                None,
                Some(hinst.into()),
                None,
            ) else {
                warn!("Failed to create capture-excluded floating HUD window");
                let _ = ready_tx.send(());
                return;
            };

            // Lesson #6: Exclude HUD pill from all screen captures immediately.
            if SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE).is_ok() {
                excluded.store(true, Ordering::SeqCst);
            } else {
                warn!("SetWindowDisplayAffinity(WDA_EXCLUDEFROMCAPTURE) failed for HUD");
            }

            // 92% opacity + Windows 11 rounded corners.
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 235, LWA_ALPHA);
            let pref = DWMWCP_ROUND;
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_WINDOW_CORNER_PREFERENCE,
                std::ptr::from_ref(&pref).cast(),
                std::mem::size_of_val(&pref) as u32,
            );

            *hwnd_slot.lock() = hwnd.0 as usize as isize;
            let _ = ready_tx.send(());
            let _ = PostMessageW(Some(hwnd), WM_HUD_UPDATE, WPARAM(0), LPARAM(0));

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let _ = DestroyWindow(hwnd);
            *hwnd_slot.lock() = 0;
        }
    }

    unsafe extern "system" fn hud_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_HUD_UPDATE => {
                let mode = hud_state().lock().current.clone();
                let (_, label) = dot_and_label(mode.clone());
                unsafe {
                    let _ = KillTimer(Some(hwnd), TIMER_TOAST_DISMISS);
                    if matches!(mode, HudMode::Hidden) {
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    } else {
                        if matches!(mode, HudMode::SavedToast { .. }) {
                            // Auto-dismiss SavedToast cleanly after 2 seconds, longer text later.
                            let ms = if label.len() > 20 { 5000 } else { 2000 };
                            let _ = SetTimer(Some(hwnd), TIMER_TOAST_DISMISS, ms, None);
                        }
                        place_pill(hwnd, &label);
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                        let _ = InvalidateRect(Some(hwnd), None, true);
                    }
                }
                LRESULT(0)
            }
            WM_TIMER => {
                if wparam.0 == TIMER_TOAST_DISMISS {
                    let restore = {
                        let mut st = hud_state().lock();
                        if matches!(st.current, HudMode::SavedToast { .. }) {
                            st.current = st.restore_after_toast.clone();
                        }
                        st.current.clone()
                    };
                    unsafe {
                        let _ = KillTimer(Some(hwnd), TIMER_TOAST_DISMISS);
                        if matches!(restore, HudMode::Hidden) {
                            let _ = ShowWindow(hwnd, SW_HIDE);
                        } else {
                            place_pill(hwnd, &dot_and_label(restore).1);
                            let _ = InvalidateRect(Some(hwnd), None, true);
                        }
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

                    let bg = CreateSolidBrush(BG_ELEVATED);
                    FillRect(hdc, &rc, bg);
                    let pen = CreatePen(PS_SOLID, 1, BORDER_RIM);
                    let old_pen = SelectObject(hdc, pen.into());
                    let old_brush = SelectObject(hdc, bg.into());
                    let corner = px(14, GetDpiForWindow(hwnd).max(96));
                    let _ = RoundRect(hdc, 0, 0, rc.right, rc.bottom, corner, corner);
                    SelectObject(hdc, old_pen);
                    SelectObject(hdc, old_brush);
                    let _ = DeleteObject(pen.into());
                    let _ = DeleteObject(bg.into());

                    let dpi = GetDpiForWindow(hwnd).max(96);
                    let (dot_color, label) = dot_and_label(hud_state().lock().current.clone());

                    let dot_brush = CreateSolidBrush(dot_color);
                    let dot_pen = CreatePen(PS_SOLID, 1, dot_color);
                    let op = SelectObject(hdc, dot_pen.into());
                    let ob = SelectObject(hdc, dot_brush.into());
                    let _ = Ellipse(hdc, px(10, dpi), px(10, dpi), px(18, dpi), px(18, dpi));
                    SelectObject(hdc, op);
                    SelectObject(hdc, ob);
                    let _ = DeleteObject(dot_pen.into());
                    let _ = DeleteObject(dot_brush.into());

                    let font = pill_font(dpi);
                    let old_font = SelectObject(hdc, font.into());
                    SetBkMode(hdc, TRANSPARENT);
                    SetTextColor(hdc, TEXT_SNOW);
                    let mut text_rc = RECT {
                        left: px(TEXT_LEFT, dpi),
                        top: 0,
                        right: rc.right - px(8, dpi),
                        bottom: rc.bottom,
                    };
                    let mut wide: Vec<u16> = label.encode_utf16().collect();
                    let text_len = wide.len();
                    if text_len > 0 {
                        // Append a trailing NUL sentinel and pass `&mut wide[..text_len]` so
                        // `lpchText` is never dangling (`0x2`) and safely NUL-terminated for
                        // `user32!DrawTextExWorker`.
                        wide.push(0);
                        let _ = DrawTextW(
                            hdc,
                            &mut wide[..text_len],
                            &mut text_rc,
                            DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_NOPREFIX | DT_END_ELLIPSIS,
                        );
                    }
                    SelectObject(hdc, old_font);
                    let _ = DeleteObject(font.into());

                    let _ = EndPaint(hwnd, &ps);
                }
                LRESULT(0)
            }
            WM_CLOSE => {
                unsafe {
                    let _ = DestroyWindow(hwnd);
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

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::win::pill_width;

    #[test]
    fn pill_grows_with_its_text_and_the_display_scale() {
        assert_eq!(pill_width(80, 96), 136, "the timer keeps its size");
        assert_eq!(pill_width(200, 96), 236);
        assert_eq!(pill_width(5_000, 96), 560);
        assert_eq!(pill_width(80, 192), 272);
    }
}

#[cfg(target_os = "macos")]
pub mod mac {
    use std::ffi::{c_char, CString};
    use std::ptr;

    use super::HudMode;

    extern "C" {
        fn qlen_mac_hud_update(mode: u32, elapsed_secs: u64, message_utf8: *const c_char);
        fn qlen_mac_hud_is_excluded() -> bool;
    }

    /// Capture-excluded macOS floating HUD pill (`NSWindow` with `NSWindowSharingNone`).
    pub struct FloatingHud;

    impl FloatingHud {
        pub fn start() -> Self {
            Self
        }

        pub fn set_mode(&self, mode: HudMode) {
            match mode {
                HudMode::Hidden => unsafe { qlen_mac_hud_update(0, 0, ptr::null()) },
                HudMode::Armed => unsafe { qlen_mac_hud_update(1, 0, ptr::null()) },
                HudMode::Recording { elapsed_secs } => unsafe {
                    qlen_mac_hud_update(2, elapsed_secs, ptr::null())
                },
                HudMode::SavedToast { message } => {
                    let c = CString::new(message).unwrap_or_default();
                    unsafe { qlen_mac_hud_update(3, 0, c.as_ptr()) };
                }
            }
        }

        pub fn is_excluded_from_capture(&self) -> bool {
            unsafe { qlen_mac_hud_is_excluded() }
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use std::collections::HashMap;
    use std::thread;

    use zbus::blocking::{Connection, Proxy};
    use zbus::zvariant::Value;

    use super::HudMode;

    /// Zero-GTK Linux HUD backend: delivers non-blocking transient toast notifications via
    /// `org.freedesktop.Notifications` (2s expiry) while keeping `qlen-daemon` GTK-free.
    pub struct FloatingHud;

    impl FloatingHud {
        pub fn start() -> Self {
            Self
        }

        pub fn set_mode(&self, mode: HudMode) {
            if let HudMode::SavedToast { message } = mode {
                thread::spawn(move || {
                    let Ok(conn) = Connection::session() else {
                        return;
                    };
                    let Ok(proxy) = Proxy::new(
                        &conn,
                        "org.freedesktop.Notifications",
                        "/org/freedesktop/Notifications",
                        "org.freedesktop.Notifications",
                    ) else {
                        return;
                    };
                    let mut hints: HashMap<&str, Value<'_>> = HashMap::new();
                    hints.insert("transient", Value::from(true));
                    let actions: Vec<&str> = Vec::new();
                    let _: Result<u32, _> = proxy.call(
                        "Notify",
                        &(
                            "Qlen",
                            0u32,
                            "com.qubitman.Qlen",
                            "Qlen",
                            message.as_str(),
                            actions,
                            hints,
                            2000i32,
                        ),
                    );
                });
            }
        }

        pub fn is_excluded_from_capture(&self) -> bool {
            true
        }
    }
}
