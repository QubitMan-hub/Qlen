use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use qlen_audio::default_backend as default_audio_backend;
use qlen_capture::default_backend as default_capture_backend;
use qlen_core::{
    check_github_release, download_verify_and_apply_update, sanitize_config, save_config_atomic,
    sidecar_path_for_clip, AppConfig, CaptureModeKind, ClipSidecar, MarkerKind, RecorderState,
    TimelineMarker, VideoCodec, DEFAULT_GITHUB_REPO,
};
use qlen_encode::{default_backend as default_encode_backend, EncoderCapability};
use qlen_export::{
    execute_share, load_or_probe_sidecar, reveal_in_file_manager, share::unique_sibling_path,
    trim_clip, ExportJob, ShareRequest, ShareTarget,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

use crate::engine::{free_disk_bytes, release_unused_memory};
use crate::ipc::{constant_time_eq, DaemonRuntime, IpcCommand};
use crate::runner::{
    desktop_shortcut_exists, desktop_shortcut_path, desktop_shortcut_supported, pick_folder,
    set_desktop_shortcut, sync_autostart,
};

const MAX_HEADER_LINES: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_CONCURRENT_WORKERS: usize = 32;
/// Cap open-ended `Range: bytes=start-` media responses to 4 MiB so large recordings
/// never pin worker threads or hit TCP write timeouts while WebView2 pauses/buffers.
const MAX_OPEN_RANGE_CHUNK_BYTES: u64 = 4 * 1024 * 1024;

const UI_INDEX_HTML: &str = include_str!("../../../ui/index.html");
const UI_TOKENS_CSS: &str = include_str!("../../../ui/tokens.css");
const UI_APP_CSS: &str = include_str!("../../../ui/app.css");
const UI_APP_JS: &str = include_str!("../../../ui/app.js");

/// Builds the self-contained zero-CDN HTML document with `ui/tokens.css` and `127.0.0.1` auth bootstrap.
pub fn assemble_embedded_html(base_url: &str, token: &str, initial_view: &str) -> String {
    let bootstrap = format!(
        "window.__QLEN_API__ = {};",
        serde_json::json!({
            "baseUrl": base_url,
            "token": token,
            "initialView": initial_view,
        })
    );
    UI_INDEX_HTML
        .replace("/*__QLEN_TOKENS_CSS__*/", UI_TOKENS_CSS)
        .replace("/*__QLEN_APP_CSS__*/", UI_APP_CSS)
        .replace("/*__QLEN_BOOTSTRAP_JS__*/", &bootstrap)
        .replace("/*__QLEN_APP_JS__*/", UI_APP_JS)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClipListItem {
    pub file_name: String,
    pub title: String,
    pub size_bytes: u64,
    pub modified_unix_ms: u64,
    pub duration_ms: u64,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub audio_tracks: u8,
    pub audio_track_names: Vec<String>,
    pub capture_mode: CaptureModeKind,
    pub is_clip: bool,
    pub markers: Vec<TimelineMarker>,
}

#[derive(Debug, Deserialize)]
struct AddMarkerBody {
    file_name: String,
    t_ms: u64,
    label: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TrimBody {
    file_name: String,
    start_ms: u64,
    end_ms: u64,
}

#[derive(Debug, Deserialize)]
struct ShareBody {
    file_name: String,
    target: ShareTarget,
    trim_start_ms: Option<u64>,
    trim_end_ms: Option<u64>,
    #[serde(default = "default_true")]
    sdr_tonemap_for_web: bool,
}

#[derive(Debug, Deserialize)]
struct RevealBody {
    file_name: String,
}

#[derive(Debug, Deserialize)]
struct ReplaySaveBody {
    #[serde(default)]
    duration_secs: Option<u32>,
}

fn default_true() -> bool {
    true
}

/// Pure-Rust loopback-only (`127.0.0.1:0`) authenticated HTTP/1.1 + Range API server
/// powering the on-demand native UI with zero external web frameworks and 0.000% CPU when idle.
pub struct LoopbackHttpServer {
    pub port: u16,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackHttpServer {
    /// Starts the loopback server in standalone mode (used when UI opens without a running daemon).
    pub fn start(
        token: String,
        default_clips_dir: PathBuf,
        config_path: PathBuf,
        config: Arc<Mutex<AppConfig>>,
    ) -> std::io::Result<Self> {
        let rt = Arc::new(DaemonRuntime::new(Arc::clone(&config), default_clips_dir));
        Self::start_with_runtime(token, config_path, config, rt)
    }

    /// Starts the loopback server wired directly to the live `DaemonRuntime` (shared `AppConfig`,
    /// live recording/replay controls, and graceful teardown on auto-update).
    pub fn start_with_runtime(
        token: String,
        config_path: PathBuf,
        config: Arc<Mutex<AppConfig>>,
        runtime: Arc<DaemonRuntime>,
    ) -> std::io::Result<Self> {
        let _ = fs::create_dir_all(runtime.current_clips_dir());
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop_flag);
        let active_workers = Arc::new(AtomicUsize::new(0));
        let state = Arc::new(HttpState {
            port,
            token,
            config_path,
            config,
            runtime,
            export_in_flight: AtomicBool::new(false),
            export_job: ExportJob::default(),
            library: Mutex::default(),
        });

        // True event-driven blocking accept() -> 0 wakeups/sec and 0.000% CPU while idle.
        let worker = thread::Builder::new()
            .name("qlen-http".into())
            .spawn(move || {
                for incoming in listener.incoming() {
                    if stop_c.load(Ordering::Acquire) {
                        break;
                    }
                    match incoming {
                        Ok(mut stream) => {
                            let cur = active_workers.fetch_add(1, Ordering::AcqRel);
                            if cur >= MAX_CONCURRENT_WORKERS {
                                active_workers.fetch_sub(1, Ordering::AcqRel);
                                let _ = write_json_response(
                                    &mut stream,
                                    503,
                                    None,
                                    &serde_json::json!({ "error": "server busy" }),
                                );
                                continue;
                            }
                            let st = Arc::clone(&state);
                            let aw = Arc::clone(&active_workers);
                            thread::spawn(move || {
                                let _ = handle_http_client(stream, &st);
                                aw.fetch_sub(1, Ordering::AcqRel);
                            });
                        }
                        Err(e) => {
                            if stop_c.load(Ordering::Acquire) {
                                break;
                            }
                            warn!(error = %e, "HTTP accept error");
                            thread::sleep(Duration::from_millis(50));
                        }
                    }
                }
            })?;

        Ok(Self {
            port,
            stop_flag,
            worker: Some(worker),
        })
    }

    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        let _ = TcpStream::connect_timeout(
            &SocketAddr::from(([127, 0, 0, 1], self.port)),
            Duration::from_millis(100),
        );
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for LoopbackHttpServer {
    fn drop(&mut self) {
        self.stop();
    }
}

struct HttpState {
    port: u16,
    token: String,
    config_path: PathBuf,
    config: Arc<Mutex<AppConfig>>,
    runtime: Arc<DaemonRuntime>,
    export_in_flight: AtomicBool,
    export_job: ExportJob,
    library: Mutex<LibraryCache>,
}

/// What the library already knows about each file, by name. It is read again when the size or time
/// of the file or its sidecar changed.
type LibraryCache = HashMap<String, (FileVersion, ClipListItem)>;
type FileVersion = (u64, Option<SystemTime>, Option<SystemTime>);

struct ExportLockGuard<'a>(&'a HttpState);

impl<'a> ExportLockGuard<'a> {
    fn try_acquire(state: &'a HttpState) -> Option<Self> {
        let free = !state.export_in_flight.swap(true, Ordering::AcqRel);
        free.then_some(Self(state))
    }
}

impl Drop for ExportLockGuard<'_> {
    fn drop(&mut self) {
        self.0.export_in_flight.store(false, Ordering::Release);
        if self.0.runtime.live_status().state == RecorderState::Idle {
            release_unused_memory();
        }
    }
}

pub(crate) fn allowed_cors_origin(origin: Option<&str>) -> Option<&str> {
    let orig = origin?.trim();
    if orig == "null" {
        return Some(orig);
    }
    let (scheme, authority) = if let Some(rest) = orig.strip_prefix("http://") {
        ("http", rest)
    } else {
        let rest = orig.strip_prefix("https://")?;
        ("https", rest)
    };
    if authority.is_empty()
        || authority.contains('/')
        || authority.contains('?')
        || authority.contains('#')
        || authority.contains('@')
        || authority.chars().any(char::is_whitespace)
    {
        return None;
    }
    let (host, port_opt) = match authority.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (authority, None),
    };
    if let Some(port) = port_opt {
        if port.is_empty()
            || !port.bytes().all(|b| b.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return None;
        }
    }
    let allowed = match scheme {
        "http" => matches!(host, "127.0.0.1" | "localhost" | "wry.localhost"),
        "https" => matches!(host, "wry.localhost" | "tauri.localhost"),
        _ => false,
    };
    if allowed {
        Some(orig)
    } else {
        None
    }
}

fn handle_http_client(mut stream: TcpStream, state: &HttpState) -> std::io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(20)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if read_capped_line(&mut reader, &mut req_line, 4096)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_json_response(
            &mut stream,
            400,
            None,
            &serde_json::json!({ "error": "bad request" }),
        );
    }
    let method = parts[0];
    let raw_target = parts[1];

    let mut content_length: usize = 0;
    let mut auth_header = String::new();
    let mut range_header: Option<String> = None;
    let mut origin_header: Option<String> = None;
    let mut header_bytes = req_line.len();

    for line_idx in 0..=MAX_HEADER_LINES {
        if line_idx == MAX_HEADER_LINES {
            return write_json_response(
                &mut stream,
                431,
                None,
                &serde_json::json!({ "error": "too many headers" }),
            );
        }
        let mut line = String::new();
        let n = read_capped_line(&mut reader, &mut line, 4096)?;
        header_bytes += n;
        if header_bytes > MAX_HEADER_BYTES {
            return write_json_response(
                &mut stream,
                431,
                None,
                &serde_json::json!({ "error": "headers too large" }),
            );
        }
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => {
                    let parsed = val.parse::<usize>().unwrap_or(0);
                    if parsed > MAX_BODY_BYTES {
                        return write_json_response(
                            &mut stream,
                            413,
                            None,
                            &serde_json::json!({ "error": "payload too large" }),
                        );
                    }
                    content_length = parsed;
                }
                "authorization" => auth_header = val.to_string(),
                "x-qlen-token" => auth_header = format!("Bearer {val}"),
                "range" => range_header = Some(val.to_string()),
                "origin" => origin_header = Some(val.to_string()),
                _ => {}
            }
        }
    }

    let cors = allowed_cors_origin(origin_header.as_deref());
    if method == "OPTIONS" {
        return write_cors_preflight(&mut stream, cors);
    }

    let (path, query) = raw_target
        .split_once('?')
        .map(|(p, q)| (p, Some(q)))
        .unwrap_or((raw_target, None));

    // Authenticate via Bearer header OR `?token=...` (needed for `<video src="...">` media tags).
    let query_token = query.and_then(|q| {
        q.split('&')
            .find_map(|pair| pair.strip_prefix("token="))
            .map(ToOwned::to_owned)
    });
    let bearer_token = auth_header.strip_prefix("Bearer ").map(str::trim);
    let provided = bearer_token.or(query_token.as_deref()).unwrap_or("");
    if !constant_time_eq(provided.as_bytes(), state.token.as_bytes()) {
        return write_json_response(
            &mut stream,
            401,
            cors,
            &serde_json::json!({ "error": "unauthorized" }),
        );
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    let clips_dir = state.runtime.current_clips_dir();

    match (method, path) {
        ("GET", "/") | ("GET", "/index.html") => {
            let initial_view = query
                .and_then(|q| q.split('&').find_map(|pair| pair.strip_prefix("view=")))
                .filter(|v| matches!(*v, "library" | "viewer" | "settings"))
                .unwrap_or("library");
            let base_url = format!("http://127.0.0.1:{}", state.port);
            let html = assemble_embedded_html(&base_url, &state.token, initial_view);
            let bytes = html.as_bytes();
            let header = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                bytes.len()
            );
            stream.write_all(header.as_bytes())?;
            stream.write_all(bytes)?;
            stream.flush()
        }
        ("GET", "/api/status") => {
            let st = state.runtime.live_status();
            let cfg = state.config.lock().clone();
            // Saving, deleting or renaming a file changes this time.
            let library_changed_ms = std::fs::metadata(clips_dir)
                .and_then(|dir| dir.modified())
                .ok()
                .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|time| time.as_millis() as u64);
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "library_changed_ms": library_changed_ms,
                    "state": st.state,
                    "elapsed_secs": st.elapsed_secs,
                    "ring_buffered_secs": st.ring_buffered_secs,
                    "ring_ram_bytes": st.ring_ram_bytes,
                    "active_output_path": st.active_output_path,
                    "markers_in_session": st.markers_in_session,
                    "last_error": st.last_error,
                    "encoder_name": st.encoder_name,
                    "codec_fallback": st.codec_fallback,
                    "capture_dimensions": st.capture_dimensions,
                    "instant_replay_enabled": cfg.instant_replay_enabled,
                    "replay_duration_secs": cfg.replay_duration_secs,
                    "capture_target": cfg.capture_target,
                    "hotkeys": cfg.hotkeys,
                    "hotkey_conflicts": *state.runtime.hotkey_conflicts.lock(),
                    "show_view": state.runtime.show_view.lock().take(),
                }),
            )
        }
        ("POST", "/api/record/toggle") => {
            let resp = state
                .runtime
                .handle_command(IpcCommand::RecordToggle { out_path: None });
            let code = if resp.ok { 200 } else { 400 };
            write_json_response(&mut stream, code, cors, &resp)
        }
        ("POST", "/api/replay/save") => {
            let req = serde_json::from_slice::<ReplaySaveBody>(&body).ok();
            let resp = state.runtime.handle_command(IpcCommand::SaveClip {
                duration_secs: req.and_then(|r| r.duration_secs),
                out_path: None,
            });
            let code = if resp.ok { 200 } else { 400 };
            write_json_response(&mut stream, code, cors, &resp)
        }
        ("GET", "/api/targets") => {
            let cap = default_capture_backend();
            let monitors = cap.enumerate_monitors().unwrap_or_default();
            let windows = cap.enumerate_windows().unwrap_or_default();
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "os": std::env::consts::OS,
                    "desktop_picks_screen": qlen_capture::desktop_picks_screen(),
                    "monitors": monitors.into_iter().map(|m| serde_json::json!({
                        "id": m.id, "name": m.name, "width": m.width, "height": m.height,
                        "refresh_hz": m.refresh_hz, "is_primary": m.is_primary, "is_hdr": m.is_hdr
                    })).collect::<Vec<_>>(),
                    "windows": windows.into_iter().map(|w| serde_json::json!({
                        "id": w.id, "title": w.title, "process_name": w.process_name,
                        "pid": w.pid, "width": w.width, "height": w.height
                    })).collect::<Vec<_>>(),
                }),
            )
        }
        ("GET", "/api/clips") => {
            let active_path = state.runtime.live_status().active_output_path;
            let clips = scan_clips_dir(
                &clips_dir,
                active_path.as_deref(),
                &mut state.library.lock(),
            );
            let total_bytes: u64 = clips.iter().map(|c| c.size_bytes).sum();
            let max_gb = state.config.lock().retention_max_gb;
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "clips_dir": clips_dir,
                    "total_bytes": total_bytes,
                    "retention_max_gb": max_gb,
                    "free_bytes": free_disk_bytes(&clips_dir),
                    "clips": clips,
                }),
            )
        }
        ("GET", "/api/shortcut") => {
            let path = desktop_shortcut_path();
            // Nothing to offer when Qlen itself lies on the Desktop.
            let on_desktop = std::env::current_exe()
                .is_ok_and(|exe| path.as_ref().is_some_and(|p| p.parent() == exe.parent()));
            let dismissed = on_desktop || state.config.lock().desktop_shortcut_prompt_dismissed;
            let supported = desktop_shortcut_supported();
            let exists = supported && desktop_shortcut_exists();
            let path = path.map(|p| p.display().to_string());
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "supported": supported,
                    "app_menu": cfg!(target_os = "linux"),
                    "exists": exists,
                    "dismissed": dismissed,
                    "path": path,
                }),
            )
        }
        ("POST", "/api/shortcut") => {
            #[derive(Deserialize)]
            struct ShortcutReq {
                enabled: Option<bool>,
                #[serde(default)]
                dismiss: bool,
            }
            let req = match serde_json::from_slice::<ShortcutReq>(&body) {
                Ok(r) => r,
                Err(e) => {
                    return write_json_response(
                        &mut stream,
                        400,
                        cors,
                        &serde_json::json!({ "error": format!("invalid shortcut JSON: {e}") }),
                    );
                }
            };
            let mut created_path: Option<String> = None;
            if let Some(enabled) = req.enabled {
                match set_desktop_shortcut(enabled) {
                    Ok(p) => {
                        created_path = p.map(|pb| pb.display().to_string());
                    }
                    Err(e) => {
                        return write_json_response(
                            &mut stream,
                            500,
                            cors,
                            &serde_json::json!({ "error": e }),
                        );
                    }
                }
            }
            if req.dismiss || req.enabled == Some(true) {
                let mut updated = state.config.lock().clone();
                if !updated.desktop_shortcut_prompt_dismissed {
                    updated.desktop_shortcut_prompt_dismissed = true;
                    let _ = save_config_atomic(&state.config_path, &updated);
                    state.runtime.apply_updated_config(updated);
                }
            }
            let supported = desktop_shortcut_supported();
            let exists = supported && desktop_shortcut_exists();
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "ok": true,
                    "supported": supported,
                    "exists": exists,
                    "dismissed": state.config.lock().desktop_shortcut_prompt_dismissed,
                    "path": created_path.or_else(|| desktop_shortcut_path().map(|p| p.display().to_string())),
                }),
            )
        }
        ("POST", "/api/screen/pick") => {
            let cfg = state.config.lock().clone();
            match state.runtime.engine().pick_screen_again(&cfg) {
                Err(e) => write_json_response(
                    &mut stream,
                    400,
                    cors,
                    &serde_json::json!({ "ok": false, "error": e }),
                ),
                Ok(()) => {
                    write_json_response(&mut stream, 200, cors, &serde_json::json!({ "ok": true }))
                }
            }
        }
        ("POST", "/api/region/select") => match crate::region::select_screen_region() {
            Ok(Some(reg)) => {
                let mut updated = state.config.lock().clone();
                updated.capture_target = qlen_core::CaptureTargetConfig::Region {
                    monitor_id: reg.monitor_id.clone(),
                    x: reg.x,
                    y: reg.y,
                    width: reg.width,
                    height: reg.height,
                };
                if let Err(e) = save_config_atomic(&state.config_path, &updated) {
                    return write_json_response(
                        &mut stream,
                        500,
                        cors,
                        &serde_json::json!({ "error": e.to_string() }),
                    );
                }
                state.runtime.apply_updated_config(updated);
                write_json_response(
                    &mut stream,
                    200,
                    cors,
                    &serde_json::json!({ "ok": true, "cancelled": false, "region": reg }),
                )
            }
            Ok(None) => write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({ "ok": true, "cancelled": true }),
            ),
            Err(e) => write_json_response(
                &mut stream,
                400,
                cors,
                &serde_json::json!({ "ok": false, "error": e }),
            ),
        },
        ("POST", "/api/diagnostics/copy") => {
            let text = build_redacted_diagnostics_report(state);
            let copied = qlen_export::copy_text_to_clipboard(&text).is_ok();
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "ok": true,
                    "copied": copied,
                    "text": text,
                }),
            )
        }
        ("GET", "/api/config") => {
            let cfg = state.config.lock().clone();
            write_json_response(&mut stream, 200, cors, &cfg)
        }
        ("POST", "/api/config") => match serde_json::from_slice::<AppConfig>(&body) {
            Ok(mut new_cfg) => {
                sanitize_config(&mut new_cfg);
                let old_cfg = state.config.lock().clone();
                // The UI may hold an older copy of this.
                new_cfg.desktop_shortcut_prompt_dismissed |=
                    old_cfg.desktop_shortcut_prompt_dismissed;
                if let Err(e) = check_changed_settings(&old_cfg, &new_cfg) {
                    return write_json_response(
                        &mut stream,
                        400,
                        cors,
                        &serde_json::json!({ "error": e }),
                    );
                }
                if let Err(e) = save_config_atomic(&state.config_path, &new_cfg) {
                    return write_json_response(
                        &mut stream,
                        500,
                        cors,
                        &serde_json::json!({ "error": e.to_string() }),
                    );
                }
                sync_autostart(new_cfg.launch_at_startup);
                state.runtime.apply_updated_config(new_cfg.clone());
                write_json_response(&mut stream, 200, cors, &new_cfg)
            }
            Err(e) => write_json_response(
                &mut stream,
                400,
                cors,
                &serde_json::json!({ "error": format!("invalid config JSON: {e}") }),
            ),
        },
        ("POST", "/api/hotkeys/pause") => {
            let paused = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("paused").and_then(serde_json::Value::as_bool))
                .unwrap_or(false);
            state.runtime.reload_hotkeys(paused);
            write_json_response(&mut stream, 200, cors, &serde_json::json!({ "ok": true }))
        }
        ("POST", "/api/folder/pick") => match pick_folder(&clips_dir) {
            Ok(path) => {
                write_json_response(&mut stream, 200, cors, &serde_json::json!({ "path": path }))
            }
            Err(e) => {
                write_json_response(&mut stream, 400, cors, &serde_json::json!({ "error": e }))
            }
        },
        ("GET", "/api/update/check") => {
            match check_github_release(DEFAULT_GITHUB_REPO, env!("CARGO_PKG_VERSION")) {
                Ok(report) => write_json_response(&mut stream, 200, cors, &report),
                Err(e) => write_json_response(
                    &mut stream,
                    200,
                    cors,
                    &serde_json::json!({
                        "current_version": env!("CARGO_PKG_VERSION"),
                        "latest_version": env!("CARGO_PKG_VERSION"),
                        "update_available": false,
                        "error": e.to_string(),
                    }),
                ),
            }
        }
        ("POST", "/api/update/apply") => match std::env::current_exe() {
            Ok(exe) => {
                let pid_str = std::process::id().to_string();
                let relaunch_args = ["--wait-pid", pid_str.as_str()];
                match download_verify_and_apply_update(
                    DEFAULT_GITHUB_REPO,
                    env!("CARGO_PKG_VERSION"),
                    &exe,
                    &relaunch_args,
                ) {
                    Ok(report) => {
                        let res = write_json_response(&mut stream, 200, cors, &report);
                        if report.relaunched {
                            // Gracefully shut down live capture, tray, hotkeys, and IPC so the
                            // newly launched binary cleanly removes `.old` and binds hotkeys.
                            let rt = Arc::clone(&state.runtime);
                            thread::spawn(move || {
                                thread::sleep(Duration::from_millis(200));
                                let _ = rt.handle_command(IpcCommand::Shutdown);
                            });
                        }
                        res
                    }
                    Err(e) => write_json_response(
                        &mut stream,
                        500,
                        cors,
                        &serde_json::json!({ "error": e.to_string() }),
                    ),
                }
            }
            Err(e) => write_json_response(
                &mut stream,
                500,
                cors,
                &serde_json::json!({ "error": format!("cannot locate current executable: {e}") }),
            ),
        },
        ("GET", "/api/probe") => {
            let cap = default_capture_backend();
            let aud = default_audio_backend();
            let monitors = cap.enumerate_monitors().unwrap_or_default();
            let encoders = video_encoders();
            let audio_devices = aud.list_devices().unwrap_or_default();
            let bt_warning = aud.bluetooth_headset_warning(&audio_devices);
            write_json_response(
                &mut stream,
                200,
                cors,
                &serde_json::json!({
                    "os": std::env::consts::OS,
                    "capture_backend": cap.name(),
                    "monitors": monitors.into_iter().map(|m| serde_json::json!({
                        "id": m.id, "name": m.name, "width": m.width, "height": m.height,
                        "refresh_hz": m.refresh_hz, "is_primary": m.is_primary, "is_hdr": m.is_hdr
                    })).collect::<Vec<_>>(),
                    "encoders": encoders,
                    "audio_devices": audio_devices,
                    "bluetooth_warning": bt_warning,
                    "app_audio_supported": app_audio_supported(),
                }),
            )
        }
        ("POST", "/api/markers") => match serde_json::from_slice::<AddMarkerBody>(&body) {
            Ok(req) => match add_marker_to_clip(&clips_dir, &req) {
                Ok(markers) => write_json_response(
                    &mut stream,
                    200,
                    cors,
                    &serde_json::json!({ "ok": true, "markers": markers }),
                ),
                Err(e) => {
                    write_json_response(&mut stream, 400, cors, &serde_json::json!({ "error": e }))
                }
            },
            Err(e) => write_json_response(
                &mut stream,
                400,
                cors,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", "/api/trim") => {
            let Some(_guard) = ExportLockGuard::try_acquire(state) else {
                return write_json_response(
                    &mut stream,
                    409,
                    cors,
                    &serde_json::json!({ "error": "Another trim or share export is already running." }),
                );
            };
            state.export_job.reset();
            match serde_json::from_slice::<TrimBody>(&body) {
                Ok(req) => match run_lossless_trim(&clips_dir, &req, &state.export_job) {
                    Ok(val) => write_json_response(&mut stream, 200, cors, &val),
                    Err(e) => write_json_response(
                        &mut stream,
                        400,
                        cors,
                        &serde_json::json!({ "error": e }),
                    ),
                },
                Err(e) => write_json_response(
                    &mut stream,
                    400,
                    cors,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("POST", "/api/share") => {
            let Some(_guard) = ExportLockGuard::try_acquire(state) else {
                return write_json_response(
                    &mut stream,
                    409,
                    cors,
                    &serde_json::json!({ "error": "Another trim or share export is already running." }),
                );
            };
            state.export_job.reset();
            match serde_json::from_slice::<ShareBody>(&body) {
                Ok(req) => {
                    let Some(path) = safe_clip_path(&clips_dir, &req.file_name) else {
                        return write_json_response(
                            &mut stream,
                            400,
                            cors,
                            &serde_json::json!({ "error": "invalid clip filename" }),
                        );
                    };
                    let share = ShareRequest {
                        input_path: path,
                        target: req.target,
                        trim_start_ms: req.trim_start_ms,
                        trim_end_ms: req.trim_end_ms,
                        sdr_tonemap_for_web: req.sdr_tonemap_for_web,
                        copy_to_clipboard: true,
                    };
                    match execute_share(&share, &state.export_job) {
                        Ok(outcome) => write_json_response(&mut stream, 200, cors, &outcome),
                        Err(e) => write_json_response(
                            &mut stream,
                            500,
                            cors,
                            &serde_json::json!({ "error": e.to_string() }),
                        ),
                    }
                }
                Err(e) => write_json_response(
                    &mut stream,
                    400,
                    cors,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            }
        }
        ("GET", "/api/export") => write_json_response(
            &mut stream,
            200,
            cors,
            &serde_json::json!({
                "active": state.export_in_flight.load(Ordering::Acquire),
                "percent": state.export_job.percent(),
            }),
        ),
        ("POST", "/api/export/cancel") => {
            state.export_job.cancel();
            write_json_response(&mut stream, 200, cors, &serde_json::json!({ "ok": true }))
        }
        ("POST", "/api/reveal") => match serde_json::from_slice::<RevealBody>(&body) {
            Ok(req) => {
                let Some(path) = safe_clip_path(&clips_dir, &req.file_name) else {
                    return write_json_response(
                        &mut stream,
                        400,
                        cors,
                        &serde_json::json!({ "error": "invalid clip filename" }),
                    );
                };
                let _ = reveal_in_file_manager(&path);
                write_json_response(&mut stream, 200, cors, &serde_json::json!({ "ok": true }))
            }
            Err(e) => write_json_response(
                &mut stream,
                400,
                cors,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("DELETE", p) if p.starts_with("/api/clips/") => {
            let name = percent_decode(&p["/api/clips/".len()..]);
            let Some(path) = safe_clip_path(&clips_dir, &name) else {
                return write_json_response(
                    &mut stream,
                    400,
                    cors,
                    &serde_json::json!({ "error": "invalid clip filename" }),
                );
            };
            if let Err(err) = trash_or_delete_file(&path) {
                return write_json_response(
                    &mut stream,
                    500,
                    cors,
                    &serde_json::json!({ "error": err }),
                );
            }
            if let Some(sc) = own_sidecar(&path).filter(|sc| sc.exists()) {
                let _ = trash_or_delete_file(&sc);
            }
            write_json_response(&mut stream, 200, cors, &serde_json::json!({ "ok": true }))
        }
        (m, p) if (m == "GET" || m == "HEAD") && p.starts_with("/media/") => {
            let name = percent_decode(&p["/media/".len()..]);
            let Some(path) = safe_clip_path(&clips_dir, &name) else {
                return write_json_response(
                    &mut stream,
                    404,
                    cors,
                    &serde_json::json!({ "error": "not found" }),
                );
            };
            serve_media_range(
                &mut stream,
                &path,
                range_header.as_deref(),
                m == "HEAD",
                cors,
            )
        }
        _ => write_json_response(
            &mut stream,
            404,
            cors,
            &serde_json::json!({ "error": "endpoint not found" }),
        ),
    }
}

/// Recording a single app needs Windows 11 or macOS.
fn app_audio_supported() -> bool {
    #[cfg(target_os = "windows")]
    {
        qlen_audio::win::wasapi::supports_process_loopback_os_build()
    }
    #[cfg(not(target_os = "windows"))]
    {
        cfg!(target_os = "macos")
    }
}

/// Refuses settings that would only fail later, during a recording. The text is for the user.
fn check_changed_settings(old: &AppConfig, new: &AppConfig) -> Result<(), String> {
    if new.hotkeys != old.hotkeys {
        let hk = &new.hotkeys;
        qlen_hotkey::check_hotkeys([&hk.save_replay, &hk.toggle_record, &hk.add_bookmark])?;
    }
    match &new.output_dir {
        Some(dir) if new.output_dir != old.output_dir => {
            if !dir.is_absolute() {
                return Err("Enter the full path of the clips folder".to_string());
            }
            let probe = dir.join(".qlen-write-test");
            fs::create_dir_all(dir)
                .and_then(|()| File::create(&probe).map(drop))
                .map_err(|e| format!("Cannot save clips in this folder: {e}"))?;
            let _ = fs::remove_file(&probe);
            Ok(())
        }
        _ => Ok(()),
    }
}

fn read_capped_line<R: BufRead>(
    reader: &mut R,
    out: &mut String,
    max_bytes: usize,
) -> std::io::Result<usize> {
    let mut total = 0usize;
    let mut buf = Vec::with_capacity(128);
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            break;
        }
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = (pos + 1).min(max_bytes.saturating_sub(total));
            buf.extend_from_slice(&available[..take]);
            reader.consume(pos + 1);
            total += take;
            break;
        }
        let take = available.len().min(max_bytes.saturating_sub(total));
        buf.extend_from_slice(&available[..take]);
        let avail_len = available.len();
        reader.consume(avail_len);
        total += take;
        if total >= max_bytes {
            break;
        }
    }
    *out = String::from_utf8_lossy(&buf).into_owned();
    Ok(total)
}

fn cors_header_line(cors: Option<&str>) -> String {
    match cors {
        Some(origin) => format!("Access-Control-Allow-Origin: {origin}\r\nVary: Origin\r\n"),
        None => String::new(),
    }
}

fn serve_media_range(
    stream: &mut TcpStream,
    path: &Path,
    range_header: Option<&str>,
    head_only: bool,
    cors: Option<&str>,
) -> std::io::Result<()> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return write_json_response(
                stream,
                404,
                cors,
                &serde_json::json!({ "error": "not found" }),
            );
        }
    };
    let total_len = file.metadata()?.len();
    let content_type = match path.extension().and_then(|e| e.to_str()) {
        Some("gif") => "image/gif",
        _ => "video/mp4",
    };
    let cors_hdr = cors_header_line(cors);

    if let Some(rh) = range_header.and_then(|r| r.strip_prefix("bytes=")) {
        let first_spec = rh.split(',').next().unwrap_or("").trim();
        if let Some((start_s, end_s)) = first_spec.split_once('-') {
            let start_s = start_s.trim();
            let end_s = end_s.trim();
            let parsed_range: Option<(u64, u64)> = if total_len == 0 {
                None
            } else if start_s.is_empty() {
                // Suffix byte range: `bytes=-N` -> last N bytes.
                end_s.parse::<u64>().ok().and_then(|suffix| {
                    if suffix == 0 {
                        None
                    } else {
                        let start = total_len.saturating_sub(suffix);
                        Some((start, total_len - 1))
                    }
                })
            } else if end_s.is_empty() {
                start_s.parse::<u64>().ok().and_then(|start| {
                    if start < total_len {
                        let max_end = start
                            .saturating_add(MAX_OPEN_RANGE_CHUNK_BYTES.saturating_sub(1))
                            .min(total_len - 1);
                        Some((start, max_end))
                    } else {
                        None
                    }
                })
            } else {
                match (start_s.parse::<u64>(), end_s.parse::<u64>()) {
                    (Ok(start), Ok(end)) if start <= end && start < total_len => {
                        Some((start, end.min(total_len - 1)))
                    }
                    _ => None,
                }
            };

            if let Some((start, end)) = parsed_range {
                let chunk_len = (end - start) + 1;
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nContent-Length: {chunk_len}\r\n{cors_hdr}Connection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                if !head_only {
                    file.seek(SeekFrom::Start(start))?;
                    copy_exact_bytes(&mut file, stream, chunk_len)?;
                }
                stream.flush()?;
                return Ok(());
            } else {
                let header = format!(
                    "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total_len}\r\nContent-Length: 0\r\n{cors_hdr}Connection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                stream.flush()?;
                return Ok(());
            }
        }
    }

    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Length: {total_len}\r\n{cors_hdr}Connection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes())?;
    if !head_only {
        copy_exact_bytes(&mut file, stream, total_len)?;
    }
    stream.flush()?;
    Ok(())
}

