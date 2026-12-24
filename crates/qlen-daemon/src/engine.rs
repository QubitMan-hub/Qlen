//! Live zero-copy capture, hardware encode, multi-track audio, in-RAM replay ring, and
//! crash-safe fMP4 recording engine owned by `DaemonRuntime`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use qlen_audio::{
    default_backend as default_audio_backend, AudioBackend, AudioCaptureStream, AudioEncoder,
    AudioSourceSpec, SoftKneeLimiter, TARGET_SAMPLE_RATE,
};
use qlen_capture::{
    default_backend as default_capture_backend, desktop_picks_screen, CaptureBackend, CaptureError,
    CaptureSessionConfig, CaptureTarget, CapturedFrame, WindowInfo,
};
use qlen_core::{
    shared_monotonic_us, sidecar_path_for_clip, write_fast_start_mp4_to_path, AppConfig,
    AudioTrackConfig, CaptureModeKind, CaptureTargetConfig, ClipSidecar, EncodedPacket,
    EncodedPacketRing, Fmp4Writer, HdrMode, MarkerKind, MediaKind, MicInputMode, RecorderState,
    TimelineMarker, VideoCodec, VideoTrackConfig,
};
use qlen_encode::{default_backend as default_encode_backend, VideoEncoderConfig};
use qlen_export::share::{audio_tracks_in_mix, unique_sibling_path, FULL_MIX_TRACK_NAME};
use serde::{Deserialize, Serialize};
use tracing::{info, warn};

/// Result returned when a real `.mp4` recording or replay clip has been written to disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SavedMediaInfo {
    pub path: PathBuf,
    pub file_name: String,
    pub duration_ms: u64,
    pub size_bytes: u64,
    pub markers_count: usize,
    pub is_clip: bool,
}

/// Live engine telemetry exposed to `/api/status`, IPC `status`, Tray, and HUD.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LiveEngineStatus {
    pub state: RecorderState,
    pub elapsed_secs: u64,
    pub ring_buffered_secs: f64,
    pub ring_ram_bytes: usize,
    pub active_output_path: Option<String>,
    pub markers_in_session: usize,
    pub last_error: Option<String>,
    pub encoder_name: Option<String>,
    /// The chosen codec, when this PC could not encode it and Qlen records H.264 instead.
    #[serde(default)]
    pub codec_fallback: Option<VideoCodec>,
    pub capture_dimensions: Option<(u32, u32)>,
}

impl Default for LiveEngineStatus {
    fn default() -> Self {
        Self {
            state: RecorderState::Idle,
            elapsed_secs: 0,
            ring_buffered_secs: 0.0,
            ring_ram_bytes: 0,
            active_output_path: None,
            markers_in_session: 0,
            last_error: None,
            encoder_name: None,
            codec_fallback: None,
            capture_dimensions: None,
        }
    }
}

enum EngineCommand {
    StartRecording {
        out_path: PathBuf,
        reply: mpsc::SyncSender<Result<PathBuf, String>>,
    },
    StopRecording {
        reply: mpsc::SyncSender<Result<SavedMediaInfo, String>>,
    },
    SaveReplay {
        duration_secs: Option<u32>,
        out_path: PathBuf,
        reply: mpsc::SyncSender<Result<SavedMediaInfo, String>>,
    },
    AddMarker {
        label: Option<String>,
        reply: mpsc::SyncSender<TimelineMarker>,
    },
    StopWorker,
}

struct WorkerHandle {
    tx: mpsc::Sender<EngineCommand>,
    stop_flag: Arc<AtomicBool>,
    join: JoinHandle<()>,
    config_fingerprint: String,
}

type StateListener = Arc<dyn Fn(LiveEngineStatus) + Send + Sync>;

/// Manages the lifecycle of Qlen's live capture/encode/audio worker thread.
///
/// - When `Idle` (neither armed nor recording), zero worker threads exist -> `0.000%` CPU.
/// - When `Buffering` (Instant Replay armed), frames flow GPU -> HW encoder -> RAM ring (0 bytes disk I/O).
/// - When `Recording`, encoded video + audio packets stream directly into crash-safe `Fmp4Writer`
///   (and also into the RAM ring if replay is enabled).
/// - When capture breaks while replay is on (driver reset, display change, window closed), the
///   worker waits a moment and starts again by itself.
#[derive(Default)]
pub struct LiveCaptureEngine {
    status: Arc<Mutex<LiveEngineStatus>>,
    worker: Mutex<Option<WorkerHandle>>,
    /// Held for a whole start or stop, so two callers can never start two workers.
    lifecycle: Mutex<()>,
    shutting_down: AtomicBool,
    /// Whether Instant Replay is on. The user can switch it in the middle of a recording.
    replay_on: Arc<AtomicBool>,
    state_listener: Mutex<Option<StateListener>>,
}

impl LiveCaptureEngine {
    pub fn set_state_listener(&self, listener: Arc<dyn Fn(LiveEngineStatus) + Send + Sync>) {
        *self.state_listener.lock() = Some(listener);
    }

    pub fn status(&self) -> LiveEngineStatus {
        self.status.lock().clone()
    }

    fn emit_status(&self) {
        let snap = self.status.lock().clone();
        if let Some(cb) = self.state_listener.lock().clone() {
            cb(snap);
        }
    }

    /// Sends one command to the worker and waits for its answer.
    fn ask<T>(
        &self,
        timeout_secs: u64,
        command: impl FnOnce(mpsc::SyncSender<T>) -> EngineCommand,
    ) -> Result<T, String> {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.worker.lock();
            let Some(handle) = guard.as_ref() else {
                return Err("Turn on Instant Replay or start a recording first".to_string());
            };
            handle
                .tx
                .send(command(reply_tx))
                .map_err(|_| "The capture engine has stopped".to_string())?;
        }
        reply_rx
            .recv_timeout(Duration::from_secs(timeout_secs))
            .map_err(|_| "The capture engine did not answer".to_string())
    }

    /// Ensures the capture/encode/audio worker is running for `config` (arms the RAM replay ring).
    pub fn arm_replay(&self, config: &AppConfig) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock();
        self.ensure_worker_started(config)
    }

    /// Starts a live crash-safe fMP4 recording to `out_path` (auto-starting capture if idle).
    pub fn start_recording(
        &self,
        config: &AppConfig,
        out_path: PathBuf,
    ) -> Result<PathBuf, String> {
        let _lifecycle = self.lifecycle.lock();
        if self.status.lock().state == RecorderState::Recording {
            return Err("recording is already active".to_string());
        }
        if let Some(free) = out_path.parent().and_then(free_disk_bytes) {
            if free < MIN_FREE_TO_START_BYTES {
                return Err(format!(
                    "Disk almost full: {} MB free on the drive with the clips folder",
                    free / (1024 * 1024)
                ));
            }
        }
        self.ensure_worker_started(config)?;
        // Longer than a normal start, because a broken capture restarts first.
        let res = self
            .ask(12, |reply| EngineCommand::StartRecording {
                out_path,
                reply,
            })
            .and_then(|r| r);
        if res.is_err() && !config.instant_replay_enabled {
            // Nothing to keep running for.
            let error = self.status.lock().last_error.clone();
            self.stop_worker();
            self.status.lock().last_error = error;
        }
        self.emit_status();
        res
    }

    /// Stops the active recording, finalizes the fMP4 + `.qlen.json` sidecar, and returns to
    /// `Buffering` (if `instant_replay_enabled`) or `Idle` (0% CPU).
    pub fn stop_recording(&self, keep_replay_armed: bool) -> Result<SavedMediaInfo, String> {
        let _lifecycle = self.lifecycle.lock();
        self.stop_recording_locked(keep_replay_armed)
    }

    fn stop_recording_locked(&self, keep_replay_armed: bool) -> Result<SavedMediaInfo, String> {
        if self.status.lock().state != RecorderState::Recording {
            return Err("no active recording to stop".to_string());
        }
        let res = self.ask(10, |reply| EngineCommand::StopRecording { reply })?;
        if !keep_replay_armed {
            self.stop_worker();
        }
        self.emit_status();
        res
    }

    /// Saves a keyframe-aligned Instant Replay clip straight from the RAM ring to `out_path`.
    /// Returns `Err` if no keyframes are buffered yet (never fakes a successful save).
    pub fn save_replay_clip(
        &self,
        duration_secs: Option<u32>,
        out_path: PathBuf,
    ) -> Result<SavedMediaInfo, String> {
        if self.running_fingerprint().is_none() {
            // With replay on, the reason is why the capture ended.
            let reason = self.status.lock().last_error.clone();
            let reason = reason.filter(|_| self.replay_on.load(Ordering::Relaxed));
            return Err(reason.unwrap_or_else(|| REPLAY_OFF.to_string()));
        }
        let res = self.ask(10, |reply| EngineCommand::SaveReplay {
            duration_secs,
            out_path,
            reply,
        })?;
        self.emit_status();
        res
    }

    /// Drops an `Alt+M` timeline bookmark into the active recording or replay buffer timeline.
    pub fn add_marker(&self, label: Option<String>) -> Result<TimelineMarker, String> {
        self.ask(2, |reply| EngineCommand::AddMarker { label, reply })
    }

    /// Starts over, so that the desktop asks again which screen or window to record.
    pub fn pick_screen_again(&self, config: &AppConfig) -> Result<(), String> {
        let _lifecycle = self.lifecycle.lock();
        if self.status.lock().state == RecorderState::Recording {
            return Err("Stop the recording first".to_string());
        }
        self.stop_worker();
        qlen_capture::forget_picked_screen();
        if config.instant_replay_enabled {
            self.ensure_worker_started(config)?;
        }
        self.emit_status();
        Ok(())
    }

    /// Hot-reloads configuration immediately without restarting the daemon.
    pub fn apply_config(&self, config: &AppConfig) {
        let _lifecycle = self.lifecycle.lock();
        self.replay_on
            .store(config.instant_replay_enabled, Ordering::Relaxed);
        if self.status.lock().state == RecorderState::Recording {
            // Never interrupt an in-flight recording. The caller applies the config again when it
            // stops. Live HUD/tray state (e.g. `show_hud_pill`) still updates now.
            self.emit_status();
            return;
        }
        if !config.instant_replay_enabled {
            self.stop_worker();
            self.emit_status();
            return;
        }
        let needs_restart = self
            .running_fingerprint()
            .is_none_or(|fp| fp != config_capture_fingerprint(config));
        if needs_restart {
            self.stop_worker();
            if let Err(err) = self.ensure_worker_started(config) {
                warn!(error = %err, "Failed to re-arm capture engine after config change");
            }
        }
        // Always emit status so non-restart settings like `show_hud_pill` apply live immediately.
        self.emit_status();
    }

    /// Cleanly finalizes any active recording and stops the worker thread on daemon shutdown.
    pub fn shutdown(&self) {
        // Ends a start that is still waiting for the OS, so quitting never hangs on it.
        self.shutting_down.store(true, Ordering::SeqCst);
        let _lifecycle = self.lifecycle.lock();
        let _ = self.stop_recording_locked(false);
        self.stop_worker();
        self.emit_status();
    }

    /// Config fingerprint of the live worker, or `None` if there is none.
    fn running_fingerprint(&self) -> Option<String> {
        let guard = self.worker.lock();
        let handle = guard.as_ref()?;
        (!handle.join.is_finished()).then(|| handle.config_fingerprint.clone())
    }

    /// Callers hold `lifecycle`.
    fn stop_worker(&self) {
        let taken = self.worker.lock().take();
        if let Some(handle) = taken {
            handle.stop_flag.store(true, Ordering::SeqCst);
            let _ = handle.tx.send(EngineCommand::StopWorker);
            // A graphics driver that hangs must not hang Qlen too.
            let deadline = Instant::now() + STOP_TIMEOUT;
            while !handle.join.is_finished() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(2));
            }
            if handle.join.is_finished() {
                let _ = handle.join.join();
            } else {
                warn!("The capture engine did not stop");
            }
        }
        *self.status.lock() = LiveEngineStatus::default();
    }

    /// Callers hold `lifecycle`.
    fn ensure_worker_started(&self, config: &AppConfig) -> Result<(), String> {
        self.replay_on
            .store(config.instant_replay_enabled, Ordering::Relaxed);
        if self.running_fingerprint().is_some() {
            return Ok(());
        }
        if self.shutting_down.load(Ordering::Relaxed) {
            return Err("Qlen is shutting down".to_string());
        }

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let ctx = WorkerContext {
            cfg: config.clone(),
            stop_flag: Arc::clone(&stop_flag),
            replay_on: Arc::clone(&self.replay_on),
            status: Arc::clone(&self.status),
            state_listener: self.state_listener.lock().clone(),
            writers: Mutex::default(),
        };
        let join = thread::Builder::new()
            .name("qlen-capture-engine".into())
            .spawn(move || {
                capture_engine_worker(&ctx, &cmd_rx, init_tx);
                // Quitting must not cut off a file that is still being written.
                for writer in ctx.writers.into_inner() {
                    let _ = writer.join();
                }
                release_unused_memory();
            })
            .map_err(|e| format!("failed to spawn capture engine thread: {e}"))?;

        // Picking a screen in the desktop's own dialog takes the user longer. Waits in short slices,
        // so that Qlen can still quit.
        let init_timeout = Duration::from_secs(if desktop_picks_screen() { 90 } else { 8 });
        let deadline = Instant::now() + init_timeout;
        let started = loop {
            match init_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(res) => break res,
                Err(mpsc::RecvTimeoutError::Timeout)
                    if !self.shutting_down.load(Ordering::Relaxed) && Instant::now() < deadline => {
                }
                Err(_) if self.shutting_down.load(Ordering::Relaxed) => {
                    // Do not wait for a desktop portal call that is still open. The worker exits by
                    // itself when the call returns, and publishes nothing by then.
                    stop_flag.store(true, Ordering::SeqCst);
                    return Err("Qlen is shutting down".to_string());
                }
                Err(_) => {
                    let err = "Screen capture takes long to start".to_string();
                    {
                        let mut st = self.status.lock();
                        if let Ok(res) = init_rx.try_recv() {
                            break res;
                        }
                        drop(init_rx);
                        st.state = RecorderState::Error;
                        st.last_error = Some(err.clone());
                    }
                    // With replay on, the worker goes on: a PC that just booted can be this slow.
                    if config.instant_replay_enabled {
                        break Err(err);
                    }
                    stop_flag.store(true, Ordering::SeqCst);
                    self.emit_status();
                    return Err(err);
                }
            }
        };
        if started.is_err() && !config.instant_replay_enabled {
            // Nothing to retry. The worker is on its way out, and must not look alive to the next
            // start.
            let _ = join.join();
            self.emit_status();
            return started;
        }
        // Kept after a failed start too: with replay on, the worker keeps trying.
        *self.worker.lock() = Some(WorkerHandle {
            tx: cmd_tx,
            stop_flag,
            join,
            config_fingerprint: config_capture_fingerprint(config),
        });
        self.emit_status();
        started
    }
}

