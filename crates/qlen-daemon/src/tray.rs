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
        DestroyWindow, DispatchMessageW, GetCursorPos, GetMessageW, PostMessageW, PostQuitMessage,
        RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, TrackPopupMenu,
        TranslateMessage, HICON, MF_GRAYED, MF_SEPARATOR, MF_STRING, MSG, TPM_BOTTOMALIGN,
        TPM_LEFTALIGN, TPM_RIGHTBUTTON, WM_APP, WM_CLOSE, WM_COMMAND, WM_DESTROY, WM_LBUTTONDBLCLK,
        WM_NULL, WM_RBUTTONUP, WNDCLASSW,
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
        /// The icon that is shown, and the state it stands for.
        current_icon: Option<(isize, TrayVisualState)>,
        hotkeys: qlen_core::HotkeyConfig,
    }

    static TRAY_SHARED: OnceLock<Mutex<TrayShared>> = OnceLock::new();
    fn shared() -> &'static Mutex<TrayShared> {
        TRAY_SHARED.get_or_init(|| {
            Mutex::new(TrayShared {
                visual: TrayVisualState::Armed,
                status_label: "Qlen".to_string(),
                callback: None,
                current_icon: None,
                hotkeys: Default::default(),
            })
        })
    }

    /// Hotkeys shown next to the menu items.
    pub fn set_menu_hotkeys(hotkeys: qlen_core::HotkeyConfig) {
        shared().lock().hotkeys = hotkeys;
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
            if let Some((prev_icon, _)) = shared().lock().current_icon.take() {
                let _ = DestroyIcon(HICON(prev_icon as *mut core::ffi::c_void));
            }
            let _ = DestroyWindow(hwnd);
            *hwnd_slot.lock() = 0;
        }
    }

    fn update_shell_icon(hwnd: HWND, state: TrayVisualState, tooltip: &str, add: bool) {
        // While recording, only the time in the tooltip changes every second.
        let shown = shared().lock().current_icon.map(|(_, shown)| shown);
        let icon = if add || shown != Some(state) {
            create_tray_hicon(state)
        } else {
            None
        };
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
                let new = (ic.0 as usize as isize, state);
                if let Some((old, _)) = s.current_icon.replace(new) {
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
            // Run tray actions off the Win32 message loop so Save Replay / Stop Recording never
            // freeze the tray menu or Windows taskbar message pump.
            let _ = thread::Builder::new()
                .name("qlen-tray-action".into())
                .spawn(move || cb(action));
        }
    }

    fn show_context_menu(hwnd: HWND) {
        let (visual, status_label, hotkeys) = {
            let s = shared().lock();
            (s.visual, s.status_label.clone(), s.hotkeys.clone())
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
                &format!("Save Replay Clip\t{}", hotkeys.save_replay),
            );
            let rec_verb = if visual == TrayVisualState::Recording {
                "Stop"
            } else {
                "Start"
            };
            append_item(
                menu,
                MF_STRING,
                IDM_TOGGLE_RECORD,
                &format!("{rec_verb} Recording\t{}", hotkeys.toggle_record),
            );
            if visual == TrayVisualState::Recording {
                append_item(
                    menu,
                    MF_STRING,
                    IDM_DROP_BOOKMARK,
                    &format!("Drop Bookmark\t{}", hotkeys.add_bookmark),
                );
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

#[cfg(target_os = "macos")]
pub mod mac {
    use std::ffi::{c_char, CString};
    use std::sync::{Arc, OnceLock};

    use parking_lot::Mutex;

    use super::TrayAction;
    use crate::icons::{tray_png_bytes, TrayVisualState};

    type MacTrayCallback = extern "C" fn(action_id: u32);

    extern "C" {
        fn qlen_mac_ui_init(
            icon_png: *const u8,
            icon_len: usize,
            initial_status_utf8: *const c_char,
            initially_recording: bool,
            is_template_icon: bool,
            cb: MacTrayCallback,
        );
        fn qlen_mac_tray_update(
            icon_png: *const u8,
            icon_len: usize,
            status_utf8: *const c_char,
            is_recording: bool,
            is_template_icon: bool,
        );
        pub(crate) fn qlen_mac_run_event_loop();
        pub(crate) fn qlen_mac_stop_event_loop();
    }

    type TrayHandler = Arc<dyn Fn(TrayAction) + Send + Sync>;

    static MAC_TRAY_CB: OnceLock<Mutex<Option<TrayHandler>>> = OnceLock::new();

    fn mac_cb_slot() -> &'static Mutex<Option<TrayHandler>> {
        MAC_TRAY_CB.get_or_init(|| Mutex::new(None))
    }

    extern "C" fn on_mac_tray_action(action_id: u32) {
        let action = match action_id {
            1 => TrayAction::SaveReplay,
            2 => TrayAction::ToggleRecord,
            3 => TrayAction::DropBookmark,
            4 => TrayAction::OpenLibrary,
            5 => TrayAction::OpenSettings,
            6 => TrayAction::Quit,
            _ => return,
        };
        let cb = mac_cb_slot().lock().clone();
        if let Some(cb) = cb {
            std::thread::spawn(move || cb(action));
        }
    }

    /// Native macOS `NSStatusItem` menu bar icon + `NSMenu` using Split Aperture Q icons.
    pub struct NativeTray;

    impl NativeTray {
        pub fn start(
            initial_state: TrayVisualState,
            initial_status: String,
            callback: impl Fn(TrayAction) + Send + Sync + 'static,
        ) -> Self {
            *mac_cb_slot().lock() = Some(Arc::new(callback));
            let png = tray_png_bytes(initial_state, false);
            let status_c = CString::new(initial_status)
                .unwrap_or_else(|_| CString::new("Qlen").unwrap_or_default());
            unsafe {
                qlen_mac_ui_init(
                    png.as_ptr(),
                    png.len(),
                    status_c.as_ptr(),
                    initial_state == TrayVisualState::Recording,
                    initial_state == TrayVisualState::Idle,
                    on_mac_tray_action,
                );
            }
            Self
        }

        pub fn set_state(&self, visual: TrayVisualState, status_label: String) {
            let png = tray_png_bytes(visual, false);
            let status_c = CString::new(status_label)
                .unwrap_or_else(|_| CString::new("Qlen").unwrap_or_default());
            unsafe {
                qlen_mac_tray_update(
                    png.as_ptr(),
                    png.len(),
                    status_c.as_ptr(),
                    visual == TrayVisualState::Recording,
                    visual == TrayVisualState::Idle,
                );
            }
        }

        pub fn run_event_loop() {
            unsafe { qlen_mac_run_event_loop() };
        }

        pub fn stop_event_loop() {
            unsafe { qlen_mac_stop_event_loop() };
        }
    }

    impl Drop for NativeTray {
        fn drop(&mut self) {
            *mac_cb_slot().lock() = None;
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::{self, JoinHandle};

    use parking_lot::{Condvar, Mutex};
    use tracing::{info, warn};
    use zbus::blocking::connection::Builder;
    use zbus::blocking::{Connection, Proxy};
    use zbus::interface;
    use zbus::object_server::SignalEmitter;
    use zbus::zvariant::{OwnedValue, Value};

    use super::TrayAction;
    use crate::icons::TrayVisualState;

    const MENU_STATUS: i32 = 1;
    const MENU_SEP_1: i32 = 2;
    const MENU_SAVE_REPLAY: i32 = 3;
    const MENU_TOGGLE_REC: i32 = 4;
    const MENU_BOOKMARK: i32 = 5;
    const MENU_SEP_2: i32 = 6;
    const MENU_OPEN_LIB: i32 = 7;
    const MENU_SETTINGS: i32 = 8;
    const MENU_SEP_3: i32 = 9;
    const MENU_QUIT: i32 = 10;

    type TrayCallback = Arc<dyn Fn(TrayAction) + Send + Sync>;
    type SniPixmap = (i32, i32, Vec<u8>);
    type SniToolTip = (String, Vec<SniPixmap>, String, String);

    struct LinuxTrayState {
        visual: TrayVisualState,
        status_label: String,
        revision: u32,
        dirty: bool,
        callback: TrayCallback,
    }

    struct QlenStatusNotifierItem {
        state: Arc<Mutex<LinuxTrayState>>,
    }

    #[interface(name = "org.kde.StatusNotifierItem")]
    impl QlenStatusNotifierItem {
        #[zbus(property)]
        fn category(&self) -> &'static str {
            "ApplicationStatus"
        }

        #[zbus(property)]
        fn id(&self) -> &'static str {
            "com.qubitman.Qlen"
        }

        #[zbus(property)]
        fn title(&self) -> &'static str {
            "Qlen"
        }

        #[zbus(property)]
        fn status(&self) -> &'static str {
            "Active"
        }

        #[zbus(property)]
        fn window_id(&self) -> i32 {
            0
        }

        #[zbus(property)]
        fn item_is_menu(&self) -> bool {
            false
        }

        #[zbus(property)]
        fn menu(&self) -> zbus::zvariant::ObjectPath<'static> {
            zbus::zvariant::ObjectPath::from_static_str_unchecked("/MenuBar")
        }

        #[zbus(property)]
        fn icon_name(&self) -> &'static str {
            ""
        }

        #[zbus(property)]
        fn icon_pixmap(&self) -> Vec<SniPixmap> {
            let visual = self.state.lock().visual;
            vec![(32, 32, render_icon_argb32(visual))]
        }

        #[zbus(property)]
        fn tool_tip(&self) -> SniToolTip {
            let st = self.state.lock();
            (
                String::new(),
                Vec::new(),
                "Qlen".to_string(),
                st.status_label.clone(),
            )
        }

        fn activate(&self, _x: i32, _y: i32) {
            let cb = Arc::clone(&self.state.lock().callback);
            thread::spawn(move || cb(TrayAction::OpenLibrary));
        }

        fn secondary_activate(&self, _x: i32, _y: i32) {
            let cb = Arc::clone(&self.state.lock().callback);
            thread::spawn(move || cb(TrayAction::SaveReplay));
        }

        #[zbus(signal)]
        async fn new_icon(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;

        #[zbus(signal)]
        async fn new_tool_tip(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
    }

    type DbusMenuItem = (i32, HashMap<String, OwnedValue>, Vec<OwnedValue>);

    struct QlenDbusMenu {
        state: Arc<Mutex<LinuxTrayState>>,
    }

    fn menu_props(pairs: &[(&str, Value<'_>)]) -> HashMap<String, OwnedValue> {
        let mut map = HashMap::new();
        for (k, v) in pairs {
            if let Ok(ov) = OwnedValue::try_from(v.try_clone().unwrap_or_else(|_| Value::from("")))
            {
                map.insert((*k).to_string(), ov);
            }
        }
        map
    }

    fn child_value(id: i32, props: HashMap<String, OwnedValue>) -> OwnedValue {
        let tup: DbusMenuItem = (id, props, Vec::new());
        OwnedValue::try_from(Value::from(tup)).unwrap_or_else(|_| OwnedValue::from(0i32))
    }

    #[interface(name = "com.canonical.dbusmenu")]
    impl QlenDbusMenu {
        #[zbus(property)]
        fn version(&self) -> u32 {
            3
        }

        #[zbus(property)]
        fn status(&self) -> &'static str {
            "normal"
        }

        fn get_layout(
            &self,
            _parent_id: i32,
            _recursion_depth: i32,
            _property_names: Vec<String>,
        ) -> (u32, DbusMenuItem) {
            let (rev, visual, status_label) = {
                let st = self.state.lock();
                (st.revision, st.visual, st.status_label.clone())
            };
            let is_rec = visual == TrayVisualState::Recording;
            let mut children = vec![
                child_value(
                    MENU_STATUS,
                    menu_props(&[
                        ("label", Value::from(status_label.as_str())),
                        ("enabled", Value::from(false)),
                    ]),
                ),
                child_value(
                    MENU_SEP_1,
                    menu_props(&[("type", Value::from("separator"))]),
                ),
                child_value(
                    MENU_SAVE_REPLAY,
                    menu_props(&[("label", Value::from("Save Replay Clip"))]),
                ),
                child_value(
                    MENU_TOGGLE_REC,
                    menu_props(&[(
                        "label",
                        Value::from(if is_rec {
                            "Stop Recording"
                        } else {
                            "Start Recording"
                        }),
                    )]),
                ),
            ];
            if is_rec {
                children.push(child_value(
                    MENU_BOOKMARK,
                    menu_props(&[("label", Value::from("Drop Bookmark"))]),
                ));
            }
            children.extend([
                child_value(
                    MENU_SEP_2,
                    menu_props(&[("type", Value::from("separator"))]),
                ),
                child_value(
                    MENU_OPEN_LIB,
                    menu_props(&[("label", Value::from("Open Library"))]),
                ),
                child_value(
                    MENU_SETTINGS,
                    menu_props(&[("label", Value::from("Settings"))]),
                ),
                child_value(
                    MENU_SEP_3,
                    menu_props(&[("type", Value::from("separator"))]),
                ),
                child_value(
                    MENU_QUIT,
                    menu_props(&[("label", Value::from("Quit Qlen"))]),
                ),
            ]);

            let root: DbusMenuItem = (
                0,
                menu_props(&[("children-display", Value::from("submenu"))]),
                children,
            );
            (rev, root)
        }

        fn event(&self, id: i32, event_id: &str, _data: OwnedValue, _timestamp: u32) {
            if event_id != "clicked" {
                return;
            }
            let action = match id {
                MENU_SAVE_REPLAY => Some(TrayAction::SaveReplay),
                MENU_TOGGLE_REC => Some(TrayAction::ToggleRecord),
                MENU_BOOKMARK => Some(TrayAction::DropBookmark),
                MENU_OPEN_LIB => Some(TrayAction::OpenLibrary),
                MENU_SETTINGS => Some(TrayAction::OpenSettings),
                MENU_QUIT => Some(TrayAction::Quit),
                _ => None,
            };
            if let Some(a) = action {
                let cb = Arc::clone(&self.state.lock().callback);
                thread::spawn(move || cb(a));
            }
        }

        fn about_to_show(&self, _id: i32) -> bool {
            false
        }

        #[zbus(signal)]
        async fn layout_updated(
            emitter: &SignalEmitter<'_>,
            revision: u32,
            parent: i32,
        ) -> zbus::Result<()>;
    }

    /// Zero-GTK Linux system tray implemented directly over D-Bus (`org.kde.StatusNotifierItem`
    /// + `com.canonical.dbusmenu`) with Split Aperture Q Idle/Armed/Recording icons.
    pub struct NativeTray {
        state: Arc<Mutex<LinuxTrayState>>,
        notify: Arc<Condvar>,
        stop: Arc<AtomicBool>,
        worker: Option<JoinHandle<()>>,
    }

    impl NativeTray {
        pub fn start(
            initial_state: TrayVisualState,
            initial_status: String,
            callback: impl Fn(TrayAction) + Send + Sync + 'static,
        ) -> Self {
            let state = Arc::new(Mutex::new(LinuxTrayState {
                visual: initial_state,
                status_label: initial_status,
                revision: 1,
                dirty: false,
                callback: Arc::new(callback),
            }));
            let notify = Arc::new(Condvar::new());
            let stop = Arc::new(AtomicBool::new(false));
            let st_c = Arc::clone(&state);
            let notify_c = Arc::clone(&notify);
            let stop_c = Arc::clone(&stop);

            let worker = thread::Builder::new()
                .name("qlen-linux-sni-tray".into())
                .spawn(move || run_sni_tray(st_c, notify_c, stop_c))
                .ok();

            Self {
                state,
                notify,
                stop,
                worker,
            }
        }

        pub fn set_state(&self, visual: TrayVisualState, status_label: String) {
            let mut st = self.state.lock();
            st.visual = visual;
            st.status_label = status_label;
            st.revision = st.revision.wrapping_add(1);
            st.dirty = true;
            drop(st);
            self.notify.notify_all();
        }
    }

    impl Drop for NativeTray {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            self.notify.notify_all();
            if let Some(h) = self.worker.take() {
                let _ = h.join();
            }
        }
    }

    fn run_sni_tray(
        state: Arc<Mutex<LinuxTrayState>>,
        notify: Arc<Condvar>,
        stop: Arc<AtomicBool>,
    ) {
        let service_name = format!("org.kde.StatusNotifierItem-{}-1", std::process::id());
        let conn: Connection = match Builder::session()
            .and_then(|b| b.name(service_name.as_str()))
            .and_then(|b| {
                b.serve_at(
                    "/StatusNotifierItem",
                    QlenStatusNotifierItem {
                        state: Arc::clone(&state),
                    },
                )
            })
            .and_then(|b| {
                b.serve_at(
                    "/MenuBar",
                    QlenDbusMenu {
                        state: Arc::clone(&state),
                    },
                )
            })
            .and_then(|b| b.build())
        {
            Ok(c) => c,
            Err(err) => {
                warn!(error = %err, "Linux D-Bus StatusNotifierItem session unavailable");
                return;
            }
        };

        if let Ok(watcher) = Proxy::new(
            &conn,
            "org.kde.StatusNotifierWatcher",
            "/StatusNotifierWatcher",
            "org.kde.StatusNotifierWatcher",
        ) {
            let res: Result<(), _> =
                watcher.call("RegisterStatusNotifierItem", &(service_name.as_str(),));
            match res {
                Ok(()) => {
                    info!(service = %service_name, "Registered zero-GTK Linux StatusNotifierItem tray")
                }
                Err(err) => {
                    warn!(error = %err, "StatusNotifierWatcher registration returned error")
                }
            }
        }

        // Pure event-driven Condvar wait -> 0 wakeups/sec and 0.000% CPU while idle.
        loop {
            let rev_opt = {
                let mut st = state.lock();
                while !st.dirty && !stop.load(Ordering::Acquire) {
                    notify.wait(&mut st);
                }
                if stop.load(Ordering::Acquire) {
                    break;
                }
                st.dirty = false;
                Some(st.revision)
            };
            if let Some(rev) = rev_opt {
                if let Ok(iface) = conn
                    .object_server()
                    .interface::<_, QlenStatusNotifierItem>("/StatusNotifierItem")
                {
                    let emitter = iface.signal_emitter();
                    let _ = zbus::block_on(QlenStatusNotifierItem::new_icon(emitter));
                    let _ = zbus::block_on(QlenStatusNotifierItem::new_tool_tip(emitter));
                }
                if let Ok(menu_iface) = conn
                    .object_server()
                    .interface::<_, QlenDbusMenu>("/MenuBar")
                {
                    let emitter = menu_iface.signal_emitter();
                    let _ = zbus::block_on(QlenDbusMenu::layout_updated(emitter, rev, 0));
                }
            }
        }
    }

    /// Renders a 32x32 ARGB32 (big-endian per SNI spec) Split Aperture Q icon with semantic tail color.
    fn render_icon_argb32(state: TrayVisualState) -> Vec<u8> {
        let size = 32usize;
        let mut argb = vec![0u8; size * size * 4];
        let (tr, tg, tb) = match state {
            TrayVisualState::Idle => (0xA1u8, 0xA1u8, 0xAAu8),
            TrayVisualState::Armed => (0xF5u8, 0x9Eu8, 0x0Bu8),
            TrayVisualState::Recording => (0xFFu8, 0x3Bu8, 0x30u8),
        };
        let cx = 15.5f32;
        let cy = 15.5f32;
        for y in 0..size {
            for x in 0..size {
                let dx = x as f32 - cx;
                let dy = y as f32 - cy;
                let dist = (dx * dx + dy * dy).sqrt();
                let off = (y * size + x) * 4;

                let on_ring = (7.2..=12.4).contains(&dist) && !(dx > 3.0 && dy > 3.0);
                let tail_proj = (dx + dy) * std::f32::consts::FRAC_1_SQRT_2;
                let tail_perp = (dx - dy).abs() * std::f32::consts::FRAC_1_SQRT_2;
                let on_tail = (4.8..=14.8).contains(&tail_proj) && tail_perp <= 2.4;

                if on_tail {
                    argb[off] = 0xFF;
                    argb[off + 1] = tr;
                    argb[off + 2] = tg;
                    argb[off + 3] = tb;
                } else if on_ring {
                    argb[off] = 0xFF;
                    argb[off + 1] = 0xF4;
                    argb[off + 2] = 0xF4;
                    argb[off + 3] = 0xF5;
                }
            }
        }
        argb
    }
}