fn copy_exact_bytes<R: Read, W: Write>(
    reader: &mut R,
    writer: &mut W,
    mut remaining: u64,
) -> std::io::Result<()> {
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        let take = (remaining as usize).min(buf.len());
        let n = reader.read(&mut buf[..take])?;
        if n == 0 {
            break;
        }
        writer.write_all(&buf[..n])?;
        remaining -= n as u64;
    }
    Ok(())
}

fn read_recent_log_tail(max_lines: usize) -> String {
    let log_path = {
        #[cfg(target_os = "windows")]
        {
            qlen_core::default_local_data_dir().join("qlen.log")
        }
        #[cfg(target_os = "macos")]
        {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir)
                .join("Library")
                .join("Logs")
                .join("Qlen")
                .join("qlen.log")
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            std::env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
                })
                .unwrap_or_else(std::env::temp_dir)
                .join("qlen")
                .join("qlen.log")
        }
    };
    let Ok(content) = fs::read_to_string(&log_path) else {
        return "(no log file yet)".to_string();
    };
    let lines: Vec<&str> = content.lines().collect();
    let start = lines.len().saturating_sub(max_lines);
    lines[start..].join("\n")
}

/// Redacts local OS usernames and session auth tokens so testers can paste diagnostics safely.
pub(crate) fn redact_diagnostics_text(input: &str) -> String {
    let mut out = input.to_string();
    for prefix in [r"C:\Users\", r"c:\users\", "/Users/", "/home/"] {
        let mut search_from = 0;
        while let Some(rel_idx) = out[search_from..].find(prefix) {
            let start = search_from + rel_idx + prefix.len();
            let sep = if prefix.contains('\\') { '\\' } else { '/' };
            let end = out[start..]
                .find(|c: char| c == sep || c.is_whitespace() || c == '"' || c == '\'')
                .map(|i| start + i)
                .unwrap_or(out.len());
            if end > start && &out[start..end] != "<user>" {
                out.replace_range(start..end, "<user>");
                search_from = start + "<user>".len();
            } else {
                search_from = end;
            }
        }
    }
    for key in ["Bearer ", "token="] {
        let mut search_from = 0;
        while let Some(rel_idx) = out[search_from..].find(key) {
            let start = search_from + rel_idx + key.len();
            let end = out[start..]
                .find(|c: char| c.is_whitespace() || c == '&' || c == '"' || c == '\'')
                .map(|i| start + i)
                .unwrap_or(out.len());
            if end > start {
                out.replace_range(start..end, "<redacted>");
                search_from = start + "<redacted>".len();
            } else {
                search_from = end;
            }
        }
    }
    out
}