impl Drop for LiveCaptureEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// What the worker thread shares with the engine that started it.
struct WorkerContext {
    cfg: AppConfig,
    stop_flag: Arc<AtomicBool>,
    replay_on: Arc<AtomicBool>,
    status: Arc<Mutex<LiveEngineStatus>>,
    state_listener: Option<StateListener>,
    /// Threads that still write a file. The worker waits for them before it ends.
    writers: Mutex<Vec<thread::JoinHandle<()>>>,
}

impl WorkerContext {
    fn add_writer(&self, writer: thread::JoinHandle<()>) {
        let mut writers = self.writers.lock();
        writers.retain(|w| !w.is_finished());
        writers.push(writer);
    }

    fn stopping(&self) -> bool {
        self.stop_flag.load(Ordering::Relaxed)
    }

    /// Changes the shared status. A worker that was told to stop, or given up on, stays silent.
    fn update_status(&self, change: impl FnOnce(&mut LiveEngineStatus)) {
        if !self.stopping() {
            change(&mut self.status.lock());
        }
    }

    fn notify(&self) {
        if self.stopping() {
            return;
        }
        let snap = self.status.lock().clone();
        if let Some(cb) = &self.state_listener {
            cb(snap);
        }
    }
}

/// Why a capture session could not go on.
enum SessionEnd {
    /// The engine asked for it.
    Stopped,
    /// The chosen window is not open. Not a fault, just wait for it.
    WaitingForWindow(String),
    /// The user does not want to share the screen. Wait until they start a recording.
    Declined(String),
    Failed(String),
}

impl SessionEnd {
    fn from_capture(what: &str, err: &CaptureError) -> Self {
        match err {
            CaptureError::Declined(reason) => Self::Declined(reason.clone()),
            _ => Self::Failed(format!("{what}: {err}")),
        }
    }
}

struct StartRequest {
    out_path: PathBuf,
    reply: mpsc::SyncSender<Result<PathBuf, String>>,
}

