use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use qlen_core::{
    atomic_write_json, default_clips_dir, default_local_data_dir, repair_fmp4_in_place,
    ActiveSessionRegistry, AppConfig, MarkerKind, RecorderState, StateMachine, TimelineMarker,
};
use qlen_export::{plan_export, ExportPlan, ExportPreset};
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
    Repair {
        path: PathBuf,
    },
    ExportPlan {
        preset: ExportPreset,
        source_bytes: u64,
        duration_secs: f64,
        source_height: u32,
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
    pub clips_dir: Mutex<PathBuf>,
    started: Instant,
    pub active_sessions: Arc<ActiveSessionRegistry>,
    engine: Option<Arc<LiveCaptureEngine>>,
    state_machine: Mutex<StateMachine>,
    session_start_ms: Mutex<Option<u64>>,
    markers: Mutex<Vec<TimelineMarker>>,
    repaired_on_startup: Mutex<u32>,
    shutdown_flag: AtomicBool,
    wake_port: AtomicU16,
    hotkey_reload_hook: Mutex<Option<HotkeyReloadHook>>,
    /// Actions whose hotkey another app uses too.
    pub hotkey_conflicts: Mutex<Vec<HotkeyAction>>,
    /// Set by the tray when the window is already open. The window asks every second.
    pub show_settings: AtomicBool,
}

impl DaemonRuntime {
    /// Creates a lightweight in-memory runtime (used by headless unit tests).
    pub fn new(config: AppConfig) -> Self {
        let clips_dir = config.output_dir.clone().unwrap_or_else(default_clips_dir);
        Self {
            config: Arc::new(Mutex::new(config)),
            clips_dir: Mutex::new(clips_dir),
            started: Instant::now(),
            active_sessions: Arc::new(ActiveSessionRegistry::new()),
            engine: None,
            state_machine: Mutex::new(StateMachine::new()),
            session_start_ms: Mutex::new(None),
            markers: Mutex::new(Vec::new()),
            repaired_on_startup: Mutex::new(0),
            shutdown_flag: AtomicBool::new(false),
            wake_port: AtomicU16::new(0),
            hotkey_reload_hook: Mutex::new(None),
            hotkey_conflicts: Mutex::new(Vec::new()),
            show_settings: AtomicBool::new(false),
        }
    }

    fn uptime_ms(&self) -> u64 {
        self.started.elapsed().as_millis() as u64
    }

    /// Creates a production live runtime sharing `config` with `LoopbackHttpServer` and wired
    /// directly to `LiveCaptureEngine` (WGC + MF + WASAPI + RAM ring + crash-safe fMP4).
    pub fn new_live(config: Arc<Mutex<AppConfig>>, clips_dir: PathBuf) -> Self {
        let active_sessions = Arc::new(ActiveSessionRegistry::new());
        let engine = Arc::new(LiveCaptureEngine::new(Arc::clone(&active_sessions)));
        Self {
            config,
            clips_dir: Mutex::new(clips_dir),
            started: Instant::now(),
            active_sessions,
            engine: Some(engine),
            state_machine: Mutex::new(StateMachine::new()),
            session_start_ms: Mutex::new(None),
            markers: Mutex::new(Vec::new()),
            repaired_on_startup: Mutex::new(0),
            shutdown_flag: AtomicBool::new(false),
            wake_port: AtomicU16::new(0),
            hotkey_reload_hook: Mutex::new(None),
            hotkey_conflicts: Mutex::new(Vec::new()),
            show_settings: AtomicBool::new(false),
        }
    }

    pub fn engine(&self) -> Option<&Arc<LiveCaptureEngine>> {
        self.engine.as_ref()
    }

    pub fn current_clips_dir(&self) -> PathBuf {
        self.config
            .lock()
            .output_dir
            .clone()
            .unwrap_or_else(|| self.clips_dir.lock().clone())
    }

    pub fn set_wake_port(&self, port: u16) {
        self.wake_port.store(port, Ordering::Release);
    }

