use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr;
use std::sync::{mpsc, OnceLock};
use std::thread::{self, JoinHandle};

use parking_lot::Mutex;
use tracing::{info, warn};

use crate::{HotkeyAction, HotkeyError, HotkeyResult, KeyCombo, Modifiers, PlannedRegistration};

type OSStatus = i32;
type EventTargetRef = *mut c_void;
type EventHandlerCallRef = *mut c_void;
type EventRef = *mut c_void;
type EventHandlerRef = *mut c_void;
type EventHotKeyRef = *mut c_void;

const K_EVENT_CLASS_KEYBOARD: u32 = u32::from_be_bytes(*b"keyb");
const K_EVENT_HOT_KEY_PRESSED: u32 = 5;
const K_EVENT_PARAM_DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");
const TYPE_EVENT_HOT_KEY_ID: u32 = u32::from_be_bytes(*b"hkid");
const QLEN_HOTKEY_SIGNATURE: u32 = u32::from_be_bytes(*b"QLEN");

// Carbon modifier masks
const CMD_KEY: u32 = 1 << 8;
const SHIFT_KEY: u32 = 1 << 9;
const OPTION_KEY: u32 = 1 << 11;
const CONTROL_KEY: u32 = 1 << 12;

#[repr(C)]
#[derive(Clone, Copy)]
struct EventTypeSpec {
    event_class: u32,
    event_kind: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct EventHotKeyID {
    signature: u32,
    id: u32,
}

type EventHandlerUPP = extern "C" fn(
    in_handler_call_ref: EventHandlerCallRef,
    in_event: EventRef,
    in_user_data: *mut c_void,
) -> OSStatus;

#[link(name = "Carbon", kind = "framework")]
extern "C" {
    fn GetApplicationEventTarget() -> EventTargetRef;
    fn InstallEventHandler(
        in_target: EventTargetRef,
        in_handler: EventHandlerUPP,
        in_num_types: u32,
        in_list: *const EventTypeSpec,
        in_user_data: *mut c_void,
        out_ref: *mut EventHandlerRef,
    ) -> OSStatus;
    fn RemoveEventHandler(in_handler_ref: EventHandlerRef) -> OSStatus;
    fn RegisterEventHotKey(
        in_hot_key_code: u32,
        in_hot_key_modifiers: u32,
        in_hot_key_id: EventHotKeyID,
        in_target: EventTargetRef,
        in_options: u32,
        out_ref: *mut EventHotKeyRef,
    ) -> OSStatus;
    fn UnregisterEventHotKey(in_hot_key: EventHotKeyRef) -> OSStatus;
    fn GetEventParameter(
        in_event: EventRef,
        in_name: u32,
        in_desired_type: u32,
        out_actual_type: *mut u32,
        in_buffer_size: u32,
        out_actual_size: *mut u32,
        out_data: *mut c_void,
    ) -> OSStatus;
}

struct CarbonState {
    id_to_action: HashMap<u32, HotkeyAction>,
    tx: Option<mpsc::SyncSender<HotkeyAction>>,
}

static CARBON_STATE: OnceLock<Mutex<CarbonState>> = OnceLock::new();

fn carbon_state() -> &'static Mutex<CarbonState> {
    CARBON_STATE.get_or_init(|| {
        Mutex::new(CarbonState {
            id_to_action: HashMap::new(),
            tx: None,
        })
    })
}

extern "C" fn on_carbon_hotkey(
    _call_ref: EventHandlerCallRef,
    event: EventRef,
    _user_data: *mut c_void,
) -> OSStatus {
    let mut hk_id = EventHotKeyID {
        signature: 0,
        id: 0,
    };
    let st = unsafe {
        GetEventParameter(
            event,
            K_EVENT_PARAM_DIRECT_OBJECT,
            TYPE_EVENT_HOT_KEY_ID,
            ptr::null_mut(),
            std::mem::size_of::<EventHotKeyID>() as u32,
            ptr::null_mut(),
            (&mut hk_id as *mut EventHotKeyID).cast(),
        )
    };
    if st == 0 && hk_id.signature == QLEN_HOTKEY_SIGNATURE {
        if let Some(guard) = carbon_state().try_lock() {
            if let (Some(&action), Some(tx)) = (guard.id_to_action.get(&hk_id.id), &guard.tx) {
                let _ = tx.try_send(action);
            }
        }
    }
    0
}