/// Graphics drivers keep their memory after the last device is gone. Give it back once, so an idle
/// Qlen is small again.
pub(crate) fn release_unused_memory() {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Restarts the timers that turn the screen off and put the PC to sleep, as a key press does. A
/// recording must go on when nobody touches the PC. Nothing to undo when it ends.
/// shortcut: Windows only, macOS and Linux need their own call.
fn keep_pc_awake() {
    #[cfg(target_os = "windows")]
    unsafe {
        use windows::Win32::System::Power::{
            SetThreadExecutionState, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
        };
        let _ = SetThreadExecutionState(ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED);
    }
}

/// Runs capture sessions until told to stop. With replay on, a session that breaks is started
/// again after a short wait.
fn capture_engine_worker(
    ctx: &WorkerContext,
    cmd_rx: &mpsc::Receiver<EngineCommand>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
) {
    let mut init_tx = Some(init_tx);
    let mut pending: Option<StartRequest> = None;
    let mut failures = 0u32;
    loop {
        let session_start = Instant::now();
        let end = run_capture_session(ctx, cmd_rx, &mut init_tx, &mut pending);
        let declined = matches!(end, SessionEnd::Declined(_));
        let (state, reason) = match end {
            SessionEnd::Stopped => return,
            SessionEnd::WaitingForWindow(reason) | SessionEnd::Declined(reason) => {
                (RecorderState::Idle, reason)
            }
            SessionEnd::Failed(reason) => (RecorderState::Error, reason),
        };
        if let Some(req) = pending.take() {
            let _ = req.reply.send(Err(reason.clone()));
        }

        // Tell the user once, not on every retry.
        let is_news = {
            let st = ctx.status.lock();
            st.state != state || st.last_error.as_ref() != Some(&reason)
        };
        if is_news {
            warn!(reason = %reason, "Capture is not running");
            release_unused_memory();
            ctx.update_status(|st| {
                *st = LiveEngineStatus {
                    state,
                    last_error: Some(reason.clone()),
                    ..Default::default()
                };
            });
        }
        // A failed first start is reported by the caller that waits for it.
        let heard = init_tx
            .take()
            .is_some_and(|tx| tx.send(Err(reason.clone())).is_ok());
        if is_news && !heard {
            ctx.notify();
        }
        // The number of a closed window never comes back, except for another window.
        let gone = declined
            || matches!(&ctx.cfg.capture_target,
            CaptureTargetConfig::Window { title_hint } if is_window_number(title_hint));
        if !ctx.replay_on.load(Ordering::Relaxed) || (gone && state == RecorderState::Idle) {
            return;
        }

        if session_start.elapsed() > Duration::from_secs(60) {
            failures = 0;
        }
        let delay = if state == RecorderState::Idle {
            Duration::from_secs(2)
        } else {
            retry_delay(failures)
        };
        failures = failures.saturating_add(1);

        // Blocks without using the CPU. A command that needs capture ends the wait early.
        let retry_at = Instant::now() + delay;
        while !ctx.stopping() {
            match cmd_rx.recv_timeout(retry_at.saturating_duration_since(Instant::now())) {
                Ok(EngineCommand::StartRecording { out_path, reply }) => {
                    pending = Some(StartRequest { out_path, reply });
                    break;
                }
                Ok(EngineCommand::SaveReplay { reply, .. }) => {
                    let _ = reply.send(Err(reason.clone()));
                }
                Ok(EngineCommand::StopRecording { reply }) => {
                    let _ = reply.send(Err("no active recording".into()));
                }
                // Dropping the reply channel tells the caller that no bookmark was set.
                Ok(EngineCommand::AddMarker { .. }) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                Ok(EngineCommand::StopWorker) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
            }
        }
        if ctx.stopping() {
            return;
        }
    }
}

/// Long enough to write the rest of a recording to a slow drive.
const STOP_TIMEOUT: Duration = Duration::from_secs(20);

const MIN_FREE_TO_START_BYTES: u64 = 500 * 1024 * 1024;
const MIN_FREE_WHILE_RECORDING_BYTES: u64 = 200 * 1024 * 1024;

const REPLAY_OFF: &str = "Turn on Instant Replay to save clips";

/// Free space for this user on the drive that holds `dir`. `None` when unknown.
/// shortcut: Windows only, elsewhere a full disk is noticed when a write fails.
pub fn free_disk_bytes(dir: &Path) -> Option<u64> {
    #[cfg(target_os = "windows")]
    {
        let wide = windows::core::HSTRING::from(dir);
        let mut free = 0u64;
        unsafe {
            windows::Win32::Storage::FileSystem::GetDiskFreeSpaceExW(
                &wide,
                Some(&mut free),
                None,
                None,
            )
            .ok()?;
        }
        Some(free)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = dir;
        None
    }
}

/// Wait before the next restart: quick at first, then every 30 seconds.
fn retry_delay(failures: u32) -> Duration {
    Duration::from_secs(match failures {
        0 => 1,
        1 => 2,
        2 => 5,
        3 => 10,
        _ => 30,
    })
}

/// What a sidecar says about every file of one capture session.
#[derive(Clone)]
struct SessionInfo {
    fps: u32,
    track_names: Vec<String>,
    capture_mode: CaptureModeKind,
    target_title: Option<String>,
}

type SaveReply = mpsc::SyncSender<Result<SavedMediaInfo, String>>;

enum FileMessage {
    Packet(EncodedPacket),
    Finish {
        vcfg: VideoTrackConfig,
        markers: Vec<TimelineMarker>,
        reply: SaveReply,
    },
}

/// Footage that may wait in memory for a slow drive before the recording stops.
const MAX_UNWRITTEN_BYTES: usize = 256 * 1024 * 1024;

/// Writes a recording on its own thread, so a slow drive never holds up the capture.
struct RecordingFile {
    tx: mpsc::Sender<FileMessage>,
    unwritten: Arc<AtomicUsize>,
    error: Arc<Mutex<Option<String>>>,
}

impl RecordingFile {
    fn spawn(
        mut writer: Fmp4Writer,
        path: PathBuf,
        info: SessionInfo,
    ) -> std::io::Result<(Self, thread::JoinHandle<()>)> {
        let (tx, rx) = mpsc::channel();
        let file = Self {
            tx,
            unwritten: Arc::default(),
            error: Arc::default(),
        };
        let (unwritten, error) = (Arc::clone(&file.unwritten), Arc::clone(&file.error));
        let thread = thread::Builder::new()
            .name("qlen-recording".into())
            .spawn(move || {
                let mut failed = false;
                let mut space_checked = Instant::now();
                for message in rx {
                    match message {
                        FileMessage::Packet(packet) => {
                            unwritten.fetch_sub(packet.data.len(), Ordering::Relaxed);
                            // After an error the file ends there, with everything before it intact.
                            if !failed {
                                if let Err(e) = writer.push_packet(packet) {
                                    failed = true;
                                    *error.lock() = Some(e.to_string());
                                }
                            }
                            if space_checked.elapsed() >= Duration::from_secs(10) {
                                space_checked = Instant::now();
                                let free = path.parent().and_then(free_disk_bytes);
                                // Stop while there is still room to finish the file.
                                if free.is_some_and(|free| free < MIN_FREE_WHILE_RECORDING_BYTES) {
                                    *error.lock() = Some("the drive is almost full".into());
                                }
                            }
                        }
                        FileMessage::Finish {
                            vcfg,
                            markers,
                            reply,
                        } => {
                            let _ =
                                reply.send(finish_recording(writer, path, &info, &vcfg, &markers));
                            return;
                        }
                    }
                }
            })?;
        Ok((file, thread))
    }

    fn push(&self, packet: EncodedPacket) -> Result<(), String> {
        if let Some(e) = self.error.lock().take() {
            return Err(e);
        }
        let len = packet.data.len();
        if self.unwritten.fetch_add(len, Ordering::Relaxed) > MAX_UNWRITTEN_BYTES {
            return Err("the drive is too slow for this quality".into());
        }
        self.tx
            .send(FileMessage::Packet(packet))
            .map_err(|_| "the file writer stopped".into())
    }

    fn finish(self, vcfg: VideoTrackConfig, markers: Vec<TimelineMarker>, reply: SaveReply) {
        let _ = self.tx.send(FileMessage::Finish {
            vcfg,
            markers,
            reply,
        });
    }
}

/// Closes the file and writes its sidecar.
fn finish_recording(
    writer: Fmp4Writer,
    path: PathBuf,
    info: &SessionInfo,
    vcfg: &VideoTrackConfig,
    markers: &[TimelineMarker],
) -> Result<SavedMediaInfo, String> {
    let duration_ms = writer
        .finalize()
        .map_err(|e| format!("Cannot finish the recording: {e}"))?;
    if duration_ms == 0 {
        // Stopped before the first picture came out of the encoder.
        let _ = fs::remove_file(&path);
        return Err("The recording was too short to save".into());
    }
    write_sidecar_for_output(&path, duration_ms, vcfg, info, markers);
    info!(path = %path.display(), duration_ms, "Finalized crash-safe recording");
    Ok(SavedMediaInfo {
        file_name: file_name_of(&path),
        duration_ms,
        size_bytes: fs::metadata(&path).map(|m| m.len()).unwrap_or(0),
        markers_count: markers.len(),
        is_clip: false,
        path,
    })
}

struct ActiveRecordingSession {
    path: PathBuf,
    file: RecordingFile,
    started_at: Instant,
    markers: Vec<TimelineMarker>,
    last_hud_tick_sec: u64,
    /// Set when the user stops: time of the last frame that belongs to the file.
    stopping: Option<(i64, SaveReply)>,
}

/// Where encoded packets go: the replay ring if Instant Replay is on, and the file while recording.
struct PacketSink {
    ring: EncodedPacketRing,
    replay_on: Arc<AtomicBool>,
    last_video_pts_us: i64,
    rec: Option<ActiveRecordingSession>,
    /// First write error of the current recording.
    write_error: Option<String>,
}

impl PacketSink {
    fn push(&mut self, packets: Vec<EncodedPacket>) {
        let replay_on = self.replay_on.load(Ordering::Relaxed);
        if !replay_on {
            self.ring.clear();
        }
        for p in packets {
            if p.media == MediaKind::Video {
                self.last_video_pts_us = p.pts_us;
            }
            if let Some(rec) = self.rec.as_mut().filter(|_| self.write_error.is_none()) {
                self.write_error = rec.file.push(p.clone()).err();
            }
            if replay_on {
                self.ring.push(p);
            }
        }
    }
}

struct AudioTrackPipeline {
    stream: Box<dyn AudioCaptureStream>,
    encoder: Box<dyn AudioEncoder>,
    name: String,
    limiter: Option<SoftKneeLimiter>,
    /// Samples encoded so far. This alone decides where the next sample lands on the timeline.
    frames: i64,
    in_mix: bool,
    /// Another track of the mix has this sound too right now.
    doubled: bool,
}

/// The "Full Mix" track: everything the viewer should hear, in one track that every player plays.
struct FullMix {
    encoder: Box<dyn AudioEncoder>,
    limiter: SoftKneeLimiter,
    /// Sum of the tracks from `start_frame` on, stereo interleaved.
    pending: Vec<f32>,
    start_frame: i64,
}

impl FullMix {
    fn add(&mut self, at_frame: i64, stereo: &[f32]) {
        let base = ((at_frame - self.start_frame).max(0) * 2) as usize;
        if self.pending.len() < base + stereo.len() {
            self.pending.resize(base + stereo.len(), 0.0);
        }
        for (dst, s) in self.pending[base..].iter_mut().zip(stereo) {
            *dst += s;
        }
    }

    /// Takes the part that every track has reached. `ready_to` is the slowest track.
    fn take_ready(&mut self, ready_to: i64) -> Option<(i64, Vec<f32>)> {
        let n = ((ready_to - self.start_frame).max(0) * 2) as usize;
        let n = n.min(self.pending.len());
        if n == 0 {
            return None;
        }
        let mut out: Vec<f32> = self.pending.drain(..n).collect();
        self.limiter.process_in_place(&mut out);
        let at = self.start_frame;
        self.start_frame += (n / 2) as i64;
        Some((at, out))
    }
}

/// All audio of one capture session.
struct AudioRig {
    tracks: Vec<AudioTrackPipeline>,
    mix: Option<FullMix>,
}

impl AudioRig {
    fn start(
        cfg: &AppConfig,
        cap_backend: &dyn CaptureBackend,
        aud_backend: &dyn AudioBackend,
        target_pid: Option<u32>,
    ) -> Self {
        let mut rig = Self {
            tracks: Vec::new(),
            mix: None,
        };
        let bitrate_bps = audio_bitrate_kbps(cfg) * 1_000;
        // Track 1 is reserved for the mix. Players show the tracks in this order.
        let mut next_track_id = 2u8;
        let mut add =
            |rig: &mut Self, name: &str, stream: Box<dyn AudioCaptureStream>, limit: bool| {
                match aud_backend.create_aac_encoder(
                    next_track_id,
                    name,
                    TARGET_SAMPLE_RATE,
                    bitrate_bps,
                ) {
                    Ok(encoder) => {
                        next_track_id += 1;
                        rig.tracks.push(AudioTrackPipeline {
                            stream,
                            encoder,
                            name: name.to_string(),
                            limiter: limit.then(SoftKneeLimiter::default),
                            frames: 0,
                            in_mix: false,
                            doubled: false,
                        });
                    }
                    Err(err) => warn!(track = name, error = %err, "Audio encoder failed to start"),
                }
            };

        // Game audio when a window is captured, otherwise everything the PC plays.
        if cfg.audio.capture_system_mix || cfg.audio.capture_game_track {
            let excluded = app_hint(cap_backend, cfg.audio.excluded_app_hint.as_deref());
            let per_app = if let Some(pid) = target_pid.filter(|_| cfg.audio.capture_game_track) {
                Some((
                    AudioSourceSpec::ProcessLoopback {
                        pid,
                        include_tree: true,
                    },
                    "Game Audio".to_string(),
                ))
            } else {
                excluded.and_then(|(app, pid)| {
                    Some((
                        app_loopback_spec(&app, pid, false)?,
                        format!("System Audio (excl. {app})"),
                    ))
                })
            };
            let started = per_app
                .and_then(|(spec, name)| {
                    let stream = aud_backend.start_capture(spec, false, false, false);
                    if let Err(err) = &stream {
                        warn!(error = %err, "Per-app audio is not available, recording all system audio");
                    }
                    Some((stream.ok()?, name))
                })
                .or_else(|| {
                    let spec = AudioSourceSpec::SystemLoopback;
                    match aud_backend.start_capture(spec, false, false, false) {
                        Ok(stream) => Some((stream, "System Audio".to_string())),
                        Err(err) => {
                            warn!(error = %err, "System audio failed to start");
                            None
                        }
                    }
                });
            if let Some((stream, name)) = started {
                add(&mut rig, &name, stream, cfg.audio.mix_limiter_enabled);
            }
        }

        // Optional voice chat app on its own track (e.g. Discord / TeamSpeak).
        if cfg.audio.capture_comms_track {
            if let Some((app, pid)) = app_hint(cap_backend, cfg.audio.comms_app_hint.as_deref()) {
                if let Some(spec) = app_loopback_spec(&app, pid, true)
                    .filter(|_| target_pid.is_none() || target_pid != pid)
                {
                    match aud_backend.start_capture(spec, false, false, false) {
                        Ok(stream) => add(
                            &mut rig,
                            &format!("Comms: {app}"),
                            stream,
                            cfg.audio.mix_limiter_enabled,
                        ),
                        Err(err) => warn!(error = %err, "Voice chat track is not available"),
                    }
                }
            }
        }

        if let Some(spec) = mic_source(&cfg.audio.mic_mode, aud_backend) {
            match aud_backend.start_capture(
                spec,
                cfg.audio.xlr_auto_center,
                cfg.audio.mic_gate_enabled,
                cfg.audio.clean_mic_rnnoise,
            ) {
                Ok(stream) => add(&mut rig, "Microphone", stream, false),
                Err(err) => warn!(error = %err, "Microphone failed to start"),
            }
        }

        // One audible source needs no mix: its own track already is the full mix.
        let in_mix = audio_tracks_in_mix(&rig.track_names());
        if in_mix.len() > 1 {
            match aud_backend.create_aac_encoder(
                1,
                FULL_MIX_TRACK_NAME,
                TARGET_SAMPLE_RATE,
                bitrate_bps,
            ) {
                Ok(encoder) => {
                    for &i in &in_mix {
                        rig.tracks[i].in_mix = true;
                    }
                    rig.mix = Some(FullMix {
                        encoder,
                        limiter: SoftKneeLimiter::default(),
                        pending: Vec::new(),
                        start_frame: 0,
                    });
                }
                Err(err) => warn!(error = %err, "Full Mix encoder failed to start"),
            }
        }
        rig
    }

    fn track_names(&self) -> Vec<String> {
        self.mix
            .iter()
            .map(|_| FULL_MIX_TRACK_NAME.to_string())
            .chain(self.tracks.iter().map(|t| t.name.clone()))
            .collect()
    }

    fn track_configs(&self) -> Vec<AudioTrackConfig> {
        let mix = self.mix.iter().map(|m| m.encoder.track_config());
        mix.chain(self.tracks.iter().map(|t| t.encoder.track_config()))
            .collect()
    }

    /// Encodes everything captured since the last call and keeps each track on the video clock.
    fn pump(&mut self, base_pts_us: i64, video_pts_us: i64, sink: &mut PacketSink) {
        // Large enough for one silent video frame at 15 fps.
        static SILENCE: [f32; 4096 * 2] = [0.0; 4096 * 2];
        let Self { tracks, mix } = self;
        // Then the first track already holds the voice chat, and the mix must not get it twice.
        let all_apps = tracks.first().is_some_and(|t| t.stream.records_all_apps());
        for track in tracks.iter_mut().filter(|t| t.name.starts_with("Comms: ")) {
            track.doubled = all_apps;
        }
        for track in tracks.iter_mut() {
            for mut chunk in track.stream.drain_packets() {
                if let Some(limiter) = &mut track.limiter {
                    limiter.process_in_place(&mut chunk.stereo_f32);
                }
                let chunk_pts = (chunk.pts_us - base_pts_us).max(0);
                // Fill any gap (silence, device reconnect) with exact silence, so the samples in
                // the MP4 stay on the video timeline.
                let mut pad = compute_audio_gap_pad_frames(
                    frames_to_us(track.frames),
                    chunk_pts,
                    TARGET_SAMPLE_RATE,
                );
                while pad > 0 {
                    let take = pad.min(SILENCE.len() / 2);
                    track.encode(&SILENCE[..take * 2], mix, sink);
                    pad -= take;
                }
                let skip = align_chunk_to_clock(
                    frames_to_us(track.frames),
                    chunk_pts,
                    &mut chunk.stereo_f32,
                );
                track.encode(&chunk.stereo_f32[skip * 2..], mix, sink);
            }
            // Loopback devices send nothing while nothing plays. Fill in silence, but only after
            // >= 120 ms, so late Bluetooth/Sonar/WASAPI bursts never get false silence.
            let step = (TARGET_SAMPLE_RATE / 60) as usize;
            let mut fills = 0;
            while fills < 64
                && should_inject_silence(
                    frames_to_us(track.frames),
                    video_pts_us,
                    frames_to_us(step as i64),
                    AUDIO_SILENCE_GRACE_US,
                )
            {
                track.encode(&SILENCE[..step * 2], mix, sink);
                fills += 1;
            }
        }
        if let Some(mix) = mix {
            let slowest = tracks.iter().filter(|t| t.in_mix).map(|t| t.frames).min();
            if let Some((at, pcm)) = mix.take_ready(slowest.unwrap_or(0)) {
                if let Ok(packets) = mix.encoder.encode_stereo_f32(&pcm, frames_to_us(at)) {
                    sink.push(packets);
                }
            }
        }
    }

    /// Throws away what was captured while the video encoder was starting.
    fn discard_backlog(&mut self) {
        for t in &mut self.tracks {
            let _ = t.stream.drain_packets();
        }
    }

    fn flush(&mut self, sink: &mut PacketSink) {
        let encoders = self.mix.iter_mut().map(|m| &mut m.encoder);
        for encoder in encoders.chain(self.tracks.iter_mut().map(|t| &mut t.encoder)) {
            if let Ok(tail) = encoder.flush() {
                sink.push(tail);
            }
        }
    }
}

impl Drop for AudioRig {
    fn drop(&mut self) {
        for t in &mut self.tracks {
            t.stream.stop();
        }
    }
}

impl AudioTrackPipeline {
    fn encode(&mut self, stereo: &[f32], mix: &mut Option<FullMix>, sink: &mut PacketSink) {
        if stereo.is_empty() {
            return;
        }
        if let Some(mix) = mix.as_mut().filter(|_| self.in_mix && !self.doubled) {
            mix.add(self.frames, stereo);
        }
        if let Ok(packets) = self
            .encoder
            .encode_stereo_f32(stereo, frames_to_us(self.frames))
        {
            sink.push(packets);
        }
        self.frames += (stereo.len() / 2) as i64;
    }
}

fn mic_source(mode: &MicInputMode, aud_backend: &dyn AudioBackend) -> Option<AudioSourceSpec> {
    match mode {
        MicInputMode::None => None,
        MicInputMode::Specific(id) => Some(AudioSourceSpec::MicDevice(id.clone())),
        MicInputMode::AutoSafe => {
            let devices = aud_backend.list_devices().unwrap_or_default();
            if aud_backend.bluetooth_headset_warning(&devices).is_some() {
                warn!("Skipping default Bluetooth mic under AutoSafe to preserve Hi-Fi A2DP audio");
                return None;
            }
            #[cfg(target_os = "windows")]
            let has_mic = qlen_audio::win::wasapi::has_active_mic_endpoint();
            #[cfg(not(target_os = "windows"))]
            let has_mic = true;
            has_mic.then_some(AudioSourceSpec::DefaultMic)
        }
    }
}

/// Resolves the app a user picked to its process name, plus its process id if it runs right now.
fn app_hint(cap_backend: &dyn CaptureBackend, hint: Option<&str>) -> Option<(String, Option<u32>)> {
    let hint = hint.map(str::trim).filter(|h| !h.is_empty())?;
    let windows = cap_backend.enumerate_windows().unwrap_or_default();
    Some(match pick_window(windows, hint) {
        Some(w) if !w.process_name.is_empty() => (w.process_name, Some(w.pid)),
        Some(w) => (w.title, Some(w.pid)),
        None => (hint.to_string(), None),
    })
}

/// On Windows the audio thread follows the app by name, so it may start later or restart.
#[cfg(target_os = "windows")]
fn app_loopback_spec(app: &str, _pid: Option<u32>, include: bool) -> Option<AudioSourceSpec> {
    Some(AudioSourceSpec::AppLoopback {
        process_name: app.to_string(),
        include,
    })
}

/// Leaving one app out only works on Windows.
#[cfg(not(target_os = "windows"))]
fn app_loopback_spec(_app: &str, pid: Option<u32>, include: bool) -> Option<AudioSourceSpec> {
    pid.filter(|_| include)
        .map(|pid| AudioSourceSpec::ProcessLoopback {
            pid,
            include_tree: true,
        })
}

/// Whether the encoder is fast enough to make up for a stall.
struct Pace {
    frame_period: Duration,
    /// Recent average.
    encode_time: Duration,
}

impl Pace {
    fn add(&mut self, encode_time: Duration) {
        // One long stall says little about the speed, so it counts as two frames at most.
        self.encode_time = (self.encode_time * 7 + encode_time.min(self.frame_period * 2)) / 8;
    }

    /// After a stall up to half a second is filled with repeated frames, so the video has no hole.
    /// An encoder that is always too slow would only fall behind the sound. It skips frames.
    fn max_frames_behind(&self) -> u32 {
        if self.encode_time * 4 < self.frame_period * 3 {
            (500 / self.frame_period.as_millis().max(1)) as u32
        } else {
            4
        }
    }
}

/// Time of a frame, without the drift that adding up a rounded frame length gives.
fn frame_pts_us(frame_idx: u64, fps: u32) -> i64 {
    (frame_idx * 1_000_000 / u64::from(fps)) as i64
}

fn audio_bitrate_kbps(cfg: &AppConfig) -> u32 {
    cfg.audio.bitrate_kbps.clamp(96, 320)
}

/// Memory for the whole replay length at the chosen quality, up to the user's limit.
fn replay_ring_mb(cfg: &AppConfig, video_kbps: u32, audio_tracks: usize) -> u32 {
    let kbps = u64::from(video_kbps) + u64::from(audio_bitrate_kbps(cfg)) * audio_tracks as u64;
    // The ring keeps 5 extra seconds. Encoders overshoot their bitrate by up to a fifth.
    let secs = u64::from(cfg.replay_duration_secs.clamp(5, 600)) + 5;
    let needed_mb = kbps * secs * 6 / 5 / 8 / 1024 + 8;
    u32::try_from(needed_mb)
        .unwrap_or(u32::MAX)
        .min(cfg.replay_max_ram_mb)
}

/// One run of capture, from opening the screen or window until it ends.
fn run_capture_session(
    ctx: &WorkerContext,
    cmd_rx: &mpsc::Receiver<EngineCommand>,
    init_tx: &mut Option<mpsc::SyncSender<Result<(), String>>>,
    pending: &mut Option<StartRequest>,
) -> SessionEnd {
    let cfg = &ctx.cfg;
    let cap_backend = default_capture_backend();
    let enc_backend = default_encode_backend();
    let aud_backend = default_audio_backend();

    let wanted = if desktop_picks_screen() {
        &CaptureTargetConfig::PrimaryMonitor
    } else {
        &cfg.capture_target
    };
    let (target, capture_mode, target_pid, target_title) =
        match resolve_capture_target(&*cap_backend, wanted) {
            Ok(t) => t,
            Err(reason) => return SessionEnd::WaitingForWindow(reason),
        };
    let fps = cfg.fps.clamp(15, 240);

    let mut stream = match cap_backend.start(CaptureSessionConfig {
        target,
        fps,
        capture_cursor: cfg.capture_cursor,
        hdr_mode: cfg.hdr_mode,
    }) {
        Ok(s) => s,
        Err(err) => return SessionEnd::from_capture("Screen capture failed to start", &err),
    };
    let (width, height) = stream.dimensions();

    // Grab the initial compositor frame (up to 2s) to warm up the hardware encoder.
    let mut latest_frame: CapturedFrame = match stream.next_frame(2000) {
        Ok(f) => f,
        Err(err) => {
            stream.stop();
            return SessionEnd::from_capture("No picture from the screen", &err);
        }
    };
    latest_frame.pts_us = 0;

    // Falls back to H.264 if the GPU has no HEVC/AV1 encoder, or its driver fails on first use.
    let start_encoder = |codec: VideoCodec| -> Result<_, String> {
        let mut enc = enc_backend
            .create_encoder(VideoEncoderConfig {
                width,
                height,
                fps_num: fps,
                fps_den: 1,
                codec,
                bitrate_bps: cfg.video_kbps(codec, width, height) * 1_000,
                keyframe_interval_secs: cfg.keyframe_interval_secs.clamp(1, 5),
                // Windows looks at every frame. Elsewhere the clip gets its colours here, and must
                // not say HDR when the screen is not.
                hdr_mode: if cfg!(windows) || latest_frame.color_space.is_hdr() {
                    cfg.hdr_mode
                } else {
                    HdrMode::ToneMapSdr
                },
            })
            .map_err(|e| e.to_string())?;
        let packets = enc.encode(&latest_frame, true).map_err(|e| e.to_string())?;
        Ok((enc, packets))
    };
    let started = start_encoder(cfg.video_codec).or_else(|err| {
        if cfg.video_codec == VideoCodec::H264 {
            return Err(err);
        }
        warn!(codec = ?cfg.video_codec, error = %err, "Requested codec unavailable; falling back to H.264");
        start_encoder(VideoCodec::H264)
    });
    let (mut encoder, warmup_packets) = match started {
        Ok(v) => v,
        Err(err) => {
            stream.stop();
            return SessionEnd::Failed(format!("Video encoder failed to start: {err}"));
        }
    };
    let encoder_name = encoder.capability().display_name.clone();
    let codec_fallback = (encoder.capability().codec != cfg.video_codec).then_some(cfg.video_codec);

    let mut audio = AudioRig::start(cfg, &*cap_backend, &*aud_backend, target_pid);
    audio.discard_backlog();
    let track_names = audio.track_names();

    if ctx.stopping() {
        stream.stop();
        return SessionEnd::Stopped;
    }

    let mut sink = PacketSink {
        ring: EncodedPacketRing::new(
            cfg.replay_duration_secs.clamp(5, 600),
            // H.264 needs the most, and the encoder may have fallen back to it.
            replay_ring_mb(
                cfg,
                cfg.video_kbps(VideoCodec::H264, width, height),
                track_names.len(),
            ),
        ),
        replay_on: Arc::clone(&ctx.replay_on),
        last_video_pts_us: 0,
        rec: None,
        write_error: None,
    };
    sink.push(warmup_packets);

    let mut heard = false;
    ctx.update_status(|st| {
        // In one step, so a start that is given up right now cannot overwrite this status.
        heard = init_tx.take().is_some_and(|tx| tx.send(Ok(())).is_ok());
        *st = LiveEngineStatus {
            state: RecorderState::Buffering,
            encoder_name: Some(encoder_name.clone()),
            codec_fallback,
            capture_dimensions: Some((width, height)),
            ..Default::default()
        };
    });
    // After a restart, or a start that took long, nobody is waiting: tell the tray.
    if !heard {
        ctx.notify();
    }
    info!(
        encoder = %encoder_name,
        width,
        height,
        fps,
        audio_tracks = ?track_names,
        "Live capture engine armed"
    );

    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let frame_period_us = (1_000_000i64 / i64::from(fps)).max(1);
    let keyframe_interval_frames =
        u64::from(fps) * u64::from(cfg.keyframe_interval_secs.clamp(1, 5));
    let mut frame_idx: u64 = 1;
    let mut next_keyframe = keyframe_interval_frames;
    let mut last_video_pts_us: i64 = 0;
    // Starting an encoder can take over a second. That time is not part of the video.
    let base_pts_us = shared_monotonic_us();
    let mut next_tick = Instant::now() + frame_period;
    let mut pace = Pace {
        frame_period,
        encode_time: Duration::ZERO,
    };
    let mut force_next_keyframe = false;
    let mut replay_markers: Vec<(i64, TimelineMarker)> = Vec::new();
    let mut last_stats_sync = Instant::now();
    let mut consecutive_encode_errs: u32 = 0;

    let session_info = SessionInfo {
        fps,
        track_names,
        capture_mode,
        target_title,
    };

    let end = 'session: loop {
        // 1. Process any pending control commands without blocking the frame cadence.
        loop {
            let cmd = match pending.take() {
                Some(StartRequest { out_path, reply }) => {
                    EngineCommand::StartRecording { out_path, reply }
                }
                None => match cmd_rx.try_recv() {
                    Ok(cmd) => cmd,
                    Err(mpsc::TryRecvError::Empty) => break,
                    Err(mpsc::TryRecvError::Disconnected) => break 'session SessionEnd::Stopped,
                },
            };
            match cmd {
                EngineCommand::StopWorker => break 'session SessionEnd::Stopped,
                EngineCommand::StartRecording { out_path, reply } => {
                    if sink.rec.is_some() {
                        let _ = reply.send(Err("recording already in progress".into()));
                        continue;
                    }
                    match Fmp4Writer::create_with_audio(
                        &out_path,
                        encoder.track_config(),
                        audio.track_configs(),
                    ) {
                        Ok(writer) => {
                            let file = match RecordingFile::spawn(
                                writer,
                                out_path.clone(),
                                session_info.clone(),
                            ) {
                                Ok((file, writer)) => {
                                    ctx.add_writer(writer);
                                    file
                                }
                                Err(e) => {
                                    let _ = reply.send(Err(format!("Cannot record: {e}")));
                                    continue;
                                }
                            };
                            force_next_keyframe = true;
                            sink.write_error = None;
                            sink.rec = Some(ActiveRecordingSession {
                                path: out_path.clone(),
                                file,
                                started_at: Instant::now(),
                                markers: Vec::new(),
                                last_hud_tick_sec: 0,
                                stopping: None,
                            });
                            ctx.update_status(|st| {
                                st.state = RecorderState::Recording;
                                st.elapsed_secs = 0;
                                st.active_output_path = Some(out_path.display().to_string());
                                st.markers_in_session = 0;
                                st.last_error = None;
                            });
                            let _ = reply.send(Ok(out_path));
                        }
                        Err(e) => {
                            let _ =
                                reply.send(Err(format!("Cannot write to the clips folder: {e}")));
                        }
                    }
                }
                EngineCommand::StopRecording { reply } => match &mut sink.rec {
                    // The encoder still holds the last few frames. The file is closed below.
                    Some(rec) => rec.stopping = Some((last_video_pts_us, reply)),
                    None => {
                        let _ = reply.send(Err("no active recording".into()));
                    }
                },
                EngineCommand::SaveReplay {
                    duration_secs,
                    out_path,
                    reply,
                } => {
                    if !ctx.replay_on.load(Ordering::Relaxed) {
                        let _ = reply.send(Err(REPLAY_OFF.into()));
                        continue;
                    }
                    let snap = match sink.ring.snapshot_replay(duration_secs) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = reply.send(Err(format!("replay buffer not ready yet: {e}")));
                            continue;
                        }
                    };
                    let vcfg = encoder.track_config();
                    let acfgs = audio.track_configs();
                    let session_info = session_info.clone();
                    let recent_markers = replay_markers.clone();

                    // Offload disk muxing + atomic rename + sidecar write onto a dedicated worker
                    // thread so the 60 fps capture loop NEVER freezes on slow HDDs or OneDrive sync.
                    let spawn_res =
                        thread::Builder::new()
                            .name("qlen-replay-mux".into())
                            .spawn(move || {
                                let mux = match write_fast_start_mp4_to_path(
                                    &out_path,
                                    &vcfg,
                                    &acfgs,
                                    &snap.packets,
                                ) {
                                    Ok(r) => r,
                                    Err(e) => {
                                        let _ = reply
                                            .send(Err(format!("Cannot save the replay clip: {e}")));
                                        return;
                                    }
                                };
                                let size_bytes =
                                    fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                                if size_bytes == 0 {
                                    let _ = reply.send(Err("muxed replay file was empty".into()));
                                    return;
                                }

                                let clip_start_us = snap.origin_pts_us;
                                let clip_end_us = clip_start_us + (mux.duration_ms as i64) * 1_000;
                                let clip_markers: Vec<TimelineMarker> = recent_markers
                                    .iter()
                                    .filter(|(abs_us, _)| {
                                        *abs_us >= clip_start_us && *abs_us <= clip_end_us
                                    })
                                    .map(|(abs_us, m)| TimelineMarker {
                                        t_ms: ((*abs_us - clip_start_us) / 1_000).max(0) as u64,
                                        kind: m.kind,
                                        label: m.label.clone(),
                                    })
                                    .collect();
                                write_sidecar_for_output(
                                    &out_path,
                                    mux.duration_ms,
                                    &vcfg,
                                    &session_info,
                                    &clip_markers,
                                );
                                info!(
                                    path = %out_path.display(),
                                    duration_ms = mux.duration_ms,
                                    size_bytes,
                                    "Saved Instant Replay clip from RAM ring"
                                );
                                let _ = reply.send(Ok(SavedMediaInfo {
                                    file_name: file_name_of(&out_path),
                                    path: out_path,
                                    duration_ms: mux.duration_ms,
                                    size_bytes,
                                    markers_count: clip_markers.len(),
                                    is_clip: true,
                                }));
                            });
                    // The reply channel went into the closure, so the caller gets an error too.
                    match spawn_res {
                        Ok(writer) => ctx.add_writer(writer),
                        Err(e) => warn!(error = %e, "Failed to spawn replay mux worker thread"),
                    }
                }
                EngineCommand::AddMarker { label, reply } => {
                    let abs_us = (shared_monotonic_us() - base_pts_us).max(0);
                    let mut marker = TimelineMarker {
                        t_ms: (abs_us / 1_000) as u64,
                        kind: MarkerKind::Manual,
                        label,
                    };
                    if let Some(rec) = &mut sink.rec {
                        marker.t_ms = rec.started_at.elapsed().as_millis() as u64;
                        rec.markers.push(marker.clone());
                        let count = rec.markers.len();
                        ctx.update_status(|st| st.markers_in_session = count);
                    }
                    replay_markers.push((abs_us, marker.clone()));
                    if replay_markers.len() > 256 {
                        replay_markers.drain(..128);
                    }
                    let _ = reply.send(marker);
                }
            }
        }
        if ctx.stopping() {
            break SessionEnd::Stopped;
        }

        // 2. Pace cleanly to target FPS while pulling the latest compositor frame.
        let wait = next_tick.saturating_duration_since(Instant::now());
        let wait_ms = if wait.is_zero() {
            0
        } else {
            (wait.as_millis() as u32).clamp(1, 20)
        };
        match stream.next_frame(wait_ms) {
            Ok(f) => latest_frame = f,
            Err(CaptureError::Timeout) => {}
            Err(err) => {
                info!(error = %err, "Capture stream ended");
                break if capture_mode == CaptureModeKind::Window {
                    SessionEnd::WaitingForWindow("The captured window was closed".into())
                } else {
                    SessionEnd::from_capture("The display changed", &err)
                };
            }
        }

        let now = Instant::now();
        if now < next_tick {
            continue;
        }
        next_tick += frame_period;

        // 3. Encode zero-copy GPU frame on strictly monotonic CFR-locked timestamps
        // (avoids Windows 1-15ms thread::sleep wakeup jitter AND prevents wall-clock re-anchors
        // under heavy CPU/GPU spikes from ever stepping PTS/DTS backwards).
        let nominal_pts_us = frame_pts_us(frame_idx, fps);
        let wall_pts_us = (shared_monotonic_us() - base_pts_us).max(0);
        if wall_pts_us - last_video_pts_us > MAX_CLOCK_JUMP_US {
            // The PC slept. Start fresh instead of filling hours with silence and a frozen frame.
            break SessionEnd::Failed("Capture was paused while the PC was asleep".into());
        }
        let max_behind_us = frame_period_us * i64::from(pace.max_frames_behind());
        let mut rel_pts_us = if wall_pts_us > nominal_pts_us + max_behind_us {
            // The PC could not keep up. Skip ahead, but stay on whole frames.
            next_tick = now + frame_period;
            frame_idx = (wall_pts_us as u64 * u64::from(fps) / 1_000_000).max(frame_idx);
            frame_pts_us(frame_idx, fps)
        } else {
            nominal_pts_us
        };
        if rel_pts_us <= last_video_pts_us {
            rel_pts_us = last_video_pts_us + frame_period_us;
        }
        last_video_pts_us = rel_pts_us;
        latest_frame.pts_us = rel_pts_us;
        let force_kf = force_next_keyframe || frame_idx >= next_keyframe;
        force_next_keyframe = false;
        if force_kf {
            next_keyframe = frame_idx + keyframe_interval_frames;
        }
        frame_idx = frame_idx.saturating_add(1);

        let encode_started = Instant::now();
        let encoded = encoder.encode(&latest_frame, force_kf);
        pace.add(encode_started.elapsed());
        match encoded {
            Ok(packets) => {
                consecutive_encode_errs = 0;
                sink.push(packets);
            }
            Err(err) => {
                // A recording starts at the next keyframe, so a lost one is asked for again.
                force_next_keyframe |= force_kf;
                consecutive_encode_errs += 1;
                if consecutive_encode_errs == 1 {
                    warn!(error = %err, "Video encode error");
                }
                // A driver reset or update never heals by itself. Rebuild device and encoder.
                if consecutive_encode_errs >= 10 {
                    break SessionEnd::Failed(format!("The video encoder stopped working: {err}"));
                }
            }
        }

        // 4. Drain multi-track audio, encode exact-tick AAC-LC, feed fMP4 + RAM ring.
        audio.pump(base_pts_us, rel_pts_us, &mut sink);

        let last_out = sink.last_video_pts_us;
        let all_out = |r: &mut ActiveRecordingSession| {
            r.stopping.as_ref().is_some_and(|(end, _)| last_out >= *end)
        };
        if let Some(rec) = sink.rec.take_if(all_out) {
            ctx.update_status(|st| {
                st.state = RecorderState::Buffering;
                st.elapsed_secs = 0;
                st.active_output_path = None;
                st.markers_in_session = 0;
                st.last_error = None;
            });
            if let Some((_, reply)) = rec.stopping {
                rec.file.finish(encoder.track_config(), rec.markers, reply);
            }
        }

        // If disk became full (ENOSPC) or inaccessible mid-recording, cleanly finalize all
        // prior intact GOPs, stop the recording, and notify Tray/HUD/UI immediately.
        if let Some(io_err) = sink.write_error.take() {
            if let Some(rec) = sink.rec.take() {
                warn!(
                    path = %rec.path.display(),
                    error = %io_err,
                    "Disk write failed mid-recording; finalizing intact footage and stopping cleanly"
                );
                let reply = match rec.stopping {
                    Some((_, reply)) => reply,
                    None => mpsc::sync_channel(1).0,
                };
                rec.file.finish(encoder.track_config(), rec.markers, reply);
                let reason = format!("Recording stopped (disk full or I/O error): {io_err}");
                if !ctx.replay_on.load(Ordering::Relaxed) {
                    break SessionEnd::Failed(reason);
                }
                // Replay lives in memory, so it goes on.
                ctx.update_status(|st| {
                    st.state = RecorderState::Buffering;
                    st.elapsed_secs = 0;
                    st.active_output_path = None;
                    st.markers_in_session = 0;
                    st.last_error = Some(reason);
                });
                ctx.notify();
            }
        }

        // 5. Tick HUD elapsed recording timer every second & refresh RAM ring telemetry.
        let elapsed_secs = sink.rec.as_ref().map(|r| r.started_at.elapsed().as_secs());
        let hud_tick = match (&mut sink.rec, elapsed_secs) {
            (Some(rec), Some(secs)) if secs != rec.last_hud_tick_sec => {
                rec.last_hud_tick_sec = secs;
                true
            }
            _ => false,
        };
        if hud_tick || last_stats_sync.elapsed() >= Duration::from_secs(1) {
            last_stats_sync = Instant::now();
            let rstats = sink.ring.stats();
            ctx.update_status(|st| {
                st.elapsed_secs = elapsed_secs.unwrap_or(0);
                st.ring_buffered_secs = rstats.duration_us as f64 / 1_000_000.0;
                st.ring_ram_bytes = rstats.byte_len;
            });
        }
        if hud_tick {
            ctx.notify();
            if sink
                .rec
                .as_ref()
                .is_some_and(|r| r.last_hud_tick_sec % 10 == 0)
            {
                keep_pc_awake();
            }
        }
    };

    // Finalize any in-flight recording so zero footage is ever lost, however the session ended.
    let mut saved = false;
    if sink.rec.is_some() {
        if let Ok(tail) = encoder.flush() {
            sink.push(tail);
        }
        audio.flush(&mut sink);
        if let Some(rec) = sink.rec.take() {
            let (reply, finished) = mpsc::sync_channel(1);
            rec.file.finish(encoder.track_config(), rec.markers, reply);
            let result = finished.recv();
            match &result {
                Ok(Ok(_)) => saved = true,
                err => warn!(error = ?err, "Could not finish the recording"),
            }
            if let (Some((_, stop_reply)), Ok(result)) = (rec.stopping, result) {
                let _ = stop_reply.send(result);
            }
        }
    } else {
        let _ = encoder.flush();
    }
    stream.stop();

    let note = |reason: String| {
        if saved {
            format!("{reason}. The recording up to then was saved.")
        } else {
            reason
        }
    };
    match end {
        SessionEnd::Stopped => SessionEnd::Stopped,
        SessionEnd::WaitingForWindow(reason) => SessionEnd::WaitingForWindow(note(reason)),
        SessionEnd::Declined(reason) => SessionEnd::Declined(note(reason)),
        SessionEnd::Failed(reason) => SessionEnd::Failed(note(reason)),
    }
}

