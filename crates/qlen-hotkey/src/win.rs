use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};

use parking_lot::Mutex;
use tracing::{info, warn};
use windows::Win32::Foundation::{LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PeekMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx, HHOOK, KBDLLHOOKSTRUCT, MSG,
    PM_NOREMOVE, WH_KEYBOARD_LL, WM_HOTKEY, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN,
    WM_SYSKEYUP,
};

use crate::{HotkeyAction, HotkeyResult, KeyCombo, Modifiers, PlannedRegistration};

struct FallbackEntry {
    vk: u32,
    modifiers: Modifiers,
    action: HotkeyAction,
}

struct LlHookState {
    entries: Vec<FallbackEntry>,
    tx: mpsc::SyncSender<HotkeyAction>,
    held_vks: HashSet<u32>,
}

static LL_HOOK_STATE: OnceLock<Mutex<Option<LlHookState>>> = OnceLock::new();

fn ll_state() -> &'static Mutex<Option<LlHookState>> {
    LL_HOOK_STATE.get_or_init(|| Mutex::new(None))
}

/// Windows global hotkey service implementing ZergVOD Lesson #18:
/// - Registers all primary hotkeys first, then non-colliding `+Shift`/`+Ctrl` combat variants.
/// - If another app (such as NVIDIA ShadowPlay on `Alt+F10`) owns a hotkey (`err 1409`), installs
///   a read-only pass-through `WH_KEYBOARD_LL` observer that NEVER blocks keys and dispatches
///   actions asynchronously over a bounded channel so `ll_keyboard_proc` stays sub-microsecond.
pub struct WinHotkeyService {
    thread_id: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
    conflicts: Vec<HotkeyAction>,
}

impl WinHotkeyService {
    pub fn start(
        plan: Vec<PlannedRegistration>,
        callback: impl Fn(HotkeyAction) + Send + Sync + 'static,
    ) -> HotkeyResult<Self> {
        let thread_id = Arc::new(AtomicU32::new(0));
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (action_tx, action_rx) = mpsc::sync_channel::<HotkeyAction>(32);
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Vec<HotkeyAction>>(1);

        // Ends by itself when the hotkey thread is gone. Not joined, because an action such as
        // finishing a recording may still run while new hotkeys are being set up.
        thread::Builder::new()
            .name("qlen-hotkey-dispatch".into())
            .spawn(move || {
                while let Ok(action) = action_rx.recv() {
                    callback(action);
                }
            })
            .map_err(|_| crate::HotkeyError::Conflict)?;

        let tid_clone = Arc::clone(&thread_id);
        let stop_clone = Arc::clone(&stop_flag);

        let worker = thread::Builder::new()
            .name("qlen-hotkeys".into())
            .spawn(move || {
                hotkey_thread_main(plan, action_tx, tid_clone, stop_clone, ready_tx);
            })
            .map_err(|_| crate::HotkeyError::Conflict)?;

        // Wait until the message queue and thread_id exist so immediate `stop()` never deadlocks.
        let conflicts = ready_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap_or_default();

        Ok(Self {
            thread_id,
            stop_flag,
            worker: Some(worker),
            conflicts,
        })
    }

    /// Actions whose main hotkey another app already uses. Both apps then react to it.
    pub fn conflicts(&self) -> &[HotkeyAction] {
        &self.conflicts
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
    action_tx: mpsc::SyncSender<HotkeyAction>,
    thread_id: Arc<AtomicU32>,
    stop_flag: Arc<AtomicBool>,
    ready_tx: mpsc::SyncSender<Vec<HotkeyAction>>,
) {
    let tid = unsafe { GetCurrentThreadId() };
    thread_id.store(tid, Ordering::SeqCst);

    // Ensure the thread message queue is created before signalling ready.
    let mut init_msg = MSG::default();
    unsafe {
        let _ = PeekMessageW(&mut init_msg, None, 0, 0, PM_NOREMOVE);
    }

    let mut id_to_action: HashMap<i32, HotkeyAction> = HashMap::new();
    let mut fallback_entries: Vec<FallbackEntry> = Vec::new();
    let mut conflicts: Vec<HotkeyAction> = Vec::new();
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
                if reg.is_primary {
                    conflicts.push(reg.action);
                }
                fallback_entries.push(FallbackEntry {
                    vk,
                    modifiers: reg.combo.modifiers,
                    action: reg.action,
                });
            }
        }
    }

    let hook: Option<HHOOK> = if !fallback_entries.is_empty() {
        *ll_state().lock() = Some(LlHookState {
            entries: fallback_entries,
            tx: action_tx.clone(),
            held_vks: HashSet::new(),
        });
        match unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0) } {
            Ok(h) => {
                info!("Installed read-only pass-through WH_KEYBOARD_LL fallback observer");
                Some(h)
            }
            Err(err) => {
                warn!(error = %err, "Failed to install WH_KEYBOARD_LL fallback observer");
                *ll_state().lock() = None;
                None
            }
        }
    } else {
        None
    };

    let _ = ready_tx.send(conflicts);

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
                let _ = action_tx.try_send(action);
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
    // Dropping `action_tx` exits the dispatcher thread cleanly.
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code >= 0 {
        let msg_id = wparam.0 as u32;
        let kb = unsafe { &*(lparam.0 as *const KBDLLHOOKSTRUCT) };
        let vk = kb.vkCode;

        if msg_id == WM_KEYUP || msg_id == WM_SYSKEYUP {
            if let Some(mut guard) = ll_state().try_lock() {
                if let Some(st) = guard.as_mut() {
                    st.held_vks.remove(&vk);
                }
            }
        } else if msg_id == WM_KEYDOWN || msg_id == WM_SYSKEYDOWN {
            let alt_down = unsafe { (GetAsyncKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0 };
            let ctrl_down =
                unsafe { (GetAsyncKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0 };
            let shift_down =
                unsafe { (GetAsyncKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0 };
            let meta_down = unsafe {
                ((GetAsyncKeyState(i32::from(VK_LWIN.0)) as u16 & 0x8000) != 0)
                    || ((GetAsyncKeyState(i32::from(VK_RWIN.0)) as u16 & 0x8000) != 0)
            };

            if let Some(mut guard) = ll_state().try_lock() {
                if let Some(st) = guard.as_mut() {
                    // Debounce key repeats (matching MOD_NOREPEAT behavior).
                    if st.held_vks.insert(vk) {
                        if let Some(entry) = st.entries.iter().find(|e| {
                            e.vk == vk
                                && e.modifiers.alt == alt_down
                                && e.modifiers.ctrl == ctrl_down
                                && e.modifiers.shift == shift_down
                                && e.modifiers.meta == meta_down
                        }) {
                            let _ = st.tx.try_send(entry.action);
                        }
                    }
                }
            }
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
