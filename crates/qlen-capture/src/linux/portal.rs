use std::collections::HashMap;
use std::fs;
use std::os::fd::OwnedFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use qlen_core::atomic_write_json;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};
use zbus::blocking::{Connection, Proxy};
use zbus::zvariant::{OwnedFd as ZOwnedFd, OwnedObjectPath, OwnedValue, Value};

use crate::{CaptureError, CaptureResult};

/// Remembers what the user picked, so that the desktop does not ask again at every start.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PortalRestoreTokenStore {
    pub restore_token: Option<String>,
}

impl PortalRestoreTokenStore {
    fn default_path() -> PathBuf {
        let base = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))
            .unwrap_or_else(std::env::temp_dir);
        base.join("qlen").join("portal_restore_token.json")
    }

    fn load(path: &Path) -> Self {
        fs::read_to_string(path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }
}

/// Makes the desktop ask again which screen or window to record.
pub fn forget_picked_screen() {
    let _ = fs::remove_file(PortalRestoreTokenStore::default_path());
}

/// Active `xdg-desktop-portal` ScreenCast session holding the D-Bus session lifetime and
/// the authorized PipeWire remote file descriptor (`OpenPipeWireRemote`).
pub struct PortalScreenCastSession {
    pub node_id: u32,
    pub width: u32,
    pub height: u32,
    /// Taken by the stream that uses it.
    pub pw_fd: Option<OwnedFd>,
    session_handle: OwnedObjectPath,
    conn: Connection,
}

impl Drop for PortalScreenCastSession {
    fn drop(&mut self) {
        if let Ok(proxy) = Proxy::new(
            &self.conn,
            "org.freedesktop.portal.Desktop",
            self.session_handle.as_str(),
            "org.freedesktop.portal.Session",
        ) {
            let _: Result<(), _> = proxy.call("Close", &());
        }
    }
}

static PORTAL_TOKEN_COUNTER: AtomicU64 = AtomicU64::new(1);

fn next_token(prefix: &str) -> String {
    let n = PORTAL_TOKEN_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("qlen_{prefix}_{}_{}", std::process::id(), n)
}

fn sender_dbus_segment(conn: &Connection) -> CaptureResult<String> {
    let unique = conn
        .unique_name()
        .ok_or_else(|| CaptureError::InitFailed("D-Bus connection has no unique name".into()))?;
    Ok(unique.as_str().trim_start_matches(':').replace('.', "_"))
}

fn await_portal_response(
    conn: &Connection,
    request_path: &str,
    invoke: impl FnOnce() -> Result<OwnedObjectPath, zbus::Error>,
) -> CaptureResult<HashMap<String, OwnedValue>> {
    let req_proxy = Proxy::new(
        conn,
        "org.freedesktop.portal.Desktop",
        request_path,
        "org.freedesktop.portal.Request",
    )
    .map_err(|e| CaptureError::InitFailed(format!("D-Bus Request proxy failed: {e}")))?;

    let mut signals = req_proxy
        .receive_signal("Response")
        .map_err(|e| CaptureError::InitFailed(format!("D-Bus Response subscribe failed: {e}")))?;

    let _returned_path = invoke()
        .map_err(|e| CaptureError::InitFailed(format!("xdg-desktop-portal call failed: {e}")))?;

    let msg = signals.next().ok_or_else(|| {
        CaptureError::InitFailed("xdg-desktop-portal Response signal closed".into())
    })?;
    let (code, results): (u32, HashMap<String, OwnedValue>) = msg
        .body()
        .deserialize()
        .map_err(|e| CaptureError::InitFailed(format!("Portal Response decode failed: {e}")))?;

    match code {
        0 => Ok(results),
        1 => Err(CaptureError::Declined("No screen was picked".into())),
        _ => Err(CaptureError::InitFailed(
            "the desktop did not share a screen".into(),
        )),
    }
}