/// Whether an old config stored the number of a window instead of its app or title.
fn is_window_number(hint: &str) -> bool {
    hint.trim().parse::<u64>().is_ok_and(|n| n > 0xFFFF)
}

/// Finds the window a saved target means. New configs store the process name, which survives
/// restarts. Older ones store a window handle or part of a title.
fn pick_window(windows: Vec<WindowInfo>, hint: &str) -> Option<WindowInfo> {
    let want = hint.trim().to_lowercase();
    if want.is_empty() {
        return None;
    }
    let stem = |name: &str| name.to_lowercase().trim_end_matches(".exe").to_string();
    let tests: [&dyn Fn(&WindowInfo) -> bool; 5] = [
        &|w| w.id.to_string() == want,
        &|w| stem(&w.process_name) == stem(&want),
        &|w| w.title.to_lowercase() == want,
        &|w| w.title.to_lowercase().contains(&want),
        &|w| w.process_name.to_lowercase().contains(&want),
    ];
    let at = tests
        .iter()
        .find_map(|test| windows.iter().position(|w| w.pid != 0 && test(w)))?;
    windows.into_iter().nth(at)
}

type ResolvedTarget = (CaptureTarget, CaptureModeKind, Option<u32>, Option<String>);

fn resolve_capture_target(
    cap_backend: &dyn CaptureBackend,
    cfg_target: &CaptureTargetConfig,
) -> Result<ResolvedTarget, String> {
    Ok(match cfg_target {
        CaptureTargetConfig::PrimaryMonitor => (
            CaptureTarget::PrimaryMonitor,
            CaptureModeKind::Display,
            None,
            None,
        ),
        CaptureTargetConfig::Monitor { id } => (
            CaptureTarget::MonitorId(id.clone()),
            CaptureModeKind::Display,
            None,
            None,
        ),
        CaptureTargetConfig::Window { title_hint } => {
            // Never record the whole screen instead: it can show things meant to stay private.
            let windows = cap_backend.enumerate_windows().map_err(|e| e.to_string())?;
            let Some(w) = pick_window(windows, title_hint) else {
                return Err(if is_window_number(title_hint) {
                    "The captured window was closed. Pick it again in Settings.".to_string()
                } else {
                    format!("Waiting for {title_hint} to open")
                });
            };
            (
                CaptureTarget::WindowId(w.id),
                CaptureModeKind::Window,
                Some(w.pid),
                Some(w.title),
            )
        }
        CaptureTargetConfig::Region {
            monitor_id,
            x,
            y,
            width,
            height,
        } => (
            CaptureTarget::Region {
                monitor_id: monitor_id.clone(),
                x: *x,
                y: *y,
                width: *width,
                height: *height,
            },
            CaptureModeKind::Region,
            None,
            None,
        ),
    })
}