/// Real macOS global hotkey service using Carbon `RegisterEventHotKey` (requires ZERO Accessibility
/// permissions on macOS and dispatches asynchronously off the event handler thread).
pub struct MacHotkeyService {
    handler_ref: EventHandlerRef,
    registered_refs: Vec<EventHotKeyRef>,
    dispatcher: Option<JoinHandle<()>>,
}

// SAFETY: Carbon hotkey handles are unregistered strictly during `stop()` / `Drop`.
unsafe impl Send for MacHotkeyService {}

impl MacHotkeyService {
    pub fn start(
        plan: Vec<PlannedRegistration>,
        callback: impl Fn(HotkeyAction) + Send + Sync + 'static,
    ) -> HotkeyResult<Self> {
        let (tx, rx) = mpsc::sync_channel::<HotkeyAction>(32);
        let dispatcher = thread::Builder::new()
            .name("qlen-mac-hotkey-dispatch".into())
            .spawn(move || {
                while let Ok(action) = rx.recv() {
                    callback(action);
                }
            })
            .map_err(|_| HotkeyError::Conflict)?;

        let event_type = EventTypeSpec {
            event_class: K_EVENT_CLASS_KEYBOARD,
            event_kind: K_EVENT_HOT_KEY_PRESSED,
        };
        let target = unsafe { GetApplicationEventTarget() };
        let mut handler_ref: EventHandlerRef = ptr::null_mut();
        let install_st = unsafe {
            InstallEventHandler(
                target,
                on_carbon_hotkey,
                1,
                &event_type,
                ptr::null_mut(),
                &mut handler_ref,
            )
        };
        if install_st != 0 {
            return Err(HotkeyError::Conflict);
        }

        let mut id_map = HashMap::new();
        let mut refs = Vec::new();
        let mut next_id = 1u32;

        for reg in &plan {
            let Some(vk) = key_name_to_mac_keycode(&reg.combo.key) else {
                warn!(key = %reg.combo.key, "Unsupported macOS Carbon virtual keycode");
                continue;
            };
            let mods = modifiers_to_carbon(&reg.combo.modifiers);
            let id = next_id;
            next_id += 1;
            let mut hk_ref: EventHotKeyRef = ptr::null_mut();
            let st = unsafe {
                RegisterEventHotKey(
                    vk,
                    mods,
                    EventHotKeyID {
                        signature: QLEN_HOTKEY_SIGNATURE,
                        id,
                    },
                    target,
                    0,
                    &mut hk_ref,
                )
            };
            if st == 0 && !hk_ref.is_null() {
                id_map.insert(id, reg.action);
                refs.push(hk_ref);
                info!(
                    action = ?reg.action,
                    combo = %format_combo(&reg.combo),
                    primary = reg.is_primary,
                    "Registered macOS Carbon global hotkey"
                );
            } else {
                warn!(
                    action = ?reg.action,
                    combo = %format_combo(&reg.combo),
                    status = st,
                    "Carbon RegisterEventHotKey conflicted"
                );
            }
        }

        {
            let mut st = carbon_state().lock();
            st.id_to_action = id_map;
            st.tx = Some(tx);
        }

        Ok(Self {
            handler_ref,
            registered_refs: refs,
            dispatcher: Some(dispatcher),
        })
    }

