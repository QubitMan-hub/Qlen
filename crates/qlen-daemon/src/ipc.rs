use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use qlen_core::{
    atomic_write_json, default_local_data_dir, repair_fmp4_in_place, sidecar_path_for_clip,
    AppConfig, RecorderState,
};
use qlen_export::load_or_probe_sidecar;
use qlen_hotkey::HotkeyAction;
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

use crate::engine::{generate_unique_media_path, LiveCaptureEngine, LiveEngineStatus};

/// Discovery file written atomically by `Qlen` daemon in the user-private app-data directory.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonEndpointInfo {
    pub port: u16,
    #[serde(default)]
    pub http_port: u16,
    pub token: String,
    pub pid: u32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcEnvelope {
    pub token: String,
    pub command: IpcCommand,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcCommand {
    Status,
    RecordStart {
        #[serde(default)]
        out_path: Option<PathBuf>,
    },
    RecordStop,
    RecordToggle {
        #[serde(default)]
        out_path: Option<PathBuf>,
    },
    SaveClip {
        #[serde(default)]
        duration_secs: Option<u32>,
        #[serde(default)]
        out_path: Option<PathBuf>,
    },
    Mark {
        #[serde(default)]
        label: Option<String>,
    },
    /// Brings the open window to the front, on its settings page or its library.
    ShowWindow {
        settings: bool,
    },
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IpcResponse {
    pub ok: bool,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl IpcResponse {
    pub fn ok(message: impl Into<String>, data: Option<serde_json::Value>) -> Self {
        Self {
            ok: true,
            message: message.into(),
            data,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            ok: false,
            message: message.into(),
            data: None,
        }
    }
}

/// Registers the hotkeys from the current config again, or none while `paused`.
type HotkeyReloadHook = Arc<dyn Fn(bool) + Send + Sync>;

/// Shared runtime state owned by the Qlen daemon and mutated cleanly via IPC, HTTP, tray, or hotkeys.
pub struct DaemonRuntime {
    pub config: Arc<Mutex<AppConfig>>,
    /// Where clips go while the user has not chosen a folder.
    pub default_clips_dir: PathBuf,
    started: Instant,
    engine: LiveCaptureEngine,
    repaired_on_startup: Mutex<u32>,
    shutdown_flag: AtomicBool,
    wake_port: AtomicU16,
    hotkey_reload_hook: Mutex<Option<HotkeyReloadHook>>,
    /// Actions whose hotkey another app uses too.
    pub hotkey_conflicts: Mutex<Vec<HotkeyAction>>,
    /// The page that the tray asked for while the window was already open. The window asks every
    /// second.
    pub show_view: Mutex<Option<&'static str>>,
}

impl DaemonRuntime {
    /// Creates a runtime sharing `config` with `LoopbackHttpServer` and wired directly to
    /// `LiveCaptureEngine`. Nothing is captured until replay is armed or a recording starts.
    pub fn new(config: Arc<Mutex<AppConfig>>, default_clips_dir: PathBuf) -> Self {
        Self {
            config,
            default_clips_dir,
            started: Instant::now(),
            engine: LiveCaptureEngine::default(),
            repaired_on_startup: Mutex::new(0),
            shutdown_flag: AtomicBool::new(false),
            wake_port: AtomicU16::new(0),
            hotkey_reload_hook: Mutex::new(None),
            hotkey_conflicts: Mutex::new(Vec::new()),
            show_view: Mutex::new(None),
        }
    }

    fn uptime_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    pub fn engine(&self) -> &LiveCaptureEngine {
        &self.engine
    }

    pub fn current_clips_dir(&self) -> PathBuf {
        self.config
            .lock()
            .output_dir
            .clone()
            .unwrap_or_else(|| self.default_clips_dir.clone())
    }

    pub fn set_wake_port(&self, port: u16) {
        self.wake_port.store(port, Ordering::Release);
    }

    /// Arms Instant Replay immediately on startup when `instant_replay_enabled == true`.
    pub fn arm_if_enabled(&self) {
        let cfg = self.config.lock().clone();
        if cfg.instant_replay_enabled {
            if let Err(err) = self.engine.arm_replay(&cfg) {
                warn!(error = %err, "Initial Instant Replay auto-arm failed (retrying in the background)");
            }
        }
    }

    /// Registers a live callback invoked whenever `cfg.hotkeys` changes so global hotkeys
    /// re-register immediately without restarting Qlen.
    pub fn set_hotkey_reload_hook(&self, hook: HotkeyReloadHook) {
        *self.hotkey_reload_hook.lock() = Some(hook);
    }

    /// Turns the global hotkeys off (`paused`) or on. While the user picks a new hotkey, the old one
    /// must reach the settings window and not start a recording.
    pub fn reload_hotkeys(&self, paused: bool) {
        let hook = self.hotkey_reload_hook.lock().clone();
        if let Some(hook) = hook {
            hook(paused);
        }
    }

    /// Hot-reloads updated settings into the live engine and global hotkeys immediately without restart.
    pub fn apply_updated_config(&self, new_cfg: AppConfig) {
        let hotkeys_changed = {
            let mut guard = self.config.lock();
            let changed = guard.hotkeys != new_cfg.hotkeys;
            *guard = new_cfg.clone();
            changed
        };
        if hotkeys_changed {
            self.reload_hotkeys(false);
        }
        self.engine.apply_config(&new_cfg);
    }

    pub fn live_status(&self) -> LiveEngineStatus {
        self.engine.status()
    }

    /// Run at startup, before anything records: closes the recordings that a crash or power cut
    /// left open, and deletes half-written clips.
    pub fn repair_unfinalized_in_dir(&self, dir: &Path) -> u32 {
        let mut repaired = 0u32;
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().into_owned();
            if is_half_written(&name) {
                let _ = fs::remove_file(&path);
                continue;
            }
            // The sidecar is written after the recording is closed. Files with other names may be
            // from other programs, and a repair cuts off what it does not know.
            let sidecar = sidecar_path_for_clip(&path);
            if !name.starts_with("Qlen_") || !name.ends_with(".mp4") || sidecar.exists() {
                continue;
            }
            match repair_fmp4_in_place(&path) {
                Ok(rep) if rep.was_modified => {
                    info!(
                        path = %path.display(),
                        fragments = rep.valid_fragments,
                        truncated_bytes = rep.truncated_bytes,
                        duration_ms = rep.duration_ms,
                        "Repaired unfinalized fMP4 in place on startup"
                    );
                    repaired += 1;
                    // The library would read the whole file again without it.
                    if let Ok(sc) = load_or_probe_sidecar(&path) {
                        let _ = sc.save_atomic(&sidecar);
                    }
                }
                Ok(_) => {}
                Err(err) => {
                    warn!(path = %path.display(), error = %err, "Skipped non-fMP4 or unreadable file");
                }
            }
        }
        *self.repaired_on_startup.lock() += repaired;
        repaired
    }

    pub fn handle_command(&self, cmd: IpcCommand) -> IpcResponse {
        match cmd {
            IpcCommand::Status => {
                let st = self.live_status();
                let cfg = self.config.lock().clone();
                IpcResponse::ok(
                    "daemon online",
                    Some(serde_json::json!({
                        "state": st.state,
                        "uptime_ms": self.uptime_ms(),
                        "elapsed_secs": st.elapsed_secs,
                        "ring_buffered_secs": st.ring_buffered_secs,
                        "ring_ram_bytes": st.ring_ram_bytes,
                        "active_output_path": st.active_output_path,
                        "instant_replay_enabled": cfg.instant_replay_enabled,
                        "codec": cfg.video_codec.as_str(),
                        "encoder_name": st.encoder_name,
                        "capture_dimensions": st.capture_dimensions,
                        "markers_in_session": st.markers_in_session,
                        "repaired_on_startup": *self.repaired_on_startup.lock(),
                        "last_error": st.last_error,
                        "pid": std::process::id(),
                    })),
                )
            }
            IpcCommand::RecordStart { out_path } => self.cmd_record_start(out_path),
            IpcCommand::RecordStop => self.cmd_record_stop(),
            IpcCommand::RecordToggle { out_path } => {
                if self.live_status().state == RecorderState::Recording {
                    self.cmd_record_stop()
                } else {
                    self.cmd_record_start(out_path)
                }
            }
            IpcCommand::SaveClip {
                duration_secs,
                out_path,
            } => self.cmd_save_clip(duration_secs, out_path),
            IpcCommand::Mark { label } => match self.engine.add_marker(label) {
                Ok(m) => IpcResponse::ok("marker added", serde_json::to_value(&m).ok()),
                Err(err) => IpcResponse::err(err),
            },
            IpcCommand::ShowWindow { settings } => {
                *self.show_view.lock() = Some(if settings { "settings" } else { "library" });
                IpcResponse::ok("window shown", None)
            }
            IpcCommand::Shutdown => {
                self.engine.shutdown();
                self.shutdown_flag.store(true, Ordering::SeqCst);
                let port = self.wake_port.load(Ordering::Acquire);
                if port > 0 {
                    let _ = TcpStream::connect_timeout(
                        &SocketAddr::from(([127, 0, 0, 1], port)),
                        Duration::from_millis(100),
                    );
                }
                IpcResponse::ok("shutting down", None)
            }
        }
    }

    fn cmd_record_start(&self, out_path: Option<PathBuf>) -> IpcResponse {
        let cfg = self.config.lock().clone();
        let clips_dir = self.current_clips_dir();
        let target_path = match out_path {
            Some(p) => p,
            None => match generate_unique_media_path(&clips_dir, "rec") {
                Ok(p) => p,
                Err(err) => return IpcResponse::err(err),
            },
        };

        match self.engine.start_recording(&cfg, target_path) {
            Ok(path) => IpcResponse::ok(
                "recording started",
                Some(serde_json::json!({
                    "state": RecorderState::Recording,
                    "out_path": path,
                })),
            ),
            Err(err) => IpcResponse::err(err),
        }
    }

    fn cmd_record_stop(&self) -> IpcResponse {
        let cfg = self.config.lock().clone();
        let stopped = self.engine.stop_recording(cfg.instant_replay_enabled);
        // Settings changed during the recording take effect now.
        self.engine.apply_config(&cfg);
        match stopped {
            Ok(saved) => IpcResponse::ok(
                "recording saved",
                Some(serde_json::json!({
                    "state": if cfg.instant_replay_enabled { RecorderState::Buffering } else { RecorderState::Idle },
                    "path": saved.path,
                    "file_name": saved.file_name,
                    "duration_ms": saved.duration_ms,
                    "size_bytes": saved.size_bytes,
                    "markers_recorded": saved.markers_count,
                })),
            ),
            Err(err) => IpcResponse::err(err),
        }
    }

    fn cmd_save_clip(&self, duration_secs: Option<u32>, out_path: Option<PathBuf>) -> IpcResponse {
        let clips_dir = self.current_clips_dir();
        let target_path = match out_path {
            Some(p) => p,
            None => match generate_unique_media_path(&clips_dir, "clip") {
                Ok(p) => p,
                Err(err) => return IpcResponse::err(err),
            },
        };

        match self.engine.save_replay_clip(duration_secs, target_path) {
            Ok(saved) => IpcResponse::ok(
                "replay clip saved",
                Some(serde_json::json!({
                    "path": saved.path,
                    "file_name": saved.file_name,
                    "duration_ms": saved.duration_ms,
                    "size_bytes": saved.size_bytes,
                    "markers_recorded": saved.markers_count,
                })),
            ),
            Err(err) => IpcResponse::err(err),
        }
    }

    pub fn should_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::SeqCst)
    }
}