fn file_name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

fn write_sidecar_for_output(
    mp4_path: &Path,
    duration_ms: u64,
    vcfg: &VideoTrackConfig,
    info: &SessionInfo,
    markers: &[TimelineMarker],
) {
    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut sidecar = ClipSidecar::new(
        file_name_of(mp4_path),
        now_unix_ms,
        duration_ms,
        vcfg.width,
        vcfg.height,
        info.fps,
        1,
        vcfg.codec,
        info.capture_mode,
        info.target_title.clone(),
    );
    sidecar.audio_tracks = info.track_names.len() as u8;
    sidecar.audio_track_names = info.track_names.clone();
    sidecar.markers = markers.to_vec();
    let sc_path = sidecar_path_for_clip(mp4_path);
    if let Err(err) = sidecar.save_atomic(&sc_path) {
        warn!(path = %sc_path.display(), error = %err, "Failed to write clip sidecar");
    }
}

fn config_capture_fingerprint(cfg: &AppConfig) -> String {
    serde_json::json!({
        "replay": cfg.instant_replay_enabled,
        "target": cfg.capture_target,
        "codec": cfg.video_codec,
        "fps": cfg.fps,
        "bitrate": cfg.video_bitrate_kbps,
        "gop": cfg.keyframe_interval_secs,
        "hdr": cfg.hdr_mode,
        "cursor": cfg.capture_cursor,
        "replay_secs": cfg.replay_duration_secs,
        "replay_ram": cfg.replay_max_ram_mb,
        "audio": cfg.audio,
    })
    .to_string()
}