    /// Arms Instant Replay immediately on startup when `instant_replay_enabled == true`.
    pub fn arm_if_enabled(&self) {
        let cfg = self.config.lock().clone();
        if cfg.instant_replay_enabled {
            if let Some(eng) = &self.engine {
                if let Err(err) = eng.arm_replay(&cfg) {
                    warn!(error = %err, "Initial Instant Replay auto-arm failed (retrying in the background)");
                }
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
        if let Some(eng) = &self.engine {
            eng.apply_config(&new_cfg);
        }
    }

    pub fn live_status(&self) -> LiveEngineStatus {
        if let Some(eng) = &self.engine {
            eng.status()
        } else {
            let sm = self.state_machine.lock();
            LiveEngineStatus {
                state: sm.state(),
                elapsed_secs: self
                    .session_start_ms
                    .lock()
                    .map(|s| self.uptime_ms().saturating_sub(s) / 1_000)
                    .unwrap_or(0),
                markers_in_session: self.markers.lock().len(),
                ..Default::default()
            }
        }
    }

    /// Scans `dir` on daemon startup for any unfinalized fragmented `.mp4` files outside
    /// `active_sessions` and repairs them in place without touching finalized Fast-Start MP4s.
    pub fn repair_unfinalized_in_dir(&self, dir: &Path) -> u32 {
        if self.active_sessions.is_active(dir) || !dir.exists() {
            return 0;
        }
        let mut repaired = 0u32;
        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("mp4") {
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
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(path = %path.display(), error = %err, "Skipped non-fMP4 or unreadable file");
                    }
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
            IpcCommand::Mark { label } => {
                if let Some(eng) = &self.engine {
                    return match eng.add_marker(label) {
                        Ok(m) => IpcResponse::ok("marker added", serde_json::to_value(&m).ok()),
                        Err(err) => IpcResponse::err(err),
                    };
                }
                let now_ms = self.uptime_ms();
                let t_ms = self
                    .session_start_ms
                    .lock()
                    .map(|start| now_ms.saturating_sub(start))
                    .unwrap_or(now_ms);
                let marker = TimelineMarker {
                    t_ms,
                    kind: MarkerKind::Manual,
                    label,
                };
                self.markers.lock().push(marker.clone());
                IpcResponse::ok("marker added", serde_json::to_value(&marker).ok())
            }
            IpcCommand::Repair { path } => {
                // Security: restrict IPC repair strictly to `.mp4` files inside `clips_dir`.
                let clips_dir = self.current_clips_dir();
                let Ok(canon_dir) = fs::canonicalize(&clips_dir) else {
                    return IpcResponse::err("clips directory is not accessible");
                };
                let Ok(canon_file) = fs::canonicalize(&path) else {
                    return IpcResponse::err("target file does not exist");
                };
                if !canon_file.starts_with(&canon_dir)
                    || canon_file.extension().and_then(|e| e.to_str()) != Some("mp4")
                {
                    return IpcResponse::err("repair path must be an .mp4 inside the clips folder");
                }
                match repair_fmp4_in_place(&canon_file) {
                    Ok(rep) => IpcResponse::ok(
                        if rep.was_modified {
                            "repaired in place"
                        } else {
                            "already clean"
                        },
                        Some(serde_json::json!({
                            "was_modified": rep.was_modified,
                            "valid_fragments": rep.valid_fragments,
                            "truncated_bytes": rep.truncated_bytes,
                            "duration_ms": rep.duration_ms,
                        })),
                    ),
                    Err(err) => IpcResponse::err(err.to_string()),
                }
            }
            IpcCommand::ExportPlan {
                preset,
                source_bytes,
                duration_secs,
                source_height,
            } => match plan_export(preset, source_bytes, duration_secs, source_height) {
                Ok(ExportPlan::LosslessStreamCopy) => IpcResponse::ok(
                    "lossless_stream_copy",
                    Some(serde_json::json!({ "mode": "lossless_stream_copy" })),
                ),
                Ok(ExportPlan::HardwareTranscode {
                    video_bitrate_kbps,
                    audio_bitrate_kbps,
                    target_height,
                }) => IpcResponse::ok(
                    "hardware_transcode",
                    Some(serde_json::json!({
                        "mode": "hardware_transcode",
                        "video_bitrate_kbps": video_bitrate_kbps,
                        "audio_bitrate_kbps": audio_bitrate_kbps,
                        "target_height": target_height,
                    })),
                ),
                Err(err) => IpcResponse::err(err.to_string()),
            },
            IpcCommand::Shutdown => {
                if let Some(eng) = &self.engine {
                    eng.shutdown();
                }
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

        if let Some(eng) = &self.engine {
            return match eng.start_recording(&cfg, target_path) {
                Ok(path) => IpcResponse::ok(
                    "recording started",
                    Some(serde_json::json!({
                        "state": RecorderState::Recording,
                        "out_path": path,
                    })),
                ),
                Err(err) => IpcResponse::err(err),
            };
        }

        let mut sm = self.state_machine.lock();
        if sm.state() == RecorderState::Recording {
            return IpcResponse::err("recording is already active");
        }
        match sm.transition(RecorderState::Recording) {
            Ok(_) => {
                *self.session_start_ms.lock() = Some(self.uptime_ms());
                self.markers.lock().clear();
                IpcResponse::ok(
                    "recording started",
                    Some(serde_json::json!({
                        "state": RecorderState::Recording,
                        "out_path": target_path,
                    })),
                )
            }
            Err(err) => IpcResponse::err(err.to_string()),
        }
    }

    fn cmd_record_stop(&self) -> IpcResponse {
        let cfg = self.config.lock().clone();
        if let Some(eng) = &self.engine {
            let stopped = eng.stop_recording(cfg.instant_replay_enabled);
            // Settings changed during the recording take effect now.
            eng.apply_config(&cfg);
            return match stopped {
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
            };
        }

        let mut sm = self.state_machine.lock();
        if sm.state() != RecorderState::Recording {
            return IpcResponse::err("no active recording to stop");
        }
        if let Err(err) = sm.transition(RecorderState::Stopping) {
            return IpcResponse::err(err.to_string());
        }
        let next = if cfg.instant_replay_enabled {
            RecorderState::Buffering
        } else {
            RecorderState::Idle
        };
        let _ = sm.transition(next);
        let markers_count = self.markers.lock().len();
        *self.session_start_ms.lock() = None;
        IpcResponse::ok(
            "recording stopped",
            Some(serde_json::json!({
                "state": next,
                "markers_recorded": markers_count,
            })),
        )
    }

    fn cmd_save_clip(&self, duration_secs: Option<u32>, out_path: Option<PathBuf>) -> IpcResponse {
        let cfg = self.config.lock().clone();
        let clips_dir = self.current_clips_dir();
        let target_path = match out_path {
            Some(p) => p,
            None => match generate_unique_media_path(&clips_dir, "clip") {
                Ok(p) => p,
                Err(err) => return IpcResponse::err(err),
            },
        };

        if let Some(eng) = &self.engine {
            return match eng.save_replay_clip(duration_secs, target_path) {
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
            };
        }

        IpcResponse::ok(
            "replay clip queued",
            Some(serde_json::json!({
                "duration_secs": duration_secs.unwrap_or(cfg.replay_duration_secs),
                "out_path": target_path,
            })),
        )
    }

    pub fn should_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::SeqCst)
    }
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
    pub fn bind(discovery_path: PathBuf, runtime: Arc<DaemonRuntime>) -> std::io::Result<Self> {
        Self::bind_with_http(discovery_path, runtime, 0, None)
    }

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
    use tempfile::tempdir;

    #[test]
    fn ipc_enforces_token_auth_and_handles_record_toggle_mark_status_shutdown() {
        let dir = tempdir().expect("tempdir");
        let disc = dir.path().join("daemon.ipc.json");
        let cfg = AppConfig {
            output_dir: Some(dir.path().to_path_buf()),
            ..Default::default()
        };
        let rt = Arc::new(DaemonRuntime::new(cfg));
        let server = IpcServer::bind(disc.clone(), Arc::clone(&rt)).expect("bind ipc");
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

        // 2. RecordToggle starts recording, second RecordToggle stops cleanly!
        let rec = send_ipc_command(&disc, IpcCommand::RecordToggle { out_path: None })
            .expect("record toggle start");
        assert!(rec.ok);

        // Duplicate RecordStart while recording must return an error, NOT silent no-op.
        let dup = send_ipc_command(&disc, IpcCommand::RecordStart { out_path: None })
            .expect("dup record start");
        assert!(!dup.ok);

        let mark = send_ipc_command(
            &disc,
            IpcCommand::Mark {
                label: Some("Highlight".into()),
            },
        )
        .expect("mark");
        assert!(mark.ok);

        let status = send_ipc_command(&disc, IpcCommand::Status).expect("status");
        assert!(status.ok);
        assert_eq!(status.data.as_ref().expect("data")["markers_in_session"], 1);

        let stop = send_ipc_command(&disc, IpcCommand::RecordToggle { out_path: None })
            .expect("record toggle stop");
        assert!(stop.ok);

        // 3. IPC Repair outside clips_dir must be rejected.
        let bad_repair = send_ipc_command(
            &disc,
            IpcCommand::Repair {
                path: PathBuf::from("nonexistent_outside.mp4"),
            },
        )
        .expect("bad repair");
        assert!(!bad_repair.ok);

        let bye = send_ipc_command(&disc, IpcCommand::Shutdown).expect("shutdown");
        assert!(bye.ok);

        handle.join().expect("ipc thread exit");
        assert!(!disc.exists());
    }
}