/// A clip or export of ours that a crash cut off.
fn is_half_written(name: &str) -> bool {
    let endings = [".mp4.tmp", ".mp4.tmp.mp4", ".gif.tmp"];
    name.starts_with("Qlen_") && endings.iter().any(|end| name.ends_with(end))
}

/// User-private path for the loopback IPC discovery file (`%LOCALAPPDATA%\Qlen\daemon.ipc.json`
/// on Windows, `$XDG_RUNTIME_DIR/qlen/daemon.ipc.json` or app-data dir on Unix).
pub fn default_ipc_discovery_path() -> PathBuf {
    default_local_data_dir().join("daemon.ipc.json")
}

/// Generates a cryptographically strong 256-bit hex session token from the OS CSPRNG
/// (`BCryptGenRandom` on Windows, `/dev/urandom` on Unix).
pub fn generate_session_token() -> String {
    let mut raw = [0u8; 32];
    fill_os_random(&mut raw);
    let mut out = String::with_capacity(64);
    for b in raw {
        use std::fmt::Write;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn fill_os_random(buf: &mut [u8]) {
    #[cfg(target_os = "windows")]
    {
        #[link(name = "bcrypt")]
        extern "system" {
            fn BCryptGenRandom(
                h_algorithm: *mut core::ffi::c_void,
                pb_buffer: *mut u8,
                cb_buffer: u32,
                dw_flags: u32,
            ) -> i32;
        }
        const BCRYPT_USE_SYSTEM_PREFERRED_RNG: u32 = 0x0000_0002;
        let status = unsafe {
            BCryptGenRandom(
                std::ptr::null_mut(),
                buf.as_mut_ptr(),
                buf.len() as u32,
                BCRYPT_USE_SYSTEM_PREFERRED_RNG,
            )
        };
        if status == 0 {
            return;
        }
    }

    #[cfg(unix)]
    {
        use std::io::Read;
        if let Ok(mut f) = fs::File::open("/dev/urandom") {
            if f.read_exact(buf).is_ok() {
                return;
            }
        }
    }

    // Fallback entropy mixer (only reachable if OS CSPRNG fails unexpectedly).
    use std::collections::hash_map::RandomState;
    use std::hash::{BuildHasher, Hasher};
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    for (idx, chunk) in buf.chunks_mut(8).enumerate() {
        let mut h = RandomState::new().build_hasher();
        h.write_u128(nanos);
        h.write_u32(std::process::id());
        h.write_usize(idx);
        let word = h.finish().to_le_bytes();
        let n = chunk.len().min(8);
        chunk[..n].copy_from_slice(&word[..n]);
    }
}

/// Starts a loopback-only (`127.0.0.1:0`) authenticated JSON-line IPC server.
pub struct IpcServer {
    listener: TcpListener,
    pub endpoint: DaemonEndpointInfo,
    discovery_path: PathBuf,
    runtime: Arc<DaemonRuntime>,
}

impl IpcServer {
    pub fn bind_with_http(
        discovery_path: PathBuf,
        runtime: Arc<DaemonRuntime>,
        http_port: u16,
        shared_token: Option<String>,
    ) -> std::io::Result<Self> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();
        runtime.set_wake_port(port);
        let endpoint = DaemonEndpointInfo {
            port,
            http_port,
            token: shared_token.unwrap_or_else(generate_session_token),
            pid: std::process::id(),
        };
        if let Err(err) = atomic_write_json(&discovery_path, &endpoint) {
            return Err(std::io::Error::other(err.to_string()));
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&discovery_path, fs::Permissions::from_mode(0o600));
        }
        Ok(Self {
            listener,
            endpoint,
            discovery_path,
            runtime,
        })
    }

    pub fn run_until_shutdown(self) -> std::io::Result<()> {
        // True event-driven blocking accept() -> 0 wakeups/sec and 0.000% CPU while idle.
        for incoming in self.listener.incoming() {
            if self.runtime.should_shutdown() {
                break;
            }
            match incoming {
                Ok(stream) => {
                    let _ = self.handle_connection(stream);
                    if self.runtime.should_shutdown() {
                        break;
                    }
                }
                Err(err) => {
                    if self.runtime.should_shutdown() {
                        break;
                    }
                    warn!(error = %err, "IPC accept error");
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
        Ok(())
    }

    fn handle_connection(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let _ = stream.set_nonblocking(false);
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(12)));
        let mut line = String::new();
        {
            use std::io::Read;
            let mut reader = BufReader::new((&stream).take(64 * 1024));
            reader.read_line(&mut line)?;
        }

        let response = match serde_json::from_str::<IpcEnvelope>(&line) {
            Ok(env) if constant_time_eq(env.token.as_bytes(), self.endpoint.token.as_bytes()) => {
                self.runtime.handle_command(env.command)
            }
            Ok(_) => IpcResponse::err("unauthorized: invalid IPC token"),
            Err(err) => IpcResponse::err(format!("malformed IPC request: {err}")),
        };

        let mut bytes =
            serde_json::to_vec(&response).map_err(|e| std::io::Error::other(e.to_string()))?;
        bytes.push(b'\n');
        stream.write_all(&bytes)?;
        stream.flush()?;
        Ok(())
    }
}

impl Drop for IpcServer {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.discovery_path);
    }
}