/// A larger jump of the clock between two frames means the PC was asleep.
const MAX_CLOCK_JUMP_US: i64 = 10_000_000;

fn frames_to_us(frames: i64) -> i64 {
    frames * 1_000_000 / i64::from(TARGET_SAMPLE_RATE)
}

/// Keeps a track from drifting off the clock over a long recording. Returns how many frames to
/// skip at the start of the chunk.
///
/// Sound cards run slightly fast or slow. One sample more or less per chunk is inaudible and
/// corrects far more than any real device drifts. A chunk that lies fully or partly in the past
/// (it arrived after silence was filled in) is cut.
fn align_chunk_to_clock(cursor_us: i64, chunk_pts_us: i64, stereo: &mut Vec<f32>) -> usize {
    const TOLERANCE_US: i64 = 1_000;
    let frames = stereo.len() / 2;
    let ahead_us = cursor_us - chunk_pts_us;
    if ahead_us > AUDIO_GAP_PAD_THRESHOLD_US {
        return ((ahead_us * i64::from(TARGET_SAMPLE_RATE) / 1_000_000) as usize).min(frames);
    }
    if ahead_us > TOLERANCE_US && frames > 1 {
        stereo.truncate((frames - 1) * 2);
    } else if ahead_us < -TOLERANCE_US && frames > 0 {
        stereo.extend_from_within((frames - 1) * 2..);
    }
    0
}