/// What this PC can encode with. The check starts the graphics driver's encoders, so it is not
/// repeated once it found any: that could disturb a running recording.
fn video_encoders() -> Vec<EncoderCapability> {
    static FOUND: Mutex<Vec<EncoderCapability>> = Mutex::new(Vec::new());
    let mut found = FOUND.lock();
    if found.is_empty() {
        *found = default_encode_backend()
            .probe_capabilities()
            .unwrap_or_default();
    }
    found.clone()
}

fn build_redacted_diagnostics_report(state: &HttpState) -> String {
    let st = state.runtime.live_status();
    let cfg = state.config.lock().clone();
    let cap = default_capture_backend();
    let aud = default_audio_backend();
    let monitors = cap.enumerate_monitors().unwrap_or_default();
    let encoders = video_encoders();
    let audio_devs = aud.list_devices().unwrap_or_default();

    let mut lines = Vec::new();
    lines.push(format!(
        "Qlen Diagnostics v{} ({} {})",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH
    ));
    lines.push(format!(
        "State: {:?} | Active Encoder: {} | Dims: {:?}",
        st.state,
        st.encoder_name.as_deref().unwrap_or("none"),
        st.capture_dimensions
    ));
    if let Some(err) = &st.last_error {
        lines.push(format!("Last Error: {err}"));
    }
    lines.push(format!(
        "Config: codec={:?} fps={} bitrate={}kbps hdr={:?} replay={}({}s) hud={}",
        cfg.video_codec,
        cfg.fps,
        cfg.video_bitrate_kbps,
        cfg.hdr_mode,
        cfg.instant_replay_enabled,
        cfg.replay_duration_secs,
        cfg.show_hud_pill
    ));
    lines.push(format!("Monitors ({}):", monitors.len()));
    for m in monitors {
        lines.push(format!(
            "  - {} [{}x{} @ {}Hz primary={} hdr={}]",
            m.name, m.width, m.height, m.refresh_hz, m.is_primary, m.is_hdr
        ));
    }
    lines.push(format!("Encoders ({}):", encoders.len()));
    for e in encoders {
        lines.push(format!(
            "  - {:?}: {} (vendor={}, hw={}, zero_copy={})",
            e.codec, e.display_name, e.vendor, e.hardware_accelerated, e.zero_copy_gpu
        ));
    }
    lines.push(format!("Audio Devices ({}):", audio_devs.len()));
    for d in &audio_devs {
        let kind = if d.is_input { "MIC" } else { "OUT" };
        lines.push(format!(
            "  - [{kind}] {} ({}Hz, {}ch, bt={}, default={})",
            d.name, d.native_sample_rate_hz, d.native_channels, d.is_bluetooth, d.is_default
        ));
    }
    if let Some(bt_warn) = aud.bluetooth_headset_warning(&audio_devs) {
        lines.push(format!("Bluetooth Warning: {bt_warn}"));
    }
    lines.push("--- Recent Log (last 40 lines) ---".to_string());
    lines.push(read_recent_log_tail(40));

    redact_diagnostics_text(&lines.join("\n"))
}

