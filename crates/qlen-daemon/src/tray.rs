//! Native OS system tray icon + menu matching DESIGN.md Section 4A (0.00% CPU idle).

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    SaveReplay,
    ToggleRecord,
    DropBookmark,
    OpenLibrary,
    OpenSettings,
    Quit,
}

#[cfg(target_os = "windows")]
pub mod win {
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::{mpsc, Arc, OnceLock};
    use std::thread::{self, JoinHandle};

    use parking_lot::Mutex;
    use tracing::warn;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Shell::{
        Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
        NOTIFYICONDATAW,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyIcon, DestroyMenu,
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, PostMessageW, RegisterClassW,
        RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu, TranslateMessage, HICON,
        MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN, TPM_LEFTALIGN, TPM_RIGHTBUTTON,
        WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK, WM_NULL, WM_QUIT, WM_RBUTTONUP,
        WNDCLASSW,
    };

    use super::TrayAction;
    use crate::icons::win::create_tray_hicon;
    use crate::icons::TrayVisualState;

    const WM_TRAY_EVENT: u32 = WM_APP + 1;
    const WM_TRAY_UPDATE_STATE: u32 = WM_APP + 2;
    static WM_TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

    const IDM_STATUS: usize = 1000;
    const IDM_SAVE_REPLAY: usize = 1001;
    const IDM_TOGGLE_RECORD: usize = 1002;
    const IDM_DROP_BOOKMARK: usize = 1003;
    const IDM_OPEN_LIBRARY: usize = 1004;
    const IDM_SETTINGS: usize = 1005;
    const IDM_QUIT: usize = 1006;

    type TrayCallback = Arc<dyn Fn(TrayAction) + Send + Sync>;

    struct TrayShared {
        visual: TrayVisualState,
        status_label: String,
        callback: Option<TrayCallback>,
        current_icon: Option<isize>,
    }