/// Minimum silence hysteresis gap (120 ms) before injecting synthetic silence into a loopback
/// track so 20-80 ms Bluetooth / Sonar / WASAPI bursts never cause audible clicks or A/V drift.
pub(crate) const AUDIO_SILENCE_GRACE_US: i64 = 120_000;

/// Minimum gap (> 1 AAC-LC frame = 1024 / 48000s = 21.333 ms) before padding exact silent PCM
/// samples ahead of resuming audio so contiguous AAC sample packing never accumulates A/V drift.
pub(crate) const AUDIO_GAP_PAD_THRESHOLD_US: i64 = 21_333;

/// Computes how many stereo PCM frames of silence must be padded before an audio chunk at
/// `chunk_pts_us` when the track's encoded cursor is at `pts_cursor_us`.
pub(crate) fn compute_audio_gap_pad_frames(
    pts_cursor_us: i64,
    chunk_pts_us: i64,
    sample_rate: u32,
) -> usize {
    let gap_us = chunk_pts_us.saturating_sub(pts_cursor_us);
    if gap_us <= AUDIO_GAP_PAD_THRESHOLD_US {
        return 0;
    }
    let sr = u64::from(sample_rate.max(8_000));
    let frames = ((gap_us as u64).saturating_mul(sr) + 500_000) / 1_000_000;
    // Cap at 5 seconds per burst to protect against clock anomalies while closing normal gaps.
    frames.min(sr * 5) as usize
}

/// Returns `true` only when an audio track trails the shared monotonic video clock by at least
/// `sil_dur_us + grace_us`.
pub(crate) fn should_inject_silence(
    pts_cursor_us: i64,
    rel_pts_us: i64,
    sil_dur_us: i64,
    grace_us: i64,
) -> bool {
    pts_cursor_us
        .saturating_add(sil_dur_us)
        .saturating_add(grace_us)
        <= rel_pts_us
}

/// Creates the clips folder if needed and returns a free, readable file name in it, for example
/// `Qlen_2026-01-31_18-05-09_clip.mp4`.
pub fn generate_unique_media_path(clips_dir: &Path, suffix: &str) -> Result<PathBuf, String> {
    fs::create_dir_all(clips_dir)
        .map_err(|e| format!("Cannot use the clips folder {}: {e}", clips_dir.display()))?;
    Ok(unique_sibling_path(
        clips_dir,
        &format!("Qlen_{}", local_timestamp()),
        &format!("_{suffix}"),
        "mp4",
    ))
}

#[cfg(target_os = "windows")]
fn local_timestamp() -> String {
    let t = unsafe { windows::Win32::System::SystemInformation::GetLocalTime() };
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond
    )
}

#[cfg(unix)]
fn local_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let time = secs as libc::time_t;
    // SAFETY: `tm` is plain data, and both pointers are valid for the call.
    let mut t: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&time, &mut t) }.is_null() {
        return secs.to_string();
    }
    format!(
        "{:04}-{:02}-{:02}_{:02}-{:02}-{:02}",
        t.tm_year + 1900,
        t.tm_mon + 1,
        t.tm_mday,
        t.tm_hour,
        t.tm_min,
        t.tm_sec
    )
}

