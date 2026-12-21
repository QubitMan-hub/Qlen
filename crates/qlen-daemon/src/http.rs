use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, UNIX_EPOCH};

use parking_lot::Mutex;
use qlen_audio::default_backend as default_audio_backend;
use qlen_capture::default_backend as default_capture_backend;
use qlen_core::{
    check_github_release, download_verify_and_apply_update, save_config_atomic,
    sidecar_path_for_clip, AppConfig, CaptureModeKind, ClipSidecar, MarkerKind, TimelineMarker,
    VideoCodec, DEFAULT_GITHUB_REPO,
};
use qlen_encode::default_backend as default_encode_backend;
use qlen_export::{
    execute_share, lossless_trim_mp4, reveal_in_file_manager, ShareRequest, ShareTarget,
};
use serde::{Deserialize, Serialize};
use tracing::warn;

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

fn default_true() -> bool {
    true
}

/// Pure-Rust loopback-only (`127.0.0.1:0`) authenticated HTTP/1.1 + Range API server
/// powering `qlen-ui-shell` with zero external web frameworks and 0.00% CPU when idle.
pub struct LoopbackHttpServer {
    pub port: u16,
    stop_flag: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl LoopbackHttpServer {
    pub fn start(
        token: String,
        clips_dir: PathBuf,
        config_path: PathBuf,
        config: Arc<Mutex<AppConfig>>,
    ) -> std::io::Result<Self> {
        let _ = fs::create_dir_all(&clips_dir);
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();

        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop_flag);
        let state = Arc::new(HttpState {
            token,
            clips_dir,
            config_path,
            config,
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
                        Ok(stream) => {
                            let st = Arc::clone(&state);
                            thread::spawn(move || {
                                let _ = handle_http_client(stream, &st);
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
        // Unblock blocking accept() immediately via loopback wake connection.
        let _ = TcpStream::connect_timeout(
            &std::net::SocketAddr::from(([127, 0, 0, 1], self.port)),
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
    token: String,
    clips_dir: PathBuf,
    config_path: PathBuf,
    config: Arc<Mutex<AppConfig>>,
}

fn handle_http_client(mut stream: TcpStream, state: &HttpState) -> std::io::Result<()> {
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(15)));

    let mut reader = BufReader::new(stream.try_clone()?);
    let mut req_line = String::new();
    if reader.read_line(&mut req_line)? == 0 {
        return Ok(());
    }
    let parts: Vec<&str> = req_line.split_whitespace().collect();
    if parts.len() < 2 {
        return write_json_response(
            &mut stream,
            400,
            &serde_json::json!({ "error": "bad request" }),
        );
    }
    let method = parts[0];
    let raw_target = parts[1];

    let mut content_length: usize = 0;
    let mut auth_header = String::new();
    let mut range_header: Option<String> = None;

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line)?;
        if n == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim();
            match key.as_str() {
                "content-length" => content_length = val.parse().unwrap_or(0).min(4 * 1024 * 1024),
                "authorization" => auth_header = val.to_string(),
                "x-qlen-token" => auth_header = format!("Bearer {val}"),
                "range" => range_header = Some(val.to_string()),
                _ => {}
            }
        }
    }

    if method == "OPTIONS" {
        return write_cors_preflight(&mut stream);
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
            &serde_json::json!({ "error": "unauthorized" }),
        );
    }

    let mut body = vec![0u8; content_length];
    if content_length > 0 {
        reader.read_exact(&mut body)?;
    }

    match (method, path) {
        ("GET", "/api/clips") => {
            let clips = scan_clips_dir(&state.clips_dir);
            let total_bytes: u64 = clips.iter().map(|c| c.size_bytes).sum();
            let max_gb = state.config.lock().retention_max_gb;
            write_json_response(
                &mut stream,
                200,
                &serde_json::json!({
                    "clips_dir": state.clips_dir,
                    "total_bytes": total_bytes,
                    "retention_max_gb": max_gb,
                    "clips": clips,
                }),
            )
        }
        ("GET", "/api/config") => {
            let cfg = state.config.lock().clone();
            write_json_response(&mut stream, 200, &cfg)
        }
        ("POST", "/api/config") => match serde_json::from_slice::<AppConfig>(&body) {
            Ok(new_cfg) => {
                if let Err(e) = save_config_atomic(&state.config_path, &new_cfg) {
                    return write_json_response(
                        &mut stream,
                        500,
                        &serde_json::json!({ "error": e.to_string() }),
                    );
                }
                *state.config.lock() = new_cfg.clone();
                write_json_response(&mut stream, 200, &new_cfg)
            }
            Err(e) => write_json_response(
                &mut stream,
                400,
                &serde_json::json!({ "error": format!("invalid config JSON: {e}") }),
            ),
        },
        ("GET", "/api/update/check") => {
            match check_github_release(DEFAULT_GITHUB_REPO, env!("CARGO_PKG_VERSION")) {
                Ok(report) => write_json_response(&mut stream, 200, &report),
                Err(e) => write_json_response(
                    &mut stream,
                    200,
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
            Ok(exe) => match download_verify_and_apply_update(
                DEFAULT_GITHUB_REPO,
                env!("CARGO_PKG_VERSION"),
                &exe,
                &[],
            ) {
                Ok(report) => {
                    let res = write_json_response(&mut stream, 200, &report);
                    if report.relaunched {
                        // Exit old process cleanly after the new binary is running.
                        thread::spawn(|| {
                            thread::sleep(Duration::from_millis(350));
                            std::process::exit(0);
                        });
                    }
                    res
                }
                Err(e) => write_json_response(
                    &mut stream,
                    500,
                    &serde_json::json!({ "error": e.to_string() }),
                ),
            },
            Err(e) => write_json_response(
                &mut stream,
                500,
                &serde_json::json!({ "error": format!("cannot locate current executable: {e}") }),
            ),
        },
        ("GET", "/api/probe") => {
            let cap = default_capture_backend();
            let enc = default_encode_backend();
            let aud = default_audio_backend();
            let monitors = cap.enumerate_monitors().unwrap_or_default();
            let encoders = enc.probe_capabilities().unwrap_or_default();
            let audio_devices = aud.list_devices().unwrap_or_default();
            let bt_warning = aud.bluetooth_headset_warning();
            write_json_response(
                &mut stream,
                200,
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
                }),
            )
        }
        ("POST", "/api/markers") => match serde_json::from_slice::<AddMarkerBody>(&body) {
            Ok(req) => match add_marker_to_clip(&state.clips_dir, &req) {
                Ok(markers) => write_json_response(
                    &mut stream,
                    200,
                    &serde_json::json!({ "ok": true, "markers": markers }),
                ),
                Err(e) => write_json_response(&mut stream, 400, &serde_json::json!({ "error": e })),
            },
            Err(e) => write_json_response(
                &mut stream,
                400,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", "/api/trim") => match serde_json::from_slice::<TrimBody>(&body) {
            Ok(req) => match run_lossless_trim(&state.clips_dir, &req) {
                Ok(val) => write_json_response(&mut stream, 200, &val),
                Err(e) => write_json_response(&mut stream, 400, &serde_json::json!({ "error": e })),
            },
            Err(e) => write_json_response(
                &mut stream,
                400,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", "/api/share") => match serde_json::from_slice::<ShareBody>(&body) {
            Ok(req) => {
                let Some(path) = safe_clip_path(&state.clips_dir, &req.file_name) else {
                    return write_json_response(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": "invalid clip filename" }),
                    );
                };
                match execute_share(&ShareRequest {
                    input_path: path,
                    target: req.target,
                    trim_start_ms: req.trim_start_ms,
                    trim_end_ms: req.trim_end_ms,
                    sdr_tonemap_for_web: req.sdr_tonemap_for_web,
                    copy_to_clipboard: true,
                }) {
                    Ok(outcome) => write_json_response(&mut stream, 200, &outcome),
                    Err(e) => write_json_response(
                        &mut stream,
                        500,
                        &serde_json::json!({ "error": e.to_string() }),
                    ),
                }
            }
            Err(e) => write_json_response(
                &mut stream,
                400,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("POST", "/api/reveal") => match serde_json::from_slice::<RevealBody>(&body) {
            Ok(req) => {
                let Some(path) = safe_clip_path(&state.clips_dir, &req.file_name) else {
                    return write_json_response(
                        &mut stream,
                        400,
                        &serde_json::json!({ "error": "invalid clip filename" }),
                    );
                };
                let _ = reveal_in_file_manager(&path);
                write_json_response(&mut stream, 200, &serde_json::json!({ "ok": true }))
            }
            Err(e) => write_json_response(
                &mut stream,
                400,
                &serde_json::json!({ "error": e.to_string() }),
            ),
        },
        ("DELETE", p) if p.starts_with("/api/clips/") => {
            let name = percent_decode(&p["/api/clips/".len()..]);
            let Some(path) = safe_clip_path(&state.clips_dir, &name) else {
                return write_json_response(
                    &mut stream,
                    400,
                    &serde_json::json!({ "error": "invalid clip filename" }),
                );
            };
            // Lesson #26: retry delete cleanly and never leave orphaned sidecar files.
            delete_with_retry(&path);
            let sc = sidecar_path_for_clip(&path);
            if sc.exists() {
                delete_with_retry(&sc);
            }
            write_json_response(&mut stream, 200, &serde_json::json!({ "ok": true }))
        }
        ("GET", p) if p.starts_with("/media/") => {
            let name = percent_decode(&p["/media/".len()..]);
            let Some(path) = safe_clip_path(&state.clips_dir, &name) else {
                return write_json_response(
                    &mut stream,
                    404,
                    &serde_json::json!({ "error": "not found" }),
                );
            };
            serve_media_range(&mut stream, &path, range_header.as_deref())
        }
        _ => write_json_response(
            &mut stream,
            404,
            &serde_json::json!({ "error": "endpoint not found" }),
        ),
    }
}

fn serve_media_range(
    stream: &mut TcpStream,
    path: &Path,
    range_header: Option<&str>,
) -> std::io::Result<()> {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => {
            return write_json_response(stream, 404, &serde_json::json!({ "error": "not found" }));
        }
    };
    let total_len = file.metadata()?.len();
    let content_type = match path.extension().and_then(|e| e.to_str()) {
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        _ => "video/mp4",
    };

    if let Some(rh) = range_header.and_then(|r| r.strip_prefix("bytes=")) {
        if let Some((start_s, end_s)) = rh.split_once('-') {
            let start = start_s.trim().parse::<u64>().unwrap_or(0);
            let end = if end_s.trim().is_empty() {
                total_len.saturating_sub(1)
            } else {
                end_s
                    .trim()
                    .parse::<u64>()
                    .unwrap_or(total_len.saturating_sub(1))
                    .min(total_len.saturating_sub(1))
            };
            if start <= end && start < total_len {
                let chunk_len = (end - start) + 1;
                let header = format!(
                    "HTTP/1.1 206 Partial Content\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Range: bytes {start}-{end}/{total_len}\r\nContent-Length: {chunk_len}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n"
                );
                stream.write_all(header.as_bytes())?;
                file.seek(SeekFrom::Start(start))?;
                copy_exact_bytes(&mut file, stream, chunk_len)?;
                stream.flush()?;
                return Ok(());
            }
        }
    }

    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nAccept-Ranges: bytes\r\nContent-Length: {total_len}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(header.as_bytes())?;
    copy_exact_bytes(&mut file, stream, total_len)?;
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

fn scan_clips_dir(dir: &Path) -> Vec<ClipListItem> {
    let mut out = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return out;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("mp4") {
            continue;
        }
        let Some(file_name) = path
            .file_name()
            .and_then(|n| n.to_str())
            .map(ToOwned::to_owned)
        else {
            continue;
        };
        let meta = match entry.metadata() {
            Ok(m) => m,
            Err(_) => continue,
        };
        let modified_unix_ms = meta
            .modified()
            .ok()
            .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);

        let sc = ClipSidecar::load(&sidecar_path_for_clip(&path)).ok();
        let (title, duration_ms, width, height, fps, capture_mode, markers) = match sc {
            Some(s) => (
                s.source_title
                    .unwrap_or_else(|| file_name.trim_end_matches(".mp4").to_string()),
                s.duration_ms,
                s.width,
                s.height,
                s.fps_num / s.fps_den.max(1),
                s.capture_mode,
                s.markers,
            ),
            None => (
                file_name.trim_end_matches(".mp4").to_string(),
                0,
                1920,
                1080,
                60,
                CaptureModeKind::Display,
                Vec::new(),
            ),
        };
        let is_clip = duration_ms > 0 && duration_ms <= 180_000;
        out.push(ClipListItem {
            file_name,
            title,
            size_bytes: meta.len(),
            modified_unix_ms,
            duration_ms,
            width,
            height,
            fps,
            capture_mode,
            is_clip,
            markers,
        });
    }
    out.sort_by_key(|a| std::cmp::Reverse(a.modified_unix_ms));
    out
}

fn add_marker_to_clip(dir: &Path, req: &AddMarkerBody) -> Result<Vec<TimelineMarker>, String> {
    let path = safe_clip_path(dir, &req.file_name).ok_or_else(|| "invalid filename".to_string())?;
    let sc_path = sidecar_path_for_clip(&path);
    let mut sc = ClipSidecar::load(&sc_path).unwrap_or_else(|_| {
        ClipSidecar::new(
            req.file_name.clone(),
            0,
            0,
            1920,
            1080,
            60,
            1,
            VideoCodec::H264,
            CaptureModeKind::Display,
            None,
        )
    });
    sc.add_marker(req.t_ms, MarkerKind::Manual, req.label.clone());
    sc.save_atomic(&sc_path).map_err(|e| e.to_string())?;
    Ok(sc.markers)
}

fn run_lossless_trim(dir: &Path, req: &TrimBody) -> Result<serde_json::Value, String> {
    let src = safe_clip_path(dir, &req.file_name).ok_or_else(|| "invalid filename".to_string())?;
    let stem = src.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let out_name = format!("{stem}_trim.mp4");
    let dst = dir.join(&out_name);
    let t0 = std::time::Instant::now();
    let rep = lossless_trim_mp4(&src, &dst, req.start_ms, req.end_ms).map_err(|e| e.to_string())?;
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    // Create sidecar for the new trimmed clip cleanly.
    let sc_dst = sidecar_path_for_clip(&dst);
    let mut sc = ClipSidecar::load(&sidecar_path_for_clip(&src)).unwrap_or_else(|_| {
        ClipSidecar::new(
            out_name.clone(),
            0,
            rep.duration_ms,
            1920,
            1080,
            60,
            1,
            VideoCodec::H264,
            CaptureModeKind::Display,
            None,
        )
    });
    sc.clip_file = out_name.clone();
    sc.duration_ms = rep.duration_ms;
    sc.markers
        .retain(|m| m.t_ms >= req.start_ms && m.t_ms <= req.end_ms);
    for m in &mut sc.markers {
        m.t_ms = m.t_ms.saturating_sub(req.start_ms);
    }
    let _ = sc.save_atomic(&sc_dst);

    Ok(serde_json::json!({
        "ok": true,
        "file_name": out_name,
        "duration_ms": rep.duration_ms,
        "bytes_written": rep.bytes_written,
        "elapsed_ms": elapsed_ms,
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
    let candidate = dir.join(name);
    if candidate.exists() {
        Some(candidate)
    } else {
        None
    }
}

fn delete_with_retry(path: &Path) {
    for attempt in 0..5u32 {
        if fs::remove_file(path).is_ok() || !path.exists() {
            return;
        }
        thread::sleep(Duration::from_millis(50 * u64::from(attempt + 1)));
    }
}

fn write_cors_preflight(stream: &mut TcpStream) -> std::io::Result<()> {
    let resp = "HTTP/1.1 204 No Content\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: GET, POST, DELETE, OPTIONS\r\nAccess-Control-Allow-Headers: Authorization, Content-Type, X-Qlen-Token, Range\r\nConnection: close\r\n\r\n";
    stream.write_all(resp.as_bytes())?;
    stream.flush()
}

fn write_json_response<T: Serialize>(
    stream: &mut TcpStream,
    status: u16,
    body: &T,
) -> std::io::Result<()> {
    let json = serde_json::to_vec(body).unwrap_or_else(|_| b"{}".to_vec());
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        _ => "Internal Server Error",
    };
    let hdr = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nAccess-Control-Allow-Origin: *\r\nConnection: close\r\n\r\n",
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

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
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
    fn loopback_http_enforces_token_and_serves_206_range_and_clips() {
        let dir = tempdir().expect("tempdir");
        let clip_path = dir.path().join("demo.mp4");
        let idr: Vec<u8> = vec![
            0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01,
            0x68, 0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
        ];
        let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
        let pkt = EncodedPacket {
            track_id: 0,
            media: MediaKind::Video,
            pts_us: 0,
            dts_us: 0,
            duration_us: 16_667,
            is_keyframe: true,
            format: BitstreamFormat::AnnexB,
            data: Bytes::from(idr),
        };
        write_fast_start_mp4_to_path(&clip_path, &vcfg, &[], &[pkt]).expect("write demo mp4");

        let token = "testtoken123456".to_string();
        let cfg = Arc::new(Mutex::new(AppConfig::default()));
        let mut srv = LoopbackHttpServer::start(
            token.clone(),
            dir.path().to_path_buf(),
            dir.path().join("config.json"),
            cfg,
        )
        .expect("start http");

        // 1. Missing token -> 401
        let unauth = http_get(
            srv.port,
            "GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n",
        );
        assert!(unauth.starts_with("HTTP/1.1 401"));

        // 2. Valid token -> 200 with demo.mp4 listed
        let ok = http_get(
            srv.port,
            &format!("GET /api/clips HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"),
        );
        assert!(ok.starts_with("HTTP/1.1 200"));
        assert!(ok.contains("demo.mp4"));

        // 3. HTTP Range request on /media/demo.mp4 -> 206 Partial Content
        let range = http_get(
            srv.port,
            &format!("GET /media/demo.mp4?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\nRange: bytes=0-15\r\n\r\n"),
        );
        assert!(range.starts_with("HTTP/1.1 206 Partial Content"));
        assert!(range.contains("Content-Length: 16"));

        srv.stop();
    }
}