/// Sends a single authenticated command to a running `qlen-daemon` over `127.0.0.1`.
pub fn send_ipc_command(discovery_path: &Path, command: IpcCommand) -> Result<IpcResponse, String> {
    let raw = fs::read_to_string(discovery_path).map_err(|e| {
        format!(
            "Qlen daemon is not running (cannot read {}): {e}",
            discovery_path.display()
        )
    })?;
    let endpoint: DaemonEndpointInfo =
        serde_json::from_str(&raw).map_err(|e| format!("corrupt IPC discovery file: {e}"))?;
    send_ipc_command_to(&endpoint, command)
}

pub fn send_ipc_command_to(
    endpoint: &DaemonEndpointInfo,
    command: IpcCommand,
) -> Result<IpcResponse, String> {
    let addr = SocketAddr::from(([127, 0, 0, 1], endpoint.port));
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(2))
        .map_err(|e| format!("failed to connect to Qlen daemon on {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(12)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));

    let env = IpcEnvelope {
        token: endpoint.token.clone(),
        command,
    };
    let mut payload = serde_json::to_vec(&env).map_err(|e| e.to_string())?;
    payload.push(b'\n');
    stream.write_all(&payload).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;

    let mut line = String::new();
    let mut reader = BufReader::new(&stream);
    reader.read_line(&mut line).map_err(|e| e.to_string())?;
    serde_json::from_str(&line).map_err(|e| format!("invalid daemon response: {e}"))
}

pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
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
    use tempfile::tempdir;

    #[test]
    fn startup_closes_cut_off_recordings_and_deletes_half_written_clips() {
        use qlen_core::{EncodedPacket, Fmp4Writer, MediaKind, VideoTrackConfig};
        let dir = tempdir().expect("tempdir");
        let at = |name: &str| dir.path().join(name);
        let mut vcfg = VideoTrackConfig::new_h264(64, 64, 60, 1);
        vcfg.sps = vec![vec![0x67, 0x64, 0x00, 0x29, 0xAC]];
        vcfg.pps = vec![vec![0x68, 0xEE, 0x3C, 0xB0]];
        let mut writer = Fmp4Writer::create(&at("Qlen_1_rec.mp4"), vcfg).expect("file");
        for i in 0..60 {
            let pts_us = i * 1_000_000 / 60;
            let is_keyframe = i % 30 == 0;
            let packet = EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us,
                dts_us: pts_us,
                duration_us: 16_666,
                is_keyframe,
                data: vec![0, 0, 0, 1, if is_keyframe { 0x65 } else { 0x41 }, 0x88].into(),
                format: qlen_core::BitstreamFormat::AnnexB,
            };
            writer.push_packet(packet).expect("push");
        }
        writer.flush_pending_gop(None).expect("flush");
        drop(writer);
        fs::copy(at("Qlen_1_rec.mp4"), at("holiday.mp4")).expect("copy");
        for name in [
            "Qlen_1_clip.mp4.tmp",
            "Qlen_1_rec_discord.mp4.tmp.mp4",
            "Qlen_1_rec.gif.tmp",
            "holiday.mp4.tmp",
        ] {
            fs::write(at(name), b"half").expect("write");
        }

        let config = Arc::new(Mutex::new(AppConfig::default()));
        let rt = DaemonRuntime::new(config, dir.path().to_path_buf());
        assert_eq!(rt.repair_unfinalized_in_dir(dir.path()), 1);
        let mut left: Vec<_> = fs::read_dir(dir.path())
            .expect("list")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        left.sort();
        let kept = [
            "Qlen_1_rec.mp4",
            "Qlen_1_rec.qlen.json",
            "holiday.mp4",
            "holiday.mp4.tmp",
        ];
        assert_eq!(left, kept);
        let sc = load_or_probe_sidecar(&at("Qlen_1_rec.mp4")).expect("sidecar");
        assert_eq!(sc.duration_ms, 1_000);
        assert_eq!(rt.repair_unfinalized_in_dir(dir.path()), 0, "only once");
    }

    #[test]
    fn ipc_enforces_token_auth_and_answers_when_nothing_is_captured() {
        let dir = tempdir().expect("tempdir");
        let disc = dir.path().join("daemon.ipc.json");
        let config = AppConfig {
            instant_replay_enabled: false,
            ..AppConfig::default()
        };
        let config = Arc::new(Mutex::new(config));
        let rt = Arc::new(DaemonRuntime::new(config, dir.path().to_path_buf()));
        let server = IpcServer::bind_with_http(disc.clone(), rt, 0, None).expect("bind ipc");
        let bad_endpoint = DaemonEndpointInfo {
            port: server.endpoint.port,
            http_port: 0,
            token: "0".repeat(64),
            pid: server.endpoint.pid,
        };

        let handle = std::thread::spawn(move || {
            let _ = server.run_until_shutdown();
        });

        // 1. Wrong token must be rejected.
        let unauth = send_ipc_command_to(&bad_endpoint, IpcCommand::Status).expect("send unauth");
        assert!(!unauth.ok);
        assert!(unauth.message.contains("unauthorized"));

        // 2. Nothing is recorded, so there is nothing to stop, mark or save.
        let status = send_ipc_command(&disc, IpcCommand::Status).expect("status");
        assert!(status.ok);
        assert_eq!(status.data.as_ref().expect("data")["state"], "idle");
        for command in [
            IpcCommand::RecordStop,
            IpcCommand::Mark { label: None },
            IpcCommand::SaveClip {
                duration_secs: None,
                out_path: None,
            },
        ] {
            assert!(!send_ipc_command(&disc, command).expect("answer").ok);
        }

        let bye = send_ipc_command(&disc, IpcCommand::Shutdown).expect("shutdown");
        assert!(bye.ok);

        handle.join().expect("ipc thread exit");
        assert!(!disc.exists());
    }
}
