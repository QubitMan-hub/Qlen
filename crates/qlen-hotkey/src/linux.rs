use std::collections::HashMap;
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, OnceLock};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use tracing::{info, warn};
use x11rb::connection::Connection;
use x11rb::protocol::xproto::{ConnectionExt, GrabMode, Keycode, ModMask};
use x11rb::protocol::Event;
use zbus::blocking::{Connection as DbusConnection, Proxy};
use zbus::zvariant::{OwnedObjectPath, OwnedValue, Value};

use crate::{HotkeyAction, HotkeyError, HotkeyResult, KeyCombo, Modifiers, PlannedRegistration};

static PORTAL_HK_SEQ: AtomicU64 = AtomicU64::new(1);

/// Real Linux global hotkey service:
/// - On Wayland: registers via `org.freedesktop.portal.GlobalShortcuts` (`CreateSession` ->
///   `BindShortcuts` -> `Activated` signal listener).
/// - On X11 (or XWayland fallback if portal GlobalShortcuts is unavailable): uses pure-Rust
///   `x11rb` `grab_key` across CapsLock/NumLock masks + combat-modifier tolerance.
pub struct LinuxHotkeyService {
    stop_flag: Arc<AtomicBool>,
    /// Open while the desktop portal reports the hotkeys.
    portal: Arc<OnceLock<DbusConnection>>,
    worker: Option<JoinHandle<()>>,
}

impl LinuxHotkeyService {
    pub fn start(
        plan: Vec<PlannedRegistration>,
        callback: impl Fn(HotkeyAction) + Send + Sync + 'static,
    ) -> HotkeyResult<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let (tx, rx) = mpsc::sync_channel::<HotkeyAction>(32);

        thread::Builder::new()
            .name("qlen-linux-hotkey-dispatch".into())
            .spawn(move || {
                while let Ok(action) = rx.recv() {
                    callback(action);
                }
            })
            .map_err(|_| HotkeyError::Conflict)?;

        let stop_c = Arc::clone(&stop_flag);
        let portal = Arc::new(OnceLock::new());
        let portal_c = Arc::clone(&portal);
        let worker = thread::Builder::new()
            .name("qlen-linux-hotkeys".into())
            .spawn(move || {
                let is_wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
                if is_wayland {
                    if let Err(err) = run_portal_global_shortcuts(&plan, &tx, &stop_c, &portal_c) {
                        warn!(error = %err, "xdg-desktop-portal GlobalShortcuts unavailable; attempting X11 fallback");
                        if std::env::var_os("DISPLAY").is_some() {
                            run_x11_grab_keys(&plan, &tx, &stop_c);
                        }
                    }
                } else if std::env::var_os("DISPLAY").is_some() {
                    run_x11_grab_keys(&plan, &tx, &stop_c);
                }
            })
            .map_err(|_| HotkeyError::Conflict)?;

        Ok(Self {
            stop_flag,
            portal,
            worker: Some(worker),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        // The desktop drops the shortcuts with the connection, and the worker stops waiting.
        if let Some(conn) = self.portal.get() {
            let _ = conn.clone().close();
        }
        // The next service cannot get the same keys before this one has let go of them. A portal
        // that does not answer must not hold up everything else.
        if let Some(worker) = self.worker.take() {
            let deadline = Instant::now() + Duration::from_secs(1);
            while !worker.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
        }
    }
}

impl Drop for LinuxHotkeyService {
    fn drop(&mut self) {
        self.stop();
    }
}

fn format_xdg_trigger(combo: &KeyCombo) -> String {
    let mut parts = Vec::new();
    if combo.modifiers.ctrl {
        parts.push("CTRL");
    }
    if combo.modifiers.alt {
        parts.push("ALT");
    }
    if combo.modifiers.shift {
        parts.push("SHIFT");
    }
    if combo.modifiers.meta {
        parts.push("LOGO");
    }
    parts.push(&combo.key);
    parts.join("+")
}

fn action_to_portal_id(action: HotkeyAction) -> (&'static str, &'static str) {
    match action {
        HotkeyAction::SaveReplay => ("save_replay", "Save Instant Replay Clip"),
        HotkeyAction::ToggleRecord => ("toggle_record", "Start / Stop Recording"),
        HotkeyAction::AddBookmark => ("add_bookmark", "Drop Timeline Bookmark"),
    }
}

fn portal_id_to_action(id: &str) -> Option<HotkeyAction> {
    match id {
        "save_replay" => Some(HotkeyAction::SaveReplay),
        "toggle_record" => Some(HotkeyAction::ToggleRecord),
        "add_bookmark" => Some(HotkeyAction::AddBookmark),
        _ => None,
    }
}

fn run_portal_global_shortcuts(
    plan: &[PlannedRegistration],
    tx: &mpsc::SyncSender<HotkeyAction>,
    stop: &AtomicBool,
    open: &OnceLock<DbusConnection>,
) -> Result<(), String> {
    let conn = DbusConnection::session().map_err(|e| format!("D-Bus session failed: {e}"))?;
    let _ = open.set(conn.clone());
    let sender = conn
        .unique_name()
        .ok_or_else(|| "missing D-Bus unique name".to_string())?
        .as_str()
        .trim_start_matches(':')
        .replace('.', "_");

    let proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.GlobalShortcuts",
    )
    .map_err(|e| format!("GlobalShortcuts proxy failed: {e}"))?;