    static TRAY_SHARED: OnceLock<Mutex<TrayShared>> = OnceLock::new();
    fn shared() -> &'static Mutex<TrayShared> {
        TRAY_SHARED.get_or_init(|| {
            Mutex::new(TrayShared {
                visual: TrayVisualState::Armed,
                status_label: "Qlen  ·  Replay Armed (2m)".to_string(),
                callback: None,
                current_icon: None,
            })
        })
    }

    pub struct NativeTray {
        hwnd: Arc<Mutex<isize>>,
        stop_flag: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl NativeTray {
        pub fn start(
            initial_state: TrayVisualState,
            initial_status: String,
            callback: impl Fn(TrayAction) + Send + Sync + 'static,
        ) -> Self {
            {
                let mut s = shared().lock();
                s.visual = initial_state;
                s.status_label = initial_status;
                s.callback = Some(Arc::new(callback));
            }
            let hwnd = Arc::new(Mutex::new(0isize));
            let stop_flag = Arc::new(AtomicBool::new(false));
            let hwnd_c = Arc::clone(&hwnd);
            let stop_c = Arc::clone(&stop_flag);
            let (ready_tx, ready_rx) = mpsc::sync_channel::<()>(1);

            let worker = thread::Builder::new()
                .name("qlen-tray".into())
                .spawn(move || tray_thread_main(hwnd_c, stop_c, ready_tx))
                .ok();

            let _ = ready_rx.recv_timeout(std::time::Duration::from_secs(2));

            Self {
                hwnd,
                stop_flag,
                worker,
            }
        }

        pub fn set_state(&self, visual: TrayVisualState, status_label: String) {
            {
                let mut s = shared().lock();
                s.visual = visual;
                s.status_label = status_label;
            }
            let raw = *self.hwnd.lock();
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut core::ffi::c_void)),
                        WM_TRAY_UPDATE_STATE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        }

        pub fn stop(&mut self) {
            self.stop_flag.store(true, Ordering::SeqCst);
            let raw = *self.hwnd.lock();
            if raw != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw as *mut core::ffi::c_void)),
                        WM_QUIT,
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

    impl Drop for NativeTray {
        fn drop(&mut self) {
            self.stop();
        }
    }

    fn tray_thread_main(
        hwnd_slot: Arc<Mutex<isize>>,
        stop: Arc<AtomicBool>,
        ready_tx: mpsc::SyncSender<()>,
    ) {
        unsafe {
            let tb_msg_name: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
            let tb_msg = RegisterWindowMessageW(PCWSTR(tb_msg_name.as_ptr()));
            WM_TASKBAR_CREATED.store(tb_msg, Ordering::Release);

            let hinst = GetModuleHandleW(None).unwrap_or_default();
            let class_name: Vec<u16> = "QlenTrayMessageWindow\0".encode_utf16().collect();
            let wc = WNDCLASSW {
                lpfnWndProc: Some(tray_wnd_proc),
                hInstance: hinst.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            };
            let _ = RegisterClassW(&wc);

            let Ok(hwnd) = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                Default::default(),
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinst.into()),
                None,
            ) else {
                warn!("Failed to create native tray message window");
                let _ = ready_tx.send(());
                return;
            };

            *hwnd_slot.lock() = hwnd.0 as usize as isize;
            let (visual, tip) = {
                let s = shared().lock();
                (s.visual, s.status_label.clone())
            };
            update_shell_icon(hwnd, visual, &tip, true);
            let _ = ready_tx.send(());

            let mut msg = MSG::default();
            while !stop.load(Ordering::Relaxed) && GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: hwnd,
                uID: 1,
                ..Default::default()
            };
            let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            if let Some(prev_icon) = shared().lock().current_icon.take() {
                let _ = DestroyIcon(HICON(prev_icon as *mut core::ffi::c_void));
            }
            let _ = DestroyWindow(hwnd);
            *hwnd_slot.lock() = 0;
        }
    }

    fn update_shell_icon(hwnd: HWND, state: TrayVisualState, tooltip: &str, add: bool) {
        let icon = create_tray_hicon(state);
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE
                | NIF_TIP
                | if icon.is_some() {
                    NIF_ICON
                } else {
                    Default::default()
                },
            uCallbackMessage: WM_TRAY_EVENT,
            hIcon: icon.unwrap_or_default(),
            ..Default::default()
        };

        let wide: Vec<u16> = tooltip.encode_utf16().take(127).collect();
        nid.szTip[..wide.len()].copy_from_slice(&wide);

        unsafe {
            let _ = Shell_NotifyIconW(if add { NIM_ADD } else { NIM_MODIFY }, &nid);
            if let Some(ic) = icon {
                let mut s = shared().lock();
                if let Some(old) = s.current_icon.replace(ic.0 as usize as isize) {
                    let _ = DestroyIcon(HICON(old as *mut core::ffi::c_void));
                }
            }
        }
    }

    unsafe extern "system" fn tray_wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        match msg {
            WM_TRAY_UPDATE_STATE => {
                let (visual, tip) = {
                    let s = shared().lock();
                    (s.visual, s.status_label.clone())
                };
                update_shell_icon(hwnd, visual, &tip, false);
                LRESULT(0)
            }
            WM_TRAY_EVENT => {
                let ev = (lparam.0 & 0xFFFF) as u32;
                if ev == WM_RBUTTONUP {
                    show_context_menu(hwnd);
                } else if ev == WM_LBUTTONDBLCLK {
                    dispatch_action(TrayAction::OpenLibrary);
                }
                LRESULT(0)
            }
            WM_COMMAND => {
                let cmd = wparam.0 & 0xFFFF;
                let action = match cmd {
                    IDM_SAVE_REPLAY => Some(TrayAction::SaveReplay),
                    IDM_TOGGLE_RECORD => Some(TrayAction::ToggleRecord),
                    IDM_DROP_BOOKMARK => Some(TrayAction::DropBookmark),
                    IDM_OPEN_LIBRARY => Some(TrayAction::OpenLibrary),
                    IDM_SETTINGS => Some(TrayAction::OpenSettings),
                    IDM_QUIT => Some(TrayAction::Quit),
                    _ => None,
                };
                if let Some(a) = action {
                    dispatch_action(a);
                }
                LRESULT(0)
            }
            WM_DESTROY => LRESULT(0),
            other => {
                let tb = WM_TASKBAR_CREATED.load(Ordering::Acquire);
                if tb != 0 && other == tb {
                    let (visual, tip) = {
                        let s = shared().lock();
                        (s.visual, s.status_label.clone())
                    };
                    update_shell_icon(hwnd, visual, &tip, true);
                    return LRESULT(0);
                }
                unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
            }
        }
    }

    fn dispatch_action(action: TrayAction) {
        let cb = shared().lock().callback.clone();
        if let Some(cb) = cb {
            cb(action);
        }
    }

    fn show_context_menu(hwnd: HWND) {
        let (visual, status_label) = {
            let s = shared().lock();
            (s.visual, s.status_label.clone())
        };
        unsafe {
            let Ok(menu) = CreatePopupMenu() else {
                return;
            };
            append_item(menu, MF_STRING | MF_GRAYED, IDM_STATUS, &status_label);
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append_item(
                menu,
                MF_STRING,
                IDM_SAVE_REPLAY,
                "Save Replay Clip\tAlt+F10",
            );
            let rec_text = if visual == TrayVisualState::Recording {
                "Stop Recording\tAlt+F9"
            } else {
                "Start Recording\tAlt+F9"
            };
            append_item(menu, MF_STRING, IDM_TOGGLE_RECORD, rec_text);
            if visual == TrayVisualState::Recording {
                append_item(menu, MF_STRING, IDM_DROP_BOOKMARK, "Drop Bookmark\tAlt+M");
            }
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append_item(menu, MF_STRING, IDM_OPEN_LIBRARY, "Open Library");
            append_item(menu, MF_STRING, IDM_SETTINGS, "Settings");
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
            append_item(menu, MF_STRING, IDM_QUIT, "Quit Qlen");

            let mut pt = POINT::default();
            let _ = GetCursorPos(&mut pt);
            let _ = SetForegroundWindow(hwnd);
            let _ = TrackPopupMenu(
                menu,
                TPM_LEFTALIGN | TPM_BOTTOMALIGN | TPM_RIGHTBUTTON,
                pt.x,
                pt.y,
                Some(0),
                hwnd,
                None,
            );
            // Required by Win32 so clicking outside dismisses the context menu reliably.
            let _ = PostMessageW(Some(hwnd), WM_NULL, WPARAM(0), LPARAM(0));
            let _ = DestroyMenu(menu);
        }
    }

    fn append_item(
        menu: windows::Win32::UI::WindowsAndMessaging::HMENU,
        flags: windows::Win32::UI::WindowsAndMessaging::MENU_ITEM_FLAGS,
        id: usize,
        label: &str,
    ) {
        let wide: Vec<u16> = label.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr()));
        }
    }
}