    pub fn stop(&mut self) {
        for hk in self.registered_refs.drain(..) {
            if !hk.is_null() {
                unsafe {
                    let _ = UnregisterEventHotKey(hk);
                }
            }
        }
        if !self.handler_ref.is_null() {
            unsafe {
                let _ = RemoveEventHandler(self.handler_ref);
            }
            self.handler_ref = ptr::null_mut();
        }
        {
            let mut st = carbon_state().lock();
            st.id_to_action.clear();
            st.tx = None;
        }
        if let Some(d) = self.dispatcher.take() {
            let _ = d.join();
        }
    }
}

impl Drop for MacHotkeyService {
    fn drop(&mut self) {
        self.stop();
    }
}

fn modifiers_to_carbon(m: &Modifiers) -> u32 {
    let mut out = 0u32;
    if m.alt {
        out |= OPTION_KEY;
    }
    if m.ctrl {
        out |= CONTROL_KEY;
    }
    if m.shift {
        out |= SHIFT_KEY;
    }
    if m.meta {
        out |= CMD_KEY;
    }
    out
}

/// Maps human-readable key names to macOS Carbon ANSI virtual keycodes (`Events.h`).
pub fn key_name_to_mac_keycode(name: &str) -> Option<u32> {
    match name.trim().to_ascii_uppercase().as_str() {
        "A" => Some(0x00),
        "S" => Some(0x01),
        "D" => Some(0x02),
        "F" => Some(0x03),
        "H" => Some(0x04),
        "G" => Some(0x05),
        "Z" => Some(0x06),
        "X" => Some(0x07),
        "C" => Some(0x08),
        "V" => Some(0x09),
        "B" => Some(0x0B),
        "Q" => Some(0x0C),
        "W" => Some(0x0D),
        "E" => Some(0x0E),
        "R" => Some(0x0F),
        "Y" => Some(0x10),
        "T" => Some(0x11),
        "1" => Some(0x12),
        "2" => Some(0x13),
        "3" => Some(0x14),
        "4" => Some(0x15),
        "6" => Some(0x16),
        "5" => Some(0x17),
        "9" => Some(0x19),
        "7" => Some(0x1A),
        "8" => Some(0x1C),
        "0" => Some(0x1D),
        "O" => Some(0x1F),
        "U" => Some(0x20),
        "I" => Some(0x22),
        "P" => Some(0x23),
        "RETURN" | "ENTER" => Some(0x24),
        "L" => Some(0x25),
        "J" => Some(0x26),
        "K" => Some(0x28),
        "N" => Some(0x2D),
        "M" => Some(0x2E),
        "TAB" => Some(0x30),
        "SPACE" => Some(0x31),
        "DELETE" | "DEL" => Some(0x33),
        "ESC" | "ESCAPE" => Some(0x35),
        "F1" => Some(0x7A),
        "F2" => Some(0x78),
        "F3" => Some(0x63),
        "F4" => Some(0x76),
        "F5" => Some(0x60),
        "F6" => Some(0x61),
        "F7" => Some(0x62),
        "F8" => Some(0x64),
        "F9" => Some(0x65),
        "F10" => Some(0x6D),
        "F11" => Some(0x67),
        "F12" => Some(0x6F),
        "F13" => Some(0x69),
        "F14" => Some(0x6B),
        "F15" => Some(0x71),
        "F16" => Some(0x6A),
        "F17" => Some(0x40),
        "F18" => Some(0x4F),
        "F19" => Some(0x50),
        "F20" => Some(0x5A),
        "HOME" => Some(0x73),
        "END" => Some(0x77),
        _ => None,
    }
}

fn format_combo(c: &KeyCombo) -> String {
    let mut parts = Vec::new();
    if c.modifiers.ctrl {
        parts.push("Ctrl");
    }
    if c.modifiers.alt {
        parts.push("Option");
    }
    if c.modifiers.shift {
        parts.push("Shift");
    }
    if c.modifiers.meta {
        parts.push("Cmd");
    }
    parts.push(&c.key);
    parts.join("+")
}