    let seq = PORTAL_HK_SEQ.fetch_add(1, Ordering::Relaxed);
    let handle_tok = format!("qlen_hk_{}_{}", std::process::id(), seq);
    let sess_tok = format!("qlen_hksess_{}_{}", std::process::id(), seq);
    let req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{handle_tok}");

    let req_proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        req_path.as_str(),
        "org.freedesktop.portal.Request",
    )
    .map_err(|e| format!("Request proxy failed: {e}"))?;
    let mut responses = req_proxy
        .receive_signal("Response")
        .map_err(|e| format!("Response subscribe failed: {e}"))?;

    let mut create_opts: HashMap<&str, Value<'_>> = HashMap::new();
    create_opts.insert("handle_token", Value::from(handle_tok.as_str()));
    create_opts.insert("session_handle_token", Value::from(sess_tok.as_str()));
    let _: OwnedObjectPath = proxy
        .call("CreateSession", &(create_opts,))
        .map_err(|e| format!("GlobalShortcuts CreateSession failed: {e}"))?;

    let msg = responses
        .next()
        .ok_or_else(|| "GlobalShortcuts CreateSession response closed".to_string())?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| format!("GlobalShortcuts CreateSession decode failed: {e}"))?;
    if code != 0 {
        return Err(format!("GlobalShortcuts CreateSession rejected ({code})"));
    }

    let session_str: String = results
        .get("session_handle")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
        .ok_or_else(|| "missing GlobalShortcuts session_handle".to_string())?;
    let session_path =
        OwnedObjectPath::try_from(session_str).map_err(|e| format!("invalid session path: {e}"))?;

    // Bind each primary shortcut with XDG preferred_trigger.
    let mut bind_entries: Vec<(String, HashMap<String, OwnedValue>)> = Vec::new();
    for reg in plan.iter().filter(|r| r.is_primary) {
        let (id, desc) = action_to_portal_id(reg.action);
        let mut opts: HashMap<String, OwnedValue> = HashMap::new();
        if let Ok(v) = OwnedValue::try_from(Value::from(desc)) {
            opts.insert("description".to_string(), v);
        }
        let trigger = format_xdg_trigger(&reg.combo);
        if let Ok(v) = OwnedValue::try_from(Value::from(trigger)) {
            opts.insert("preferred_trigger".to_string(), v);
        }
        bind_entries.push((id.to_string(), opts));
    }

    let bind_tok = format!("qlen_hkbind_{}_{}", std::process::id(), seq);
    let mut bind_opts: HashMap<&str, Value<'_>> = HashMap::new();
    bind_opts.insert("handle_token", Value::from(bind_tok.as_str()));
    let _: OwnedObjectPath = proxy
        .call(
            "BindShortcuts",
            &(&session_path, bind_entries, "", bind_opts),
        )
        .map_err(|e| format!("GlobalShortcuts BindShortcuts failed: {e}"))?;

    info!("Registered Wayland xdg-desktop-portal GlobalShortcuts");

    let mut activated = proxy
        .receive_signal("Activated")
        .map_err(|e| format!("GlobalShortcuts Activated subscribe failed: {e}"))?;

    while !stop.load(Ordering::Relaxed) {
        let Some(sig) = activated.next() else {
            break;
        };
        if stop.load(Ordering::Relaxed) {
            break;
        }
        if let Ok((session, shortcut_id, _timestamp, _opts)) =
            sig.body()
                .deserialize::<(OwnedObjectPath, String, u64, HashMap<String, OwnedValue>)>()
        {
            let ours = session == session_path;
            if let Some(action) = portal_id_to_action(&shortcut_id).filter(|_| ours) {
                let _ = tx.try_send(action);
            }
        }
    }
    Ok(())
}