/// Runs the complete `org.freedesktop.portal.ScreenCast` workflow over D-Bus:
/// `CreateSession` -> `SelectSources` (with `persist_mode = 2` + saved `restore_token`) ->
/// `Start` (persisting new `restore_token`) -> `OpenPipeWireRemote` -> returns authorized PipeWire fd.
pub fn open_screencast_session(capture_cursor: bool) -> CaptureResult<PortalScreenCastSession> {
    let conn = Connection::session().map_err(|e| {
        CaptureError::InitFailed(format!(
            "Could not connect to D-Bus session bus for xdg-desktop-portal: {e}"
        ))
    })?;
    let sender = sender_dbus_segment(&conn)?;

    let sc_proxy = Proxy::new(
        &conn,
        "org.freedesktop.portal.Desktop",
        "/org/freedesktop/portal/desktop",
        "org.freedesktop.portal.ScreenCast",
    )
    .map_err(|e| CaptureError::InitFailed(format!("ScreenCast portal proxy failed: {e}")))?;

    // 1. CreateSession
    let create_tok = next_token("create");
    let sess_tok = next_token("sess");
    let create_req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{create_tok}");
    let create_res = await_portal_response(&conn, &create_req_path, || {
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(create_tok.as_str()));
        opts.insert("session_handle_token", Value::from(sess_tok.as_str()));
        sc_proxy.call("CreateSession", &(opts,))
    })?;

    let session_handle_str: String = create_res
        .get("session_handle")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
        .ok_or_else(|| {
            CaptureError::InitFailed("ScreenCast CreateSession returned no session_handle".into())
        })?;
    let session_handle = OwnedObjectPath::try_from(session_handle_str)
        .map_err(|e| CaptureError::InitFailed(format!("Invalid session_handle path: {e}")))?;

    // 2. SelectSources (persist_mode = 2 + restore_token)
    let token_path = PortalRestoreTokenStore::default_path();
    let stored = PortalRestoreTokenStore::load(&token_path);

    let select_tok = next_token("select");
    let select_req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{select_tok}");
    let source_types: u32 = 1 | 2; // MONITOR | WINDOW
    let cursor_mode: u32 = if capture_cursor { 2 } else { 1 }; // 2=embedded, 1=hidden

    let _select_res = await_portal_response(&conn, &select_req_path, || {
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(select_tok.as_str()));
        opts.insert("types", Value::from(source_types));
        opts.insert("multiple", Value::from(false));
        opts.insert("cursor_mode", Value::from(cursor_mode));
        opts.insert("persist_mode", Value::from(2u32));
        if let Some(ref rt) = stored.restore_token {
            if !rt.is_empty() {
                opts.insert("restore_token", Value::from(rt.as_str()));
            }
        }
        sc_proxy.call("SelectSources", &(&session_handle, opts))
    })?;

    // 3. Start -> extract PipeWire node_id, dimensions, and save new restore_token
    let start_tok = next_token("start");
    let start_req_path = format!("/org/freedesktop/portal/desktop/request/{sender}/{start_tok}");
    let start_res = await_portal_response(&conn, &start_req_path, || {
        let mut opts: HashMap<&str, Value<'_>> = HashMap::new();
        opts.insert("handle_token", Value::from(start_tok.as_str()));
        sc_proxy.call("Start", &(&session_handle, "", opts))
    })?;

    let new_token = start_res
        .get("restore_token")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| String::try_from(v).ok())
        .filter(|s| !s.is_empty());
    if let Some(ref tok) = new_token {
        let updated = PortalRestoreTokenStore {
            restore_token: Some(tok.clone()),
        };
        if let Err(err) = atomic_write_json(&token_path, &updated) {
            warn!(error = %err, "Failed persisting Wayland ScreenCast restore_token");
        }
    }

    let streams_val = start_res.get("streams").ok_or_else(|| {
        CaptureError::InitFailed("ScreenCast Start returned no PipeWire streams".into())
    })?;
    let streams: Vec<(u32, HashMap<String, OwnedValue>)> = streams_val
        .try_clone()
        .ok()
        .and_then(|v| Vec::<(u32, HashMap<String, OwnedValue>)>::try_from(v).ok())
        .ok_or_else(|| {
            CaptureError::InitFailed("Failed to decode ScreenCast PipeWire stream list".into())
        })?;
    let (node_id, props) = streams.into_iter().next().ok_or_else(|| {
        CaptureError::InitFailed("ScreenCast Start returned empty PipeWire stream list".into())
    })?;

    let (width, height) = props
        .get("size")
        .and_then(|v| v.try_clone().ok())
        .and_then(|v| <(i32, i32)>::try_from(v).ok())
        .map(|(w, h)| (w.max(16) as u32, h.max(16) as u32))
        .unwrap_or((1920, 1080));

    // 4. OpenPipeWireRemote -> authorized PipeWire socket fd
    let empty_opts: HashMap<&str, Value<'_>> = HashMap::new();
    let zfd: ZOwnedFd = sc_proxy
        .call("OpenPipeWireRemote", &(&session_handle, empty_opts))
        .map_err(|e| CaptureError::InitFailed(format!("OpenPipeWireRemote failed: {e}")))?;

    info!(
        node_id,
        width,
        height,
        persisted_token = new_token.is_some(),
        "Opened xdg-desktop-portal Wayland ScreenCast session"
    );

    Ok(PortalScreenCastSession {
        node_id,
        width,
        height,
        pw_fd: Some(zfd.into()),
        session_handle,
        conn,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remembers_what_the_user_picked() {
        let dir = std::env::temp_dir().join(format!("qlen_portal_test_{}", std::process::id()));
        let path = dir.join("portal_restore_token.json");
        assert_eq!(PortalRestoreTokenStore::load(&path).restore_token, None);

        // As older versions wrote it.
        fs::create_dir_all(&dir).unwrap();
        fs::write(&path, r#"{"persist_mode":2,"restore_token":"abc"}"#).unwrap();
        let loaded = PortalRestoreTokenStore::load(&path);
        assert_eq!(loaded.restore_token.as_deref(), Some("abc"));
        let _ = fs::remove_dir_all(&dir);
    }
}