#[cfg(not(any(target_os = "windows", unix)))]
fn local_timestamp() -> String {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, process: &str, title: &str) -> WindowInfo {
        WindowInfo {
            id,
            title: title.into(),
            process_name: process.into(),
            pid: id as u32,
            width: 800,
            height: 600,
        }
    }

    #[test]
    fn window_target_prefers_the_exact_app_and_reads_old_configs() {
        let open = || {
            vec![
                window(1, "chrome.exe", "How to beat Hades - Chrome"),
                window(2, "Hades.exe", "Hades"),
                window(3, "notepad.exe", "notes"),
            ]
        };
        let pick = |hint| pick_window(open(), hint).map(|w| w.id);
        assert_eq!(pick("Hades.exe"), Some(2));
        assert_eq!(
            pick("hades"),
            Some(2),
            "a browser tab about the game must not win"
        );
        assert_eq!(pick("3"), Some(3), "v0.2.0 stored the window handle");
        assert_eq!(pick("beat hades"), Some(1));
        assert_eq!(pick("closed-game.exe"), None);
        assert_eq!(pick("  "), None);
    }

    /// A window that never opens lets the worker run without a screen or GPU.
    fn config_waiting_for_a_window() -> AppConfig {
        AppConfig {
            capture_target: CaptureTargetConfig::Window {
                title_hint: "no-such-window-qlen-test.exe".into(),
            },
            ..AppConfig::default()
        }
    }

    #[test]
    fn a_missing_window_never_records_the_screen_and_replay_keeps_waiting() {
        let engine = LiveCaptureEngine::default();
        let cfg = config_waiting_for_a_window();
        assert!(engine.arm_replay(&cfg).is_err());
        let st = engine.status();
        assert_eq!(st.state, RecorderState::Idle);
        assert!(st.last_error.is_some());
        assert!(engine.running_fingerprint().is_some(), "still waiting");

        let out = std::env::temp_dir().join("qlen-must-not-exist.mp4");
        assert!(engine.start_recording(&cfg, out.clone()).is_err());
        assert!(engine.save_replay_clip(None, out.clone()).is_err());
        assert!(engine.add_marker(None).is_err());
        assert!(!out.exists());

        let off = AppConfig {
            instant_replay_enabled: false,
            ..cfg
        };
        engine.apply_config(&off);
        assert!(engine.running_fingerprint().is_none());
        assert!(engine.start_recording(&off, out).is_err());
        assert!(
            engine.running_fingerprint().is_none(),
            "nothing to wait for"
        );
    }

    #[test]
    fn starting_twice_at_once_leaves_no_second_worker_behind() {
        let engine = LiveCaptureEngine::default();
        let cfg = config_waiting_for_a_window();
        thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let _ = engine.arm_replay(&cfg);
                });
            }
        });
        engine.shutdown();
        // A lost worker would report its missing window again on its next try, 2 seconds later.
        thread::sleep(Duration::from_millis(2_300));
        assert!(engine.status().last_error.is_none());
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn free_space_is_known_for_a_folder() {
        assert!(free_disk_bytes(&std::env::temp_dir()).is_some_and(|b| b > 0));
        assert_eq!(free_disk_bytes(Path::new("no:such:folder")), None);
    }

    #[test]
    fn full_mix_waits_for_the_slowest_track_and_adds_by_position() {
        let mut mix = FullMix {
            encoder: Box::new(NoAudio),
            limiter: SoftKneeLimiter::default(),
            pending: Vec::new(),
            start_frame: 0,
        };
        mix.add(0, &[0.1; 8]);
        assert!(mix.take_ready(0).is_none());
        mix.add(2, &[0.2; 8]);
        let (at, pcm) = mix.take_ready(4).expect("first part");
        assert_eq!((at, pcm.len()), (0, 8));
        assert!((pcm[0] - 0.1).abs() < 0.01 && (pcm[7] - 0.3).abs() < 0.02);
        let (at, pcm) = mix.take_ready(6).expect("second part");
        assert_eq!((at, pcm.len()), (4, 4));
        assert!((pcm[0] - 0.2).abs() < 0.01);
    }

    struct NoAudio;
    impl AudioEncoder for NoAudio {
        fn track_config(&self) -> AudioTrackConfig {
            AudioTrackConfig::new_aac(1, "none", TARGET_SAMPLE_RATE, 2)
        }
        fn encode_stereo_f32(
            &mut self,
            _: &[f32],
            _: i64,
        ) -> qlen_audio::AudioResult<Vec<EncodedPacket>> {
            Ok(Vec::new())
        }
        fn flush(&mut self) -> qlen_audio::AudioResult<Vec<EncodedPacket>> {
            Ok(Vec::new())
        }
    }

    struct FakeStream(bool);
    impl AudioCaptureStream for FakeStream {
        fn drain_packets(&mut self) -> Vec<qlen_audio::AudioPacketPcm> {
            Vec::new()
        }
        fn records_all_apps(&self) -> bool {
            self.0
        }
        fn stop(&mut self) {}
    }

    #[test]
    fn voice_chat_leaves_the_mix_when_per_app_sound_fell_back_to_all_sound() {
        let doubled = |fell_back| {
            let track = |name: &str, all_apps| AudioTrackPipeline {
                stream: Box::new(FakeStream(all_apps)),
                encoder: Box::new(NoAudio),
                name: name.into(),
                limiter: None,
                frames: 0,
                in_mix: true,
                doubled: false,
            };
            let mut rig = AudioRig {
                tracks: vec![
                    track("Game Audio", fell_back),
                    track("Comms: Discord", false),
                    track("Microphone", false),
                ],
                mix: None,
            };
            let mut sink = PacketSink {
                ring: EncodedPacketRing::new(5, 32),
                replay_on: Arc::new(AtomicBool::new(true)),
                last_video_pts_us: 0,
                rec: None,
                write_error: None,
            };
            rig.pump(0, 0, &mut sink);
            [0, 1, 2].map(|i| rig.tracks[i].doubled)
        };
        assert_eq!(doubled(false), [false, false, false]);
        assert_eq!(doubled(true), [false, true, false]);
    }

    #[test]
    fn a_recording_fills_the_replay_memory_only_with_instant_replay_on() {
        let mut sink = PacketSink {
            ring: EncodedPacketRing::new(5, 32),
            replay_on: Arc::default(),
            last_video_pts_us: 0,
            rec: None,
            write_error: None,
        };
        // Switched in the middle of the recording.
        let mut kept = |replay_on| {
            sink.replay_on.store(replay_on, Ordering::Relaxed);
            sink.push(vec![EncodedPacket {
                track_id: 0,
                media: MediaKind::Video,
                pts_us: 7,
                dts_us: 7,
                duration_us: 16_666,
                is_keyframe: true,
                data: vec![0; 100].into(),
                format: qlen_core::BitstreamFormat::AnnexB,
            }]);
            assert_eq!(sink.last_video_pts_us, 7);
            sink.ring.stats().byte_len
        };
        assert_eq!(kept(false), 0);
        assert!(kept(true) > 0);
        assert_eq!(
            kept(false),
            0,
            "an old part must not end up in a later clip"
        );
    }

    #[test]
    fn replay_memory_covers_the_chosen_length_and_quality() {
        let mut cfg = AppConfig::default();
        let seconds = |cfg: &AppConfig| {
            let kbps = cfg.video_kbps(VideoCodec::H264, 1920, 1080);
            u64::from(replay_ring_mb(cfg, kbps, 3)) * 8 * 1024 / u64::from(kbps + 192 * 3)
        };
        assert!(seconds(&cfg) >= 125, "two minutes at the default quality");
        cfg.video_bitrate_kbps = 40_000;
        assert!(seconds(&cfg) >= 125, "two minutes at 40 Mbps");
        cfg.replay_max_ram_mb = 200;
        assert_eq!(
            replay_ring_mb(&cfg, 40_000, 3),
            200,
            "the user's limit wins"
        );
    }

    #[test]
    fn recordings_are_written_and_closed_off_the_capture_thread() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rec.mp4");
        let mut vcfg = VideoTrackConfig::new_h264(64, 64, 60, 1);
        vcfg.sps = vec![vec![0x67, 0x64, 0x00, 0x29, 0xAC]];
        vcfg.pps = vec![vec![0x68, 0xEE, 0x3C, 0xB0]];
        let writer = Fmp4Writer::create_with_audio(&path, vcfg.clone(), Vec::new()).expect("file");
        let info = SessionInfo {
            fps: 60,
            track_names: Vec::new(),
            capture_mode: CaptureModeKind::Display,
            target_title: None,
        };
        let (file, thread) = RecordingFile::spawn(writer, path.clone(), info).expect("thread");
        for i in 0..60 {
            let pts_us = frame_pts_us(i, 60);
            let nal = if i % 30 == 0 { 0x65 } else { 0x41 };
            file.push(EncodedPacket {
                track_id: 0,
                media: qlen_core::MediaKind::Video,
                pts_us,
                dts_us: pts_us,
                duration_us: 16_666,
                is_keyframe: i % 30 == 0,
                data: vec![0, 0, 0, 1, nal, 0x88, 0x84].into(),
                format: qlen_core::BitstreamFormat::AnnexB,
            })
            .expect("push");
        }
        let (reply, finished) = mpsc::sync_channel(1);
        file.finish(vcfg, Vec::new(), reply);
        let saved = finished.recv().expect("reply").expect("saved");
        assert_eq!(
            (saved.path.as_path(), saved.duration_ms),
            (path.as_path(), 1_000)
        );
        assert!(sidecar_path_for_clip(&path).exists());
        thread.join().expect("the thread ends with the file");
    }

    #[test]
    fn a_recording_without_a_picture_leaves_no_empty_file() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("rec.mp4");
        let vcfg = VideoTrackConfig::new_h264(64, 64, 60, 1);
        let writer = Fmp4Writer::create_with_audio(&path, vcfg.clone(), Vec::new()).expect("file");
        let info = SessionInfo {
            fps: 60,
            track_names: Vec::new(),
            capture_mode: CaptureModeKind::Display,
            target_title: None,
        };
        assert!(finish_recording(writer, path, &info, &vcfg, &[]).is_err());
        assert_eq!(fs::read_dir(dir.path()).expect("dir").count(), 0);
    }

    #[test]
    fn a_stall_is_filled_but_a_slow_encoder_skips() {
        let mut pace = Pace {
            frame_period: Duration::from_micros(16_666),
            encode_time: Duration::ZERO,
        };
        let mut after = |millis: u64, times| {
            for _ in 0..times {
                pace.add(Duration::from_millis(millis));
            }
            pace.max_frames_behind()
        };
        assert_eq!(after(3, 60), 31);
        assert_eq!(after(400, 1), 31, "one long stall");
        assert_eq!(after(18, 60), 4, "too slow for 60 fps");
        assert_eq!(after(3, 60), 31, "fast again");
    }

    #[test]
    fn frame_times_do_not_drift_over_a_long_recording() {
        assert_eq!(frame_pts_us(60 * 3_600, 60), 3_600_000_000);
        assert_eq!(frame_pts_us(1, 60), 16_666);
        assert_eq!(frame_pts_us(120 * 7, 120), 7_000_000);
    }

    #[test]
    fn audio_is_nudged_back_to_the_clock_and_late_chunks_are_cut() {
        let chunk = vec![0.5f32; 480 * 2];
        let run = |cursor, pts| {
            let mut c = chunk.clone();
            let skip = align_chunk_to_clock(cursor, pts, &mut c);
            (skip, c.len() / 2)
        };
        assert_eq!(run(100_000, 100_500), (0, 480), "in step");
        assert_eq!(run(100_000, 105_000), (0, 481), "a little behind");
        assert_eq!(run(105_000, 100_000), (0, 479), "a little ahead");
        assert_eq!(run(150_000, 100_000), (480, 480), "fully in the past");
        assert_eq!(align_chunk_to_clock(0, 0, &mut Vec::new()), 0);
    }

    #[test]
    fn media_files_get_readable_unique_names_and_a_bad_folder_is_an_error() {
        let dir = tempfile::tempdir().expect("tempdir");
        let clips = dir.path().join("new").join("clips");
        let first = generate_unique_media_path(&clips, "clip").expect("path");
        let name = file_name_of(&first);
        assert!(
            name.starts_with("Qlen_20") && name.ends_with("_clip.mp4"),
            "{name}"
        );
        assert_eq!(name.len(), "Qlen_2026-01-31_18-05-09_clip.mp4".len());
        fs::write(&first, b"x").expect("write");
        assert_ne!(
            generate_unique_media_path(&clips, "clip").expect("path"),
            first
        );
        // A file is in the way of the folder.
        assert!(generate_unique_media_path(&first, "clip").is_err());
    }

    #[test]
    fn silence_injection_hysteresis_ignores_bluetooth_and_wasapi_jitter() {
        let sil_dur = 16_667;
        // 20 ms and 80 ms WASAPI / Bluetooth bursts MUST NOT trigger synthetic silence injection.
        assert!(!should_inject_silence(
            0,
            20_000,
            sil_dur,
            AUDIO_SILENCE_GRACE_US
        ));
        assert!(!should_inject_silence(
            0,
            80_000,
            sil_dur,
            AUDIO_SILENCE_GRACE_US
        ));
        assert!(!should_inject_silence(
            0,
            120_000,
            sil_dur,
            AUDIO_SILENCE_GRACE_US
        ));
        assert!(!should_inject_silence(
            0,
            sil_dur + AUDIO_SILENCE_GRACE_US - 1,
            sil_dur,
            AUDIO_SILENCE_GRACE_US
        ));
        // Once true silence exceeds sil_dur + 120 ms grace, synthetic silence fills the gap.
        assert!(should_inject_silence(
            0,
            sil_dur + AUDIO_SILENCE_GRACE_US,
            sil_dur,
            AUDIO_SILENCE_GRACE_US
        ));
    }

    #[test]
    fn audio_gap_padding_eliminates_120ms_desync_on_silence_resume() {
        // Normal 10-20 ms WASAPI packet cadence needs zero padding.
        assert_eq!(compute_audio_gap_pad_frames(100_000, 120_000, 48_000), 0);
        // After 120 ms silence hysteresis, resuming audio pads exact 5760 frames (120 ms at 48 kHz).
        assert_eq!(
            compute_audio_gap_pad_frames(1_000_000, 1_120_000, 48_000),
            5760
        );
        // Overlapping or backwards PTS never panics or underflows.
        assert_eq!(compute_audio_gap_pad_frames(200_000, 150_000, 48_000), 0);
    }
}
