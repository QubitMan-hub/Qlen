use std::collections::hash_map::RandomState;
use std::fs;
use std::hash::{BuildHasher, Hasher};
use std::io::{BufRead, BufReader, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU16, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use qlen_core::{
    atomic_write_json, repair_fmp4_in_place, ActiveSessionRegistry, AppConfig, MarkerKind,
    MonotonicClock, RecorderState, StateMachine, SystemMonotonicClock, TimelineMarker,
};
use qlen_export::{plan_export, ExportPlan, ExportPreset};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// Discovery file written atomically by `qlen-daemon serve` for local `qlen` CLI & `qlen-ui-shell`.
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

/// Shared runtime state owned by `qlen-daemon` and mutated cleanly via IPC or hotkeys.
pub struct DaemonRuntime {
    pub config: AppConfig,
    pub clock: SystemMonotonicClock,
    pub active_sessions: ActiveSessionRegistry,
    state_machine: Mutex<StateMachine>,
    session_start_ms: Mutex<Option<u64>>,
    markers: Mutex<Vec<TimelineMarker>>,
    repaired_on_startup: Mutex<u32>,
    shutdown_flag: AtomicBool,
    wake_port: AtomicU16,
}

impl DaemonRuntime {
    pub fn new(config: AppConfig) -> Self {
        Self {
            config,
            clock: SystemMonotonicClock::new(),
            active_sessions: ActiveSessionRegistry::new(),
            state_machine: Mutex::new(StateMachine::new()),
            session_start_ms: Mutex::new(None),
            markers: Mutex::new(Vec::new()),
            repaired_on_startup: Mutex::new(0),
            shutdown_flag: AtomicBool::new(false),
            wake_port: AtomicU16::new(0),
        }
    }

    pub fn set_wake_port(&self, port: u16) {
        self.wake_port.store(port, Ordering::Release);
    }

    /// Scans `dir` on daemon startup for any unfinalized `.mp4` files outside `active_sessions`
    /// and repairs them in place without copying payload bytes (Stage 1 #1 + Lesson #4).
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
                let state = self.state_machine.lock().state();
                let markers = self.markers.lock().len();
                let repaired = *self.repaired_on_startup.lock();
                IpcResponse::ok(
                    "daemon online",
                    Some(serde_json::json!({
                        "pid": std::process::id(),
                        "state": state,
                        "codec": self.config.video_codec.as_str(),
                        "instant_replay_enabled": self.config.instant_replay_enabled,
                        "markers_in_session": markers,
                        "repaired_on_startup": repaired,
                        "uptime_ms": self.clock.now_ms(),
                    })),
                )
            }
            IpcCommand::RecordStart { out_path } => {
                let mut sm = self.state_machine.lock();
                match sm.transition(RecorderState::Recording) {
                    Ok(_) => {
                        *self.session_start_ms.lock() = Some(self.clock.now_ms());
                        self.markers.lock().clear();
                        IpcResponse::ok(
                            "recording started",
                            Some(serde_json::json!({
                                "state": RecorderState::Recording,
                                "out_path": out_path,
                            })),
                        )
                    }
                    Err(err) => IpcResponse::err(err.to_string()),
                }
            }
            IpcCommand::RecordStop => {
                let mut sm = self.state_machine.lock();
                if let Err(err) = sm.transition(RecorderState::Stopping) {
                    return IpcResponse::err(err.to_string());
                }
                let next = if self.config.instant_replay_enabled {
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
            IpcCommand::SaveClip {
                duration_secs,
                out_path,
            } => IpcResponse::ok(
                "replay clip queued",
                Some(serde_json::json!({
                    "duration_secs": duration_secs.unwrap_or(self.config.replay_duration_secs),
                    "out_path": out_path,
                })),
            ),
            IpcCommand::Mark { label } => {
                let now_ms = self.clock.now_ms();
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
            IpcCommand::Repair { path } => match repair_fmp4_in_place(&path) {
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
            },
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
                self.shutdown_flag.store(true, Ordering::SeqCst);
                let port = self.wake_port.load(Ordering::Acquire);
                if port > 0 {
                    let _ = TcpStream::connect_timeout(
                        &std::net::SocketAddr::from(([127, 0, 0, 1], port)),
                        Duration::from_millis(100),
                    );
                }
                IpcResponse::ok("shutting down", None)
            }
        }
    }

    pub fn should_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::SeqCst)
    }
}

/// Default path for the loopback IPC discovery file.
pub fn default_ipc_discovery_path() -> PathBuf {
    std::env::temp_dir().join("qlen-daemon.ipc.json")
}

/// Generates a random per-run 256-bit hex auth token without external RNG crates.
pub fn generate_session_token() -> String {
    let mut out = String::with_capacity(64);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = u64::from(std::process::id());
    for i in 0..4u64 {
        let rs = RandomState::new();
        let mut h = rs.build_hasher();
        h.write_u128(nanos);
        h.write_u64(pid);
        h.write_u64(i);
        let word = h.finish();
        out.push_str(&format!("{word:016x}"));
    }
    out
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
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));
        let mut line = String::new();
        {
            let mut reader = BufReader::new(&stream);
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
            "qlen-daemon is not running (cannot read {}): {e}",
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
        .map_err(|e| format!("failed to connect to qlen-daemon on {addr}: {e}"))?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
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
    fn ipc_enforces_token_auth_and_handles_record_mark_status_shutdown() {
        let dir = tempdir().expect("tempdir");
        let disc = dir.path().join("daemon.ipc.json");
        let rt = Arc::new(DaemonRuntime::new(AppConfig::default()));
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

        // 2. Valid token succeeds for record start -> mark -> status -> record stop -> shutdown.
        let rec = send_ipc_command(&disc, IpcCommand::RecordStart { out_path: None })
            .expect("record start");
        assert!(rec.ok);

        let mark = send_ipc_command(
            &disc,
            IpcCommand::Mark {
                label: Some("Highlight".into()),
            },
        )
        .expect("mark");
        assert!(mark.ok);

        let st = send_ipc_command(&disc, IpcCommand::Status).expect("status");
        assert!(st.ok);
        assert_eq!(
            st.data
                .as_ref()
                .and_then(|d| d.get("markers_in_session"))
                .and_then(|v| v.as_u64()),
            Some(1)
        );

        let stop = send_ipc_command(&disc, IpcCommand::RecordStop).expect("stop");
        assert!(stop.ok);

        let down = send_ipc_command(&disc, IpcCommand::Shutdown).expect("shutdown");
        assert!(down.ok);

        handle.join().expect("server thread exit");
        assert!(!disc.exists(), "discovery file must be cleaned up on drop");
    }
}