fn scan_clips_dir(
    dir: &Path,
    active_output_path: Option<&str>,
    known: &mut LibraryCache,
) -> Vec<ClipListItem> {
    let active_file_name = active_output_path
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str());
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    let files: HashMap<String, fs::Metadata> = entries
        .flatten()
        .filter_map(|e| Some((e.file_name().into_string().ok()?, e.metadata().ok()?)))
        .collect();
    known.retain(|name, _| files.contains_key(name));
    for (file_name, meta) in &files {
        let path = dir.join(file_name);
        let is_gif = match path.extension().and_then(|e| e.to_str()) {
            Some("mp4") => false,
            Some("gif") => true,
            _ => continue,
        };
        // Skip the actively-recording fMP4 until recording stops and it is finalized.
        if active_file_name.is_some_and(|active| active.eq_ignore_ascii_case(file_name)) {
            continue;
        }
        let sidecar = sidecar_path_for_clip(&path);
        let sidecar = sidecar
            .file_name()
            .and_then(|name| files.get(name.to_str()?));
        let version = (
            meta.len(),
            meta.modified().ok(),
            sidecar.and_then(|m| m.modified().ok()),
        );
        if let Some((_, item)) = known.get(file_name).filter(|(v, _)| *v == version) {
            out.push(item.clone());
            continue;
        }
        let modified_unix_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        // A GIF shares its name with the clip it came from, so that clip's sidecar is not its own.
        let sc = if is_gif {
            None
        } else {
            load_or_probe_sidecar(&path).ok()
        };
        // Another program may hold the file right now.
        let is_final = is_gif || sc.is_some();
        let sc = sc.unwrap_or_else(|| {
            ClipSidecar::new(
                file_name.clone(),
                0,
                0,
                0,
                0,
                0,
                1,
                VideoCodec::H264,
                CaptureModeKind::Display,
                None,
            )
        });
        let is_clip = file_name.contains("_clip")
            || (!file_name.contains("_rec") && sc.duration_ms > 0 && sc.duration_ms <= 180_000);
        let item = ClipListItem {
            title: sc
                .source_title
                .unwrap_or_else(|| file_name.trim_end_matches(".mp4").to_string()),
            file_name: file_name.clone(),
            size_bytes: meta.len(),
            modified_unix_ms,
            duration_ms: sc.duration_ms,
            width: sc.width,
            height: sc.height,
            fps: sc.fps_num / sc.fps_den.max(1),
            audio_tracks: if is_gif { 0 } else { sc.audio_tracks },
            audio_track_names: sc.audio_track_names,
            capture_mode: sc.capture_mode,
            is_clip,
            markers: sc.markers,
        };
        if is_final {
            known.insert(file_name.clone(), (version, item.clone()));
        }
        out.push(item);
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.modified_unix_ms));
    out
}