fn run_x11_grab_keys(
    plan: &[PlannedRegistration],
    tx: &mpsc::SyncSender<HotkeyAction>,
    stop: &AtomicBool,
) {
    let Ok((conn, screen_num)) = x11rb::connect(None) else {
        return;
    };
    let root = conn.setup().roots[screen_num].root;
    let min_kc = conn.setup().min_keycode;
    let max_kc = conn.setup().max_keycode;
    let count = max_kc.saturating_sub(min_kc).saturating_add(1);
    let Some(mapping) = conn
        .get_keyboard_mapping(min_kc, count)
        .ok()
        .and_then(|c| c.reply().ok())
    else {
        return;
    };
    let per_key = usize::from(mapping.keysyms_per_keycode.max(1));

    let mut binding_map: HashMap<(Keycode, u16), HotkeyAction> = HashMap::new();
    let mut grabbed: Vec<(Keycode, ModMask)> = Vec::new();
    let lock_variants: [u16; 4] = [
        0,
        u16::from(ModMask::LOCK),
        u16::from(ModMask::M2),
        u16::from(ModMask::LOCK | ModMask::M2),
    ];

    for reg in plan {
        let Some(keysym) = key_name_to_x11_keysym(&reg.combo.key) else {
            continue;
        };
        let Some(keycode) = find_keycode_for_keysym(min_kc, per_key, &mapping.keysyms, keysym)
        else {
            continue;
        };
        let base_mod = modifiers_to_x11(&reg.combo.modifiers);
        binding_map.entry((keycode, base_mod)).or_insert(reg.action);
        for &lock_bits in &lock_variants {
            let mask = ModMask::from(base_mod | lock_bits);
            let grab = conn.grab_key(false, root, mask, keycode, GrabMode::ASYNC, GrabMode::ASYNC);
            match grab.map(|request| request.check()) {
                Ok(Ok(())) => grabbed.push((keycode, mask)),
                _ => warn!(key = %reg.combo.key, "Another program already uses this hotkey"),
            }
        }
    }
    info!(
        bindings = binding_map.len(),
        "Registered X11 XGrabKey global hotkeys"
    );

    let clean_mask = u16::from(ModMask::SHIFT | ModMask::CONTROL | ModMask::M1 | ModMask::M4);
    while !stop.load(Ordering::Relaxed) {
        match conn.poll_for_event() {
            Ok(Some(Event::KeyPress(ev))) => {
                let state = u16::from(ev.state) & clean_mask;
                if let Some(&action) = binding_map.get(&(ev.detail, state)) {
                    let _ = tx.try_send(action);
                }
            }
            Ok(Some(_)) => {}
            // Sleeps until a key is pressed, and looks at `stop` twice a second.
            Ok(None) => {
                let mut ready = libc::pollfd {
                    fd: conn.stream().as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                unsafe { libc::poll(&mut ready, 1, 500) };
            }
            Err(_) => break,
        }
    }

    for (kc, mask) in grabbed {
        let _ = conn.ungrab_key(kc, root, mask);
    }
    let _ = conn.flush();
}

fn modifiers_to_x11(m: &Modifiers) -> u16 {
    let mut out = 0u16;
    if m.shift {
        out |= u16::from(ModMask::SHIFT);
    }
    if m.ctrl {
        out |= u16::from(ModMask::CONTROL);
    }
    if m.alt {
        out |= u16::from(ModMask::M1);
    }
    if m.meta {
        out |= u16::from(ModMask::M4);
    }
    out
}

fn find_keycode_for_keysym(
    min_kc: u8,
    per_key: usize,
    keysyms: &[u32],
    target: u32,
) -> Option<Keycode> {
    for (idx, chunk) in keysyms.chunks(per_key).enumerate() {
        if chunk.iter().take(2).any(|&ks| ks == target) {
            return Some(min_kc.saturating_add(idx as u8));
        }
    }
    None
}

pub fn key_name_to_x11_keysym(name: &str) -> Option<u32> {
    let up = name.trim().to_ascii_uppercase();
    if up.len() == 1 {
        let b = up.as_bytes()[0];
        if b.is_ascii_alphabetic() {
            return Some(u32::from(b.to_ascii_lowercase()));
        }
        if b.is_ascii_digit() {
            return Some(u32::from(b));
        }
    }
    if let Some(rest) = up.strip_prefix('F') {
        if let Ok(n) = rest.parse::<u32>() {
            if (1..=24).contains(&n) {
                return Some(0xFFBD + n); // XK_F1 = 0xFFBE
            }
        }
    }
    match up.as_str() {
        "SPACE" => Some(0x0020),
        "ENTER" | "RETURN" => Some(0xFF0D),
        "ESC" | "ESCAPE" => Some(0xFF1B),
        "TAB" => Some(0xFF09),
        "HOME" => Some(0xFF50),
        "END" => Some(0xFF57),
        "INSERT" | "INS" => Some(0xFF63),
        "DELETE" | "DEL" => Some(0xFFFF),
        "PAUSE" => Some(0xFF13),
        "PRINTSCREEN" | "PRTSC" => Some(0xFF61),
        _ => None,
    }
}
