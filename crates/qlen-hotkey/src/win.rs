use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, OnceLock};
use std::thread::{self, JoinHandle};

use parking_lot::Mutex;
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_CONTROL, VK_MENU, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL, WM_HOTKEY,
    WM_KEYDOWN, WM_QUIT, WM_SYSKEYDOWN,
};

use crate::{HotkeyAction, HotkeyResult, KeyCombo, Modifiers, PlannedRegistration};

type Callback = Arc<dyn Fn(HotkeyAction) + Send + Sync>;

struct FallbackEntry {
    vk: u32,
    modifiers: Modifiers,
    action: HotkeyAction,
}

type LlHookSlot = (Vec<FallbackEntry>, Callback);

static LL_HOOK_STATE: OnceLock<Mutex<Option<LlHookSlot>>> = OnceLock::new();

fn ll_state() -> &'static Mutex<Option<LlHookSlot>> {
    LL_HOOK_STATE.get_or_init(|| Mutex::new(None))
}

/// Windows global hotkey service implementing ZergVOD Lesson #18:
/// - Registers all primary hotkeys first, then non-colliding `+Shift`/`+Ctrl` combat variants.
/// - If another app (such as NVIDIA ShadowPlay on `Alt+F10`) owns a hotkey (`err 1409`), installs
///   a read-only pass-through `WH_KEYBOARD_LL` observer that never blocks keys.
pub struct WinHotkeyService {
    thread_id: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl WinHotkeyService {
    pub fn start(
        plan: Vec<PlannedRegistration>,
        callback: impl Fn(HotkeyAction) + Send + Sync + 'static,
    ) -> HotkeyResult<Self> {
        let thread_id = Arc::new(AtomicU32::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let cb: Callback = Arc::new(callback);

        let tid_clone = Arc::clone(&thread_id);
        let stop_clone = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("qlen-hotkeys".into())
            .spawn(move || {
                hotkey_thread_main(plan, cb, tid_clone, stop_clone);
            })
            .map_err(|_| crate::HotkeyError::Conflict)?;

        Ok(Self {
            thread_id,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let tid = self.thread_id.load(Ordering::SeqCst);
        if tid != 0 {
            unsafe {
                let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
            }
        }
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WinHotkeyService {
    fn drop(&mut self) {
        self.stop();
    }
}

fn hotkey_thread_main(
    plan: Vec<PlannedRegistration>,
    callback: Callback,
    thread_id: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
) {
    let tid = unsafe { GetCurrentThreadId() };
    thread_id.store(tid, Ordering::SeqCst);

    let mut id_to_action: HashMap<i32, HotkeyAction> = HashMap::new();
    let mut fallback_entries: Vec<FallbackEntry> = Vec::new();
    let mut next_id: i32 = 1;

    for reg in &plan {
        let Some(vk) = key_name_to_vk(&reg.combo.key) else {
            warn!(key = %reg.combo.key, "Unsupported virtual key name in hotkey");
            continue;
        };
        let mods = modifiers_to_win(&reg.combo.modifiers) | MOD_NOREPEAT;
        let id = next_id;
        next_id += 1;

        let res = unsafe { RegisterHotKey(None, id, mods, vk) };
        match res {
            Ok(()) => {
                id_to_action.insert(id, reg.action);
                info!(
                    action = ?reg.action,
                    combo = %format_combo(&reg.combo),
                    primary = reg.is_primary,
                    "Registered Windows global hotkey"
                );
            }
            Err(err) => {
                warn!(
                    action = ?reg.action,
                    combo = %format_combo(&reg.combo),
                    error = %err,
                    "RegisterHotKey conflicted (e.g. ShadowPlay owns binding); enabling read-only LL observer"
                );
                fallback_entries.push(FallbackEntry {
                    vk,
                    modifiers: reg.combo.modifiers,
                    action: reg.action,
                });
            }
        }
    }

    let hook: Option<HHOOK> = if !fallback_entries.is_empty() {
        *ll_state().lock() = Some((fallback_entries, Arc::clone(&callback)));
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) } {
            Ok(h) => {
                info!("Installed read-only pass-through WH_KEYBOARD_LL fallback observer");
                Some(h)
            }
            Err(err) => {
                warn!(error = %err, "Failed to install WH_KEYBOARD_LL fallback observer");
                None
            }
        }
    } else {
        None
    };

    let mut msg = MSG::default();
    while !stop_flag.load(Ordering::Relaxed) {
        let ret = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if ret.0 <= 0 {
            break;
        }
        if msg.message == WM_HOTKEY {
            let id = msg.wParam.0 as i32;
            if let Some(&action) = id_to_action.get(&id) {
                info!(?action, "Global hotkey triggered");
                callback(action);
            }
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    if let Some(h) = hook {
        unsafe {
            let _ = UnhookWindowsHookEx(h);
        }
        *ll_state().lock() = None;
    }
    for id in id_to_action.keys() {
        unsafe {
            let _ = UnregisterHotKey(None, *id);
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 && (wparam.0 as u32 == WM_KEYDOWN || wparam.0 as u32 == WM_SYSKEYDOWN) {
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let vk = kb.vkCode;
        let alt_down = unsafe { (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0 };
        let ctrl_down = unsafe { (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0 };
        let shift_down = unsafe { (GetAsyncKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0 };

        let matched = {
            let guard = ll_state().lock();
            guard.as_ref().and_then(|(entries, cb)| {
                entries
                    .iter()
                    .find(|e| {
                        e.vk == vk
                            && (!e.modifiers.alt || alt_down)
                            && (!e.modifiers.ctrl || ctrl_down)
                            && (!e.modifiers.shift || shift_down)
                    })
                    .map(|e| (e.action, Arc::clone(cb)))
            })
        };

        if let Some((action, cb)) = matched {
            cb(action);
        }
    }

    // Strict pass-through: NEVER swallow or block any key event!
    unsafe { CallNextHookEx(None, code, wparam, lparam) }
}

fn modifiers_to_win(m: &Modifiers) -> HOT_KEY_MODIFIERS {
    let mut out = HOT_KEY_MODIFIERS(0);
    if m.alt {
        out |= MOD_ALT;
    }
    if m.ctrl {
        out |= MOD_CONTROL;
    }
    if m.shift {
        out |= MOD_SHIFT;
    }
    if m.meta {
        out |= MOD_WIN;
    }
    out
}

pub fn key_name_to_vk(name: &str) -> Option<u32> {
    let up = name.trim().to_ascii_uppercase();
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_alphanumeric() {
            return Some(u32::from(b));
        }
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0x70 + (n - 1)); // VK_F1..VK_F24
            }
        }
    }
    match up.as_str() {
        "SPACE" => Some(0x20),
        "ENTER" | "RETURN" => Some(0x0D),
        "ESC" | "ESCAPE" => Some(0x1B),
        "TAB" => Some(0x09),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "PAUSE" => Some(0x13),
        "PRINTSCREEN" | "PRTSC" => Some(0x2C),
        _ => None,
    }
}

fn format_combo(c: &KeyCombo) -> String {
    let mut parts = Vec::new();
    if c.modifiers.ctrl {
        parts.push("Ctrl");
    }
    if c.modifiers.alt {
        parts.push("Alt");
    }
    if c.modifiers.shift {
        parts.push("Shift");
    }
    if c.modifiers.meta {
        parts.push("Win");
    }
    parts.push(&c.key);
    parts.join("+")
}