fn add_marker_to_clip(dir: &Path, req: &AddMarkerBody) -> Result<Vec<TimelineMarker>, String> {
    let path = safe_clip_path(dir, &req.file_name).ok_or_else(|| "invalid filename".to_string())?;
    let sc_path = sidecar_path_for_clip(&path);
    let mut sc = load_or_probe_sidecar(&path).map_err(|e| e.to_string())?;
    sc.add_marker(req.t_ms, MarkerKind::Manual, req.label.clone());
    sc.save_atomic(&sc_path).map_err(|e| e.to_string())?;
    Ok(sc.markers)
}

fn run_lossless_trim(
    dir: &Path,
    req: &TrimBody,
    job: &ExportJob,
) -> Result<serde_json::Value, String> {
    let src = safe_clip_path(dir, &req.file_name).ok_or_else(|| "invalid filename".to_string())?;
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let dst = unique_sibling_path(dir, stem, "_trim", "mp4");
    let (rep, sc) =
        trim_clip(&src, &dst, req.start_ms, req.end_ms, job).map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "ok": true,
        "file_name": sc.clip_file,
        "duration_ms": rep.duration_ms,
        "bytes_written": rep.bytes_written,
    }))
}

fn safe_clip_path(dir: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty()
        || name.contains("..")
        || name.contains('/')
        || name.contains('\\')
        || name.contains('\0')
    {
        return None;
    }
    let lower = name.to_ascii_lowercase();
    let allowed_ext =
        lower.ends_with(".mp4") || lower.ends_with(".qlen.json") || lower.ends_with(".gif");
    if !allowed_ext {
        return None;
    }
    let canon_dir = fs::canonicalize(dir).ok()?;
    let canon_file = fs::canonicalize(dir.join(name)).ok()?;
    if canon_file.starts_with(&canon_dir) && canon_file.is_file() {
        Some(canon_file)
    } else {
        None
    }
}

/// A GIF has no sidecar. The one with its name belongs to the clip it was made from.
fn own_sidecar(clip: &Path) -> Option<PathBuf> {
    let ext = clip.extension()?;
    (!ext.eq_ignore_ascii_case("gif")).then(|| sidecar_path_for_clip(clip))
}

fn trash_or_delete_file(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        // Retry Recycle Bin briefly in case WebView2/Media Foundation just released the file handle.
        for delay_ms in [0u64, 50, 100, 150, 200] {
            if delay_ms > 0 {
                thread::sleep(Duration::from_millis(delay_ms));
            }
            if send_to_windows_recycle_bin(path) && !path.exists() {
                return Ok(());
            }
        }
    }
    delete_with_retry(path)
}

#[cfg(target_os = "windows")]
fn send_to_windows_recycle_bin(path: &Path) -> bool {
    use windows::core::PCWSTR;
    use windows::Win32::UI::Shell::{
        SHFileOperationW, FOF_ALLOWUNDO, FOF_NOCONFIRMATION, FOF_NOERRORUI, FOF_SILENT, FO_DELETE,
        SHFILEOPSTRUCTW,
    };

    // Strip extended-length `\\?\` prefix returned by `fs::canonicalize`, as SHFileOperationW
    // expects standard Win32 double-null-terminated paths.
    let raw = path.to_string_lossy();
    let clean = raw.strip_prefix(r"\\?\").unwrap_or(&raw);
    let mut wide: Vec<u16> = clean.encode_utf16().collect();
    wide.push(0);
    wide.push(0);

    let mut op = SHFILEOPSTRUCTW {
        wFunc: FO_DELETE,
        pFrom: PCWSTR(wide.as_ptr()),
        fFlags: (FOF_ALLOWUNDO.0 | FOF_NOCONFIRMATION.0 | FOF_SILENT.0 | FOF_NOERRORUI.0) as u16,
        ..Default::default()
    };
    unsafe { SHFileOperationW(&mut op) == 0 && !op.fAnyOperationsAborted.as_bool() }
}

fn delete_with_retry(path: &Path) -> Result<(), String> {
    let mut last_err = String::new();
    for attempt in 0..5u32 {
        match fs::remove_file(path) {
            Ok(()) => return Ok(()),
            Err(_) if !path.exists() => return Ok(()),
            Err(e) => last_err = e.to_string(),
        }
        thread::sleep(Duration::from_millis(50 * u64::from(attempt + 1)));
    }
    if path.exists() {
        Err(format!("failed to delete {}: {last_err}", path.display()))
    } else {
        Ok(())
    }
}

fn write_cors_preflight(stream: &mut TcpStream, cors: Option<&str>) -> std::io::Result<()> {
    let cors_hdr = cors_header_line(cors);
    let resp = format!(
        "HTTP/1.1 204 No Content\r\n{cors_hdr}Access-Control-Allow-Methods: GET, HEAD, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-Qlen-Token, Range\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_json_response<T: Serialize>(
    stream: &mut TcpStream,
    status: u16,
    cors: Option<&str>,
    body: &T,
) -> std::io::Result<()> {
    let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        413 => "Payload Too Large",
        416 => "Range Not Satisfiable",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Internal Server Error",
    };
    let cors_hdr = cors_header_line(cors);
    let hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{cors_hdr}Connection: close\r\n\r\n",
        json.len()
    );
    stream.write_all(hdr.as_bytes())?;
    stream.write_all(&json)?;
    stream.flush()
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3]) {
                if let Ok(v) = u8::from_str_radix(hex, 16) {
                    out.push(v);
                    i += 3;
                    continue;
                }
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use qlen_core::{
        write_fast_start_mp4_to_path, BitstreamFormat, EncodedPacket, MediaKind, VideoTrackConfig,
    };
    use tempfile::tempdir;

    fn http_get(port: u16, req: &str) -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).expect("connect http");
        s.write_all(req.as_bytes()).expect("write req");
        let mut resp = Vec::new();
        let _ = s.read_to_end(&mut resp);
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[test]
    fn deleting_a_gif_leaves_the_sidecar_of_its_clip() {
        let sidecar = |name: &str| own_sidecar(Path::new(name));
        assert_eq!(sidecar("a.gif"), None);
        assert_eq!(sidecar("a.GIF"), None);
        assert_eq!(sidecar("a.mp4"), Some(PathBuf::from("a.qlen.json")));
    }

    #[test]
    fn loopback_http_enforces_token_cors_and_serves_206_range_and_416() {
        let dir = tempdir().expect("tempdir");
        let mp4 = dir.path().join("demo.mp4");
        let idr = vec![
            0, 0, 0, 1, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0, 0, 0, 1, 0x68, 0xEE, 0x3C, 0xB0, 0,
            0, 0, 1, 0x65, 0x88, 0x84, 0x21,
        ];
        let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
        write_fast_start_mp4_to_path(
            &mp4,
            &vcfg,
            &[],
            &[EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us: 0,
                dts_us: 0,
                duration_us: 16_667,
                is_keyframe: true,
                format: BitstreamFormat::AnnexB,
                data: Bytes::from(idr),
            }],
        )
        .expect("mux");

        let cfg = Arc::new(Mutex::new(AppConfig::default()));
        let rt = DaemonRuntime::new(Arc::clone(&cfg), dir.path().to_path_buf());
        let srv = LoopbackHttpServer::start_with_runtime(
            "secret-tok".into(),
            dir.path().join("config.json"),
            Arc::clone(&cfg),
            Arc::new(rt),
        )
        .expect("start http");

        // 1. Unauthorized request rejected, remote Origin NOT echoed!
        let unauth = http_get(
            srv.port,
            "GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: https://evil.example\r\n\r\n",
        );
        assert!(unauth.starts_with("HTTP/1.1 401"));
        assert!(!unauth.contains("Access-Control-Allow-Origin"));

        // 2. Authorized request with localhost origin succeeds & returns clip.
        let clips = http_get(
            srv.port,
            "GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\nOrigin: http://127.0.0.1\r\nAuthorization: Bearer secret-tok\r\n\r\n",
        );
        assert!(clips.starts_with("HTTP/1.1 200"));
        assert!(clips.contains("Access-Control-Allow-Origin: http://127.0.0.1"));
        assert!(clips.contains("demo.mp4"));

        // The window reloads the library when this time changes. It follows the chosen folder, and
        // goes back to the default one when the user clears it.
        let library_time = || {
            let status = http_get(
                srv.port,
                "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer secret-tok\r\n\r\n",
            );
            let (_, rest) = status.split_once("library_changed_ms\":").expect("time");
            rest.split(',').next().expect("value").to_string()
        };
        let default_time = library_time();
        assert_ne!(default_time, "null");
        cfg.lock().output_dir = Some(dir.path().join("no-such-folder"));
        assert_eq!(library_time(), "null");
        cfg.lock().output_dir = None;
        assert_eq!(library_time(), default_time);

        // 3. Range 206 + suffix range + 416 out-of-bounds + HEAD.
        let range = http_get(
            srv.port,
            "GET /media/demo.mp4?token=secret-tok HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-15\r\n\r\n",
        );
        assert!(range.starts_with("HTTP/1.1 206 Partial Content"));
        assert!(range.contains("Content-Length: 16"));

        let suffix = http_get(
            srv.port,
            "GET /media/demo.mp4?token=secret-tok HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=-8\r\n\r\n",
        );
        assert!(suffix.starts_with("HTTP/1.1 206 Partial Content"));
        assert!(suffix.contains("Content-Length: 8"));

        let oob = http_get(
            srv.port,
            "GET /media/demo.mp4?token=secret-tok HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=999999-1000000\r\n\r\n",
        );
        assert!(oob.starts_with("HTTP/1.1 416 Range Not Satisfiable"));

        let head = http_get(
            srv.port,
            "HEAD /media/demo.mp4?token=secret-tok HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(head.starts_with("HTTP/1.1 200 OK"));

        // 4. Same-origin UI HTML endpoint requires token and returns embedded app.
        let unauth_ui = http_get(srv.port, "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
        assert!(unauth_ui.starts_with("HTTP/1.1 401"));
        let auth_ui = http_get(
            srv.port,
            "GET /?token=secret-tok&view=library HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(auth_ui.starts_with("HTTP/1.1 200 OK"));
        assert!(auth_ui.contains("text/html; charset=utf-8"));
        assert!(auth_ui.contains(&format!("http://127.0.0.1:{}", srv.port)));

        // 5. `_rec.mp4` recordings are classified as recordings (`is_clip = false`), not clips.
        let rec_mp4 = dir.path().join("Qlen_12345_rec.mp4");
        fs::copy(&mp4, &rec_mp4).expect("copy rec");
        let mut known = LibraryCache::new();
        let mut rec_item = || {
            scan_clips_dir(dir.path(), None, &mut known)
                .into_iter()
                .find(|c| c.file_name == "Qlen_12345_rec.mp4")
        };
        assert!(!rec_item().expect("rec listed").is_clip);

        // 6. The second look comes from memory, but never misses a change.
        let mark = AddMarkerBody {
            file_name: "Qlen_12345_rec.mp4".into(),
            t_ms: 1,
            label: None,
        };
        add_marker_to_clip(dir.path(), &mark).expect("mark");
        assert_eq!(rec_item().expect("rec listed").markers.len(), 1);
        fs::remove_file(&rec_mp4).expect("delete");
        assert!(rec_item().is_none());
    }

    #[test]
    fn cors_origin_parser_rejects_prefix_spoofing_and_accepts_strict_loopback() {
        assert_eq!(allowed_cors_origin(Some("null")), Some("null"));
        assert_eq!(
            allowed_cors_origin(Some("http://127.0.0.1")),
            Some("http://127.0.0.1")
        );
        assert_eq!(
            allowed_cors_origin(Some("http://127.0.0.1:45678")),
            Some("http://127.0.0.1:45678")
        );
        assert_eq!(
            allowed_cors_origin(Some("http://localhost:3000")),
            Some("http://localhost:3000")
        );
        assert_eq!(
            allowed_cors_origin(Some("https://wry.localhost")),
            Some("https://wry.localhost")
        );
        assert_eq!(
            allowed_cors_origin(Some("https://tauri.localhost")),
            Some("https://tauri.localhost")
        );

        // Must strictly reject prefix bypass / userinfo / path / evil subdomains!
        assert_eq!(allowed_cors_origin(Some("http://localhost.evil.com")), None);
        assert_eq!(
            allowed_cors_origin(Some("http://127.0.0.1.attacker.com")),
            None
        );
        assert_eq!(
            allowed_cors_origin(Some("http://127.0.0.1.attacker.com:8080")),
            None
        );
        assert_eq!(
            allowed_cors_origin(Some("http://localhost:80@evil.com")),
            None
        );
        assert_eq!(allowed_cors_origin(Some("http://localhost/evil")), None);
        assert_eq!(allowed_cors_origin(Some("https://127.0.0.1")), None);
        assert_eq!(allowed_cors_origin(Some("http://127.0.0.1:99999")), None);
    }

    #[test]
    fn settings_that_cannot_work_are_refused() {
        let dir = tempfile::tempdir().expect("tempdir");
        let old = AppConfig::default();
        let with_dir = |d: PathBuf| AppConfig {
            output_dir: Some(d),
            ..AppConfig::default()
        };
        let good = dir.path().join("new").join("clips");
        assert_eq!(
            check_changed_settings(&old, &with_dir(good.clone())),
            Ok(())
        );
        assert_eq!(fs::read_dir(&good).expect("created").count(), 0);
        assert!(check_changed_settings(&old, &with_dir("clips".into())).is_err());
        let file = dir.path().join("file");
        fs::write(&file, b"x").expect("write");
        assert!(check_changed_settings(&old, &with_dir(file.clone())).is_err());
        // An unplugged drive must not block other changes.
        assert!(check_changed_settings(&with_dir(file.clone()), &with_dir(file)).is_ok());

        let mut twice = AppConfig::default();
        twice.hotkeys.add_bookmark = twice.hotkeys.toggle_record.clone();
        assert!(check_changed_settings(&old, &twice).is_err());
        assert!(check_changed_settings(&twice, &twice).is_ok());
    }

    #[test]
    fn diagnostics_redacts_usernames_and_tokens() {
        let raw = r"path=C:\Users\Alice\Videos\Qlen\a.mp4 Authorization: Bearer secret123 ?token=tok999 /home/bob/qlen";
        let clean = redact_diagnostics_text(raw);
        assert!(!clean.contains("Alice"));
        assert!(!clean.contains("secret123"));
        assert!(!clean.contains("tok999"));
        assert!(!clean.contains("bob"));
        assert!(clean.contains(r"C:\Users\<user>\Videos\Qlen\a.mp4"));
        assert!(clean.contains("Bearer <redacted>"));
        assert!(clean.contains("token=<redacted>"));
        assert!(clean.contains("/home/<user>/qlen"));
    }
}
