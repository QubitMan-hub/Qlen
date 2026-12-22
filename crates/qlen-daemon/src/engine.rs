//! Live zero-copy capture, hardware encode, multi-track audio, in-RAM replay ring, and
//! crash-safe fMP4 recording engine owned by `DaemonRuntime`.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use parking_lot::Mutex;
use qlen_audio::{
    default_backend as default_audio_backend, AudioCaptureStream, AudioEncoder, AudioSourceSpec,
    SoftKneeLimiter, TARGET_SAMPLE_RATE,
};
use qlen_capture::{
    default_backend as default_capture_backend, CaptureError, CaptureSessionConfig, CaptureTarget,
    CapturedFrame,
};
use qlen_core::{
    shared_monotonic_us, sidecar_path_for_clip, write_fast_start_mp4_to_path, ActiveSessionGuard,
    ActiveSessionRegistry, AppConfig, AudioTrackConfig, CaptureModeKind, CaptureTargetConfig,
    ClipSidecar, EncodedPacketRing, Fmp4Writer, MarkerKind, MicInputMode, RecorderState,
    TimelineMarker, VideoCodec, VideoTrackConfig,
};
use qlen_encode::{default_backend as default_encode_backend, VideoEncoderConfig};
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
    join: Option<JoinHandle<()>>,
    config_fingerprint: String,
}

/// Manages the lifecycle of Qlen's live capture/encode/audio worker thread.
///
/// - When `Idle` (neither armed nor recording), zero worker threads exist -> `0.000%` CPU.
/// - When `Buffering` (Instant Replay armed), frames flow GPU -> HW encoder -> RAM ring (0 bytes disk I/O).
/// - When `Recording`, encoded video + audio packets stream directly into crash-safe `Fmp4Writer`
///   (and also into the RAM ring if replay is enabled).
type StateListener = Arc<dyn Fn(LiveEngineStatus) + Send + Sync>;

pub struct LiveCaptureEngine {
    status: Arc<Mutex<LiveEngineStatus>>,
    worker: Mutex<Option<WorkerHandle>>,
    active_sessions: Arc<ActiveSessionRegistry>,
    state_listener: Mutex<Option<StateListener>>,
}

impl LiveCaptureEngine {
    pub fn new(active_sessions: Arc<ActiveSessionRegistry>) -> Self {
        Self {
            status: Arc::new(Mutex::new(LiveEngineStatus::default())),
            worker: Mutex::new(None),
            active_sessions,
            state_listener: Mutex::new(None),
        }
    }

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

    /// Ensures the capture/encode/audio worker is running for `config` (arms the RAM replay ring).
    pub fn arm_replay(&self, config: &AppConfig) -> Result<(), String> {
        self.ensure_worker_started(config, RecorderState::Buffering)
    }

    /// Starts a live crash-safe fMP4 recording to `out_path` (auto-starting capture if idle).
    pub fn start_recording(
        &self,
        config: &AppConfig,
        out_path: PathBuf,
    ) -> Result<PathBuf, String> {
        if self.status.lock().state == RecorderState::Recording {
            return Err("recording is already active".to_string());
        }
        self.ensure_worker_started(config, RecorderState::Buffering)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.worker.lock();
            let Some(handle) = guard.as_ref() else {
                return Err("capture engine worker is not running".to_string());
            };
            handle
                .tx
                .send(EngineCommand::StartRecording {
                    out_path,
                    reply: reply_tx,
                })
                .map_err(|_| "capture engine worker exited unexpectedly".to_string())?;
        }
        let res = reply_rx
            .recv_timeout(Duration::from_secs(5))
            .map_err(|_| "timed out starting recording".to_string())?;
        self.emit_status();
        res
    }

    /// Stops the active recording, finalizes the fMP4 + `.qlen.json` sidecar, and returns to
    /// `Buffering` (if `instant_replay_enabled`) or `Idle` (0% CPU).
    pub fn stop_recording(&self, keep_replay_armed: bool) -> Result<SavedMediaInfo, String> {
        if self.status.lock().state != RecorderState::Recording {
            return Err("no active recording to stop".to_string());
        }
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.worker.lock();
            let Some(handle) = guard.as_ref() else {
                return Err("capture engine worker is not running".to_string());
            };
            handle
                .tx
                .send(EngineCommand::StopRecording { reply: reply_tx })
                .map_err(|_| "capture engine worker exited unexpectedly".to_string())?;
        }
        let res = reply_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "timed out finalizing recording".to_string())?;

        if !keep_replay_armed {
            self.stop_worker_inner();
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
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        {
            let guard = self.worker.lock();
            let Some(handle) = guard.as_ref() else {
                return Err(
                    "Instant Replay is not armed. Enable Instant Replay or start recording first."
                        .to_string(),
                );
            };
            handle
                .tx
                .send(EngineCommand::SaveReplay {
                    duration_secs,
                    out_path,
                    reply: reply_tx,
                })
                .map_err(|_| "capture engine worker exited unexpectedly".to_string())?;
        }
        let res = reply_rx
            .recv_timeout(Duration::from_secs(10))
            .map_err(|_| "timed out saving replay clip".to_string())?;
        self.emit_status();
        res
    }

    /// Drops an `Alt+M` timeline bookmark into the active recording or replay buffer timeline.
    pub fn add_marker(&self, label: Option<String>) -> TimelineMarker {
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        let sent = {
            let guard = self.worker.lock();
            if let Some(handle) = guard.as_ref() {
                handle
                    .tx
                    .send(EngineCommand::AddMarker {
                        label: label.clone(),
                        reply: reply_tx,
                    })
                    .is_ok()
            } else {
                false
            }
        };
        if sent {
            if let Ok(marker) = reply_rx.recv_timeout(Duration::from_secs(2)) {
                return marker;
            }
        }
        TimelineMarker {
            t_ms: 0,
            kind: MarkerKind::Manual,
            label,
        }
    }

    /// Hot-reloads configuration immediately without restarting the daemon.
    pub fn apply_config(&self, config: &AppConfig) {
        let cur_state = self.status.lock().state;
        if cur_state == RecorderState::Recording {
            // Never interrupt an in-flight recording mid-session; still update live HUD/tray state
            // immediately (e.g. toggling `show_hud_pill`).
            self.emit_status();
            return;
        }
        if !config.instant_replay_enabled {
            self.stop_worker_inner();
            self.emit_status();
            return;
        }
        let fp = config_capture_fingerprint(config);
        let needs_restart = {
            let guard = self.worker.lock();
            match guard.as_ref() {
                Some(h) => h.config_fingerprint != fp,
                None => true,
            }
        };
        if needs_restart {
            self.stop_worker_inner();
            if let Err(err) = self.ensure_worker_started(config, RecorderState::Buffering) {
                warn!(error = %err, "Failed to re-arm capture engine after config change");
            }
        }
        // Always emit status so non-restart settings like `show_hud_pill` apply live immediately.
        self.emit_status();
    }

    /// Cleanly finalizes any active recording and stops the worker thread on daemon shutdown.
    pub fn shutdown(&self) {
        if self.status.lock().state == RecorderState::Recording {
            let _ = self.stop_recording(false);
        }
        self.stop_worker_inner();
        self.emit_status();
    }

    fn stop_worker_inner(&self) {
        let taken = self.worker.lock().take();
        if let Some(mut handle) = taken {
            handle.stop_flag.store(true, Ordering::SeqCst);
            let _ = handle.tx.send(EngineCommand::StopWorker);
            if let Some(j) = handle.join.take() {
                let _ = j.join();
            }
        }
        let mut st = self.status.lock();
        st.state = RecorderState::Idle;
        st.elapsed_secs = 0;
        st.ring_buffered_secs = 0.0;
        st.ring_ram_bytes = 0;
        st.active_output_path = None;
        st.markers_in_session = 0;
    }

    fn ensure_worker_started(
        &self,
        config: &AppConfig,
        target_state: RecorderState,
    ) -> Result<(), String> {
        {
            let guard = self.worker.lock();
            if let Some(h) = guard.as_ref() {
                if !h.stop_flag.load(Ordering::Relaxed) {
                    return Ok(());
                }
            }
        }

        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), String>>(1);
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_c = Arc::clone(&stop_flag);
        let status_c = Arc::clone(&self.status);
        let sessions_c = Arc::clone(&self.active_sessions);
        let listener_c = self.state_listener.lock().clone();
        let cfg_clone = config.clone();
        let fp = config_capture_fingerprint(config);

        let join = thread::Builder::new()
            .name("qlen-capture-engine".into())
            .spawn(move || {
                capture_engine_worker(
                    cfg_clone,
                    target_state,
                    cmd_rx,
                    init_tx,
                    stop_c,
                    status_c,
                    sessions_c,
                    listener_c,
                );
            })
            .map_err(|e| format!("failed to spawn capture engine thread: {e}"))?;

        // On Linux Wayland first-run, xdg-desktop-portal displays an interactive picker that can
        // take >6s for the user to approve; poll in short slices without blocking shutdown.
        let init_timeout =
            if cfg!(target_os = "linux") && std::env::var_os("WAYLAND_DISPLAY").is_some() {
                Duration::from_secs(90)
            } else {
                Duration::from_secs(8)
            };
        let deadline = Instant::now() + init_timeout;
        let init_res = loop {
            match init_rx.recv_timeout(Duration::from_millis(200)) {
                Ok(res) => break Ok(res),
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    if stop_flag.load(Ordering::Relaxed) || Instant::now() >= deadline {
                        break Err(());
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break Err(()),
            }
        };

        match init_res {
            Ok(Ok(())) => {
                *self.worker.lock() = Some(WorkerHandle {
                    tx: cmd_tx,
                    stop_flag,
                    join: Some(join),
                    config_fingerprint: fp,
                });
                self.emit_status();
                Ok(())
            }
            Ok(Err(err)) => {
                let _ = join.join();
                let mut st = self.status.lock();
                st.state = RecorderState::Error;
                st.last_error = Some(err.clone());
                drop(st);
                self.emit_status();
                Err(err)
            }
            Err(()) => {
                stop_flag.store(true, Ordering::SeqCst);
                // Do not block forever in `join()` if a desktop portal call is still open.
                let err = "capture engine initialization timed out".to_string();
                let mut st = self.status.lock();
                st.state = RecorderState::Error;
                st.last_error = Some(err.clone());
                drop(st);
                self.emit_status();
                Err(err)
            }
        }
    }
}

impl Drop for LiveCaptureEngine {
    fn drop(&mut self) {
        self.shutdown();
    }
}

struct ActiveRecordingSession<'a> {
    path: PathBuf,
    writer: Fmp4Writer,
    started_at: Instant,
    markers: Vec<TimelineMarker>,
    last_hud_tick_sec: u64,
    _active_guard: Option<ActiveSessionGuard<'a>>,
}

#[cfg(target_os = "windows")]
struct ComMtaGuard {
    should_uninit: bool,
}

#[cfg(target_os = "windows")]
impl ComMtaGuard {
    fn enter() -> Self {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_MULTITHREADED};
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        Self {
            should_uninit: hr.is_ok(),
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.should_uninit {
            unsafe {
                windows::Win32::System::Com::CoUninitialize();
            }
        }
    }
}

struct AudioTrackPipeline {
    stream: Box<dyn AudioCaptureStream>,
    encoder: Box<dyn AudioEncoder>,
    limiter: SoftKneeLimiter,
    apply_limiter: bool,
    pts_cursor_us: i64,
    silence_frame_buf: Vec<f32>,
}

#[allow(clippy::too_many_arguments)]
fn capture_engine_worker(
    cfg: AppConfig,
    initial_state: RecorderState,
    cmd_rx: mpsc::Receiver<EngineCommand>,
    init_tx: mpsc::SyncSender<Result<(), String>>,
    stop_flag: Arc<AtomicBool>,
    status: Arc<Mutex<LiveEngineStatus>>,
    active_sessions: Arc<ActiveSessionRegistry>,
    state_listener: Option<Arc<dyn Fn(LiveEngineStatus) + Send + Sync>>,
) {
    #[cfg(target_os = "windows")]
    let _com_guard = ComMtaGuard::enter();

    let cap_backend = default_capture_backend();
    let enc_backend = default_encode_backend();
    let aud_backend = default_audio_backend();

    let (target, capture_mode, target_pid, target_title) =
        resolve_capture_target(&*cap_backend, &cfg.capture_target);
    let fps = cfg.fps.clamp(15, 240);

    let mut stream = match cap_backend.start(CaptureSessionConfig {
        target,
        fps,
        capture_cursor: cfg.capture_cursor,
        draw_border: false,
        hdr_mode: cfg.hdr_mode,
    }) {
        Ok(s) => s,
        Err(err) => {
            let _ = init_tx.send(Err(format!("capture start failed: {err}")));
            return;
        }
    };

    let (width, height) = stream.dimensions();
    let bitrate_bps = cfg.video_bitrate_kbps.clamp(1_000, 120_000) * 1_000;
    let mut encoder = match enc_backend.create_encoder(VideoEncoderConfig {
        width,
        height,
        fps_num: fps,
        fps_den: 1,
        codec: cfg.video_codec,
        bitrate_bps,
        keyframe_interval_secs: cfg.keyframe_interval_secs.clamp(1, 5),
        hdr_mode: cfg.hdr_mode,
    }) {
        Ok(e) => e,
        Err(err) => {
            // Automatic fallback to H.264 if user chose HEVC/AV1 on unsupported GPU.
            if cfg.video_codec != VideoCodec::H264 {
                warn!(codec = ?cfg.video_codec, error = %err, "Requested codec unavailable; falling back to H.264");
                match enc_backend.create_encoder(VideoEncoderConfig {
                    width,
                    height,
                    fps_num: fps,
                    fps_den: 1,
                    codec: VideoCodec::H264,
                    bitrate_bps,
                    keyframe_interval_secs: cfg.keyframe_interval_secs.clamp(1, 5),
                    hdr_mode: cfg.hdr_mode,
                }) {
                    Ok(e) => e,
                    Err(e2) => {
                        stream.stop();
                        let _ = init_tx.send(Err(format!("hardware encoder init failed: {e2}")));
                        return;
                    }
                }
            } else {
                stream.stop();
                let _ = init_tx.send(Err(format!("hardware encoder init failed: {err}")));
                return;
            }
        }
    };

    let frame_period_us = (1_000_000i64 / i64::from(fps)).max(1);
    let silence_frames_per_tick =
        ((u64::from(TARGET_SAMPLE_RATE) / u64::from(fps)).max(160)) as usize;

    // Start multi-track audio pipelines:
    // - Track 1: Game/System audio (with optional Windows 11 app exclusion, e.g. exclude Spotify)
    // - Track 2 (optional): Dedicated Comms/App track (e.g. Discord) via per-process loopback
    // - Track 3 (or 2): Microphone (AutoSafe / Specific)
    let mut audio_tracks: Vec<AudioTrackPipeline> = Vec::new();
    let audio_bitrate_bps = cfg.audio.bitrate_kbps.clamp(96, 320) * 1_000;
    let mut next_audio_track_id: u8 = 1;

    if cfg.audio.capture_system_mix || cfg.audio.capture_game_track {
        let excluded_pid = cfg
            .audio
            .excluded_app_hint
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .and_then(|hint| resolve_app_pid(&*cap_backend, hint));

        let (primary_src, track_label) =
            if let Some(pid) = target_pid.filter(|_| cfg.audio.capture_game_track) {
                (
                    AudioSourceSpec::ProcessLoopback {
                        pid,
                        include_tree: true,
                    },
                    "Game Audio".to_string(),
                )
            } else if let Some((pid, app_name)) = excluded_pid {
                (
                    AudioSourceSpec::ProcessLoopback {
                        pid,
                        include_tree: false,
                    },
                    format!("System Audio (excl. {app_name})"),
                )
            } else {
                (AudioSourceSpec::SystemLoopback, "System Audio".to_string())
            };
        let a_stream = aud_backend
            .start_capture(primary_src, false, false, false)
            .or_else(|_| {
                aud_backend.start_capture(AudioSourceSpec::SystemLoopback, false, false, false)
            });
        if let Ok(st) = a_stream {
            if let Ok(enc) = aud_backend.create_aac_encoder(
                next_audio_track_id,
                &track_label,
                TARGET_SAMPLE_RATE,
                audio_bitrate_bps,
            ) {
                next_audio_track_id = next_audio_track_id.saturating_add(1);
                audio_tracks.push(AudioTrackPipeline {
                    stream: st,
                    encoder: enc,
                    limiter: SoftKneeLimiter::default(),
                    apply_limiter: cfg.audio.mix_limiter_enabled,
                    pts_cursor_us: shared_monotonic_us(),
                    silence_frame_buf: vec![0.0f32; silence_frames_per_tick * 2],
                });
            }
        }
    }

    // Optional Track 2: dedicated per-app Comms track (e.g. Discord / TeamSpeak).
    if cfg.audio.capture_comms_track {
        if let Some(hint) = cfg
            .audio
            .comms_app_hint
            .as_deref()
            .filter(|s| !s.trim().is_empty())
        {
            if let Some((comms_pid, app_name)) = resolve_app_pid(&*cap_backend, hint) {
                if target_pid != Some(comms_pid) {
                    if let Ok(st) = aud_backend.start_capture(
                        AudioSourceSpec::ProcessLoopback {
                            pid: comms_pid,
                            include_tree: true,
                        },
                        false,
                        false,
                        false,
                    ) {
                        let comms_label = format!("Comms: {app_name}");
                        if let Ok(enc) = aud_backend.create_aac_encoder(
                            next_audio_track_id,
                            &comms_label,
                            TARGET_SAMPLE_RATE,
                            audio_bitrate_bps,
                        ) {
                            next_audio_track_id = next_audio_track_id.saturating_add(1);
                            audio_tracks.push(AudioTrackPipeline {
                                stream: st,
                                encoder: enc,
                                limiter: SoftKneeLimiter::default(),
                                apply_limiter: cfg.audio.mix_limiter_enabled,
                                pts_cursor_us: shared_monotonic_us(),
                                silence_frame_buf: vec![0.0f32; silence_frames_per_tick * 2],
                            });
                        }
                    }
                }
            }
        }
    }

    let bt_conflict = aud_backend.bluetooth_headset_warning().is_some();
    let mic_spec = match &cfg.audio.mic_mode {
        MicInputMode::None => None,
        MicInputMode::AutoSafe => {
            if bt_conflict {
                warn!("Skipping default Bluetooth mic under AutoSafe to preserve Hi-Fi A2DP audio");
                None
            } else {
                #[cfg(target_os = "windows")]
                let has_mic = qlen_audio::win::wasapi::has_active_mic_endpoint();
                #[cfg(not(target_os = "windows"))]
                let has_mic = true;
                if has_mic {
                    Some(AudioSourceSpec::DefaultMic)
                } else {
                    tracing::debug!("No active default microphone detected; omitting Track 2");
                    None
                }
            }
        }
        MicInputMode::Specific(id) => Some(AudioSourceSpec::MicDevice(id.clone())),
    };
    if let Some(spec) = mic_spec {
        if let Ok(st) = aud_backend.start_capture(
            spec,
            cfg.audio.xlr_auto_center,
            cfg.audio.mic_gate_enabled,
            cfg.audio.clean_mic_rnnoise,
        ) {
            if let Ok(enc) = aud_backend.create_aac_encoder(
                next_audio_track_id,
                "Microphone",
                TARGET_SAMPLE_RATE,
                audio_bitrate_bps,
            ) {
                audio_tracks.push(AudioTrackPipeline {
                    stream: st,
                    encoder: enc,
                    limiter: SoftKneeLimiter::default(),
                    apply_limiter: false,
                    pts_cursor_us: shared_monotonic_us(),
                    silence_frame_buf: vec![0.0f32; silence_frames_per_tick * 2],
                });
            }
        }
    }

    // Grab initial compositor frame (up to 2s) and warm up the hardware encoder with an IDR keyframe.
    let mut latest_frame: CapturedFrame = match stream.next_frame(2000) {
        Ok(f) => f,
        Err(err) => {
            for t in &mut audio_tracks {
                t.stream.stop();
            }
            stream.stop();
            let _ = init_tx.send(Err(format!("first capture frame failed: {err}")));
            return;
        }
    };

    let base_pts_us = shared_monotonic_us();
    latest_frame.pts_us = 0;
    let warmup_pkts = match encoder.encode(&latest_frame, true) {
        Ok(p) => p,
        Err(err) => {
            // If HEVC/AV1 warmup fails at MFT activation/SetOutputType (common on older GPUs or
            // broken drivers), automatically fall back to H.264 (which itself falls back to SW MFT).
            if cfg.video_codec != VideoCodec::H264 {
                warn!(
                    codec = ?cfg.video_codec,
                    error = %err,
                    "Encoder warmup failed; falling back to H.264"
                );
                match enc_backend.create_encoder(VideoEncoderConfig {
                    width,
                    height,
                    fps_num: fps,
                    fps_den: 1,
                    codec: VideoCodec::H264,
                    bitrate_bps,
                    keyframe_interval_secs: cfg.keyframe_interval_secs.clamp(1, 5),
                    hdr_mode: cfg.hdr_mode,
                }) {
                    Ok(mut h264_enc) => match h264_enc.encode(&latest_frame, true) {
                        Ok(p) => {
                            encoder = h264_enc;
                            p
                        }
                        Err(e2) => {
                            for t in &mut audio_tracks {
                                t.stream.stop();
                            }
                            stream.stop();
                            let _ = init_tx.send(Err(format!("encoder warmup failed: {e2}")));
                            return;
                        }
                    },
                    Err(e2) => {
                        for t in &mut audio_tracks {
                            t.stream.stop();
                        }
                        stream.stop();
                        let _ = init_tx.send(Err(format!("encoder warmup fallback failed: {e2}")));
                        return;
                    }
                }
            } else {
                for t in &mut audio_tracks {
                    t.stream.stop();
                }
                stream.stop();
                let _ = init_tx.send(Err(format!("encoder warmup failed: {err}")));
                return;
            }
        }
    };
    let encoder_name = encoder.capability().display_name.clone();

    let mut ring = EncodedPacketRing::new(
        cfg.replay_duration_secs.clamp(5, 600),
        cfg.replay_max_ram_mb.clamp(32, 2048),
    );
    for p in warmup_pkts {
        ring.push(p);
    }
    for t in &mut audio_tracks {
        let _ = t.stream.drain_packets();
        t.pts_cursor_us = 0;
    }

    {
        let mut st = status.lock();
        st.state = initial_state;
        st.last_error = None;
        st.encoder_name = Some(encoder_name.clone());
        st.capture_dimensions = Some((width, height));
    }
    let _ = init_tx.send(Ok(()));

    info!(
        encoder = %encoder_name,
        width,
        height,
        fps,
        audio_tracks = audio_tracks.len(),
        "Live capture engine armed"
    );

    let frame_period = Duration::from_nanos(1_000_000_000 / u64::from(fps));
    let keyframe_interval_frames =
        u64::from(fps) * u64::from(cfg.keyframe_interval_secs.clamp(1, 5));
    let mut frame_idx: u64 = 1;
    let mut last_video_pts_us: i64 = 0;
    let mut next_tick = Instant::now() + frame_period;
    let mut force_next_keyframe = false;

    let mut active_rec: Option<ActiveRecordingSession<'_>> = None;
    let mut replay_markers: Vec<(i64, TimelineMarker)> = Vec::new();
    let mut last_stats_sync = Instant::now();
    let mut stream_interrupted = false;
    let mut consecutive_encode_errs: u32 = 0;

    while !stop_flag.load(Ordering::Relaxed) {
        // 1. Process any pending control commands without blocking the frame cadence.
        while let Ok(cmd) = cmd_rx.try_recv() {
            match cmd {
                EngineCommand::StopWorker => {
                    stop_flag.store(true, Ordering::SeqCst);
                    break;
                }
                EngineCommand::StartRecording { out_path, reply } => {
                    if active_rec.is_some() {
                        let _ = reply.send(Err("recording already in progress".into()));
                        continue;
                    }
                    let vcfg: VideoTrackConfig = encoder.track_config();
                    let acfgs: Vec<AudioTrackConfig> = audio_tracks
                        .iter()
                        .map(|t| t.encoder.track_config())
                        .collect();
                    match Fmp4Writer::create_with_audio(&out_path, vcfg, acfgs) {
                        Ok(writer) => {
                            let active_guard = out_path
                                .parent()
                                .map(|parent| active_sessions.register(parent.to_path_buf()));
                            force_next_keyframe = true;
                            let path_str = out_path.display().to_string();
                            active_rec = Some(ActiveRecordingSession {
                                path: out_path.clone(),
                                writer,
                                started_at: Instant::now(),
                                markers: Vec::new(),
                                last_hud_tick_sec: 0,
                                _active_guard: active_guard,
                            });
                            {
                                let mut st = status.lock();
                                st.state = RecorderState::Recording;
                                st.elapsed_secs = 0;
                                st.active_output_path = Some(path_str);
                                st.markers_in_session = 0;
                                st.last_error = None;
                            }
                            let _ = reply.send(Ok(out_path));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(format!("failed to create fMP4 file: {e}")));
                        }
                    }
                }
                EngineCommand::StopRecording { reply } => {
                    let Some(mut rec) = active_rec.take() else {
                        let _ = reply.send(Err("no active recording".into()));
                        continue;
                    };
                    // Drain any queued encoder tail packets into the recording before finalizing,
                    // advancing PTS by one frame so the final frame never duplicates the prior DTS.
                    last_video_pts_us = last_video_pts_us.saturating_add(frame_period_us);
                    latest_frame.pts_us = last_video_pts_us;
                    if let Ok(tail) = encoder.encode(&latest_frame, false) {
                        for p in tail {
                            let _ = rec.writer.push_packet(p.clone());
                            ring.push(p);
                        }
                    }
                    let duration_ms = match rec.writer.finalize() {
                        Ok(ms) => ms,
                        Err(e) => {
                            let err_msg = format!("failed to finalize fMP4: {e}");
                            let snap = {
                                let mut st = status.lock();
                                st.state = RecorderState::Buffering;
                                st.elapsed_secs = 0;
                                st.active_output_path = None;
                                st.markers_in_session = 0;
                                st.last_error = Some(err_msg.clone());
                                st.clone()
                            };
                            if let Some(ref cb) = state_listener {
                                cb(snap);
                            }
                            let _ = reply.send(Err(err_msg));
                            continue;
                        }
                    };
                    let size_bytes = fs::metadata(&rec.path).map(|m| m.len()).unwrap_or(0);
                    let file_name = rec
                        .path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("recording.mp4")
                        .to_string();
                    let vcfg = encoder.track_config();
                    write_sidecar_for_output(
                        &rec.path,
                        &file_name,
                        duration_ms,
                        &vcfg,
                        fps,
                        audio_tracks.len() as u8,
                        capture_mode,
                        target_title.clone(),
                        &rec.markers,
                    );
                    let markers_count = rec.markers.len();
                    {
                        let mut st = status.lock();
                        st.state = RecorderState::Buffering;
                        st.elapsed_secs = 0;
                        st.active_output_path = None;
                        st.markers_in_session = 0;
                    }
                    info!(
                        path = %rec.path.display(),
                        duration_ms,
                        size_bytes,
                        markers_count,
                        "Finalized crash-safe recording"
                    );
                    let _ = reply.send(Ok(SavedMediaInfo {
                        path: rec.path,
                        file_name,
                        duration_ms,
                        size_bytes,
                        markers_count,
                        is_clip: false,
                    }));
                }
                EngineCommand::SaveReplay {
                    duration_secs,
                    out_path,
                    reply,
                } => {
                    let snap = match ring.snapshot_replay(duration_secs) {
                        Ok(s) => s,
                        Err(e) => {
                            let _ = reply.send(Err(format!("replay buffer not ready yet: {e}")));
                            continue;
                        }
                    };
                    let vcfg = encoder.track_config();
                    let acfgs: Vec<AudioTrackConfig> = audio_tracks
                        .iter()
                        .map(|t| t.encoder.track_config())
                        .collect();
                    let audio_track_count = audio_tracks.len() as u8;
                    let recent_markers = replay_markers.clone();
                    let target_title_clone = target_title.clone();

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
                                            .send(Err(format!("failed to mux replay clip: {e}")));
                                        return;
                                    }
                                };
                                let size_bytes =
                                    fs::metadata(&out_path).map(|m| m.len()).unwrap_or(0);
                                if size_bytes == 0 {
                                    let _ = reply.send(Err("muxed replay file was empty".into()));
                                    return;
                                }
                                let file_name = out_path
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or("clip.mp4")
                                    .to_string();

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
                                    &file_name,
                                    mux.duration_ms,
                                    &vcfg,
                                    fps,
                                    audio_track_count,
                                    capture_mode,
                                    target_title_clone,
                                    &clip_markers,
                                );
                                info!(
                                    path = %out_path.display(),
                                    duration_ms = mux.duration_ms,
                                    size_bytes,
                                    "Saved Instant Replay clip from RAM ring"
                                );
                                let _ = reply.send(Ok(SavedMediaInfo {
                                    path: out_path,
                                    file_name,
                                    duration_ms: mux.duration_ms,
                                    size_bytes,
                                    markers_count: clip_markers.len(),
                                    is_clip: true,
                                }));
                            });
                    if let Err(e) = spawn_res {
                        warn!(error = %e, "Failed to spawn replay mux worker thread");
                    }
                }
                EngineCommand::AddMarker { label, reply } => {
                    let abs_us = (shared_monotonic_us() - base_pts_us).max(0);
                    let marker = if let Some(ref mut rec) = active_rec {
                        let t_ms = rec.started_at.elapsed().as_millis() as u64;
                        let m = TimelineMarker {
                            t_ms,
                            kind: MarkerKind::Manual,
                            label,
                        };
                        rec.markers.push(m.clone());
                        status.lock().markers_in_session = rec.markers.len();
                        m
                    } else {
                        TimelineMarker {
                            t_ms: (abs_us / 1_000) as u64,
                            kind: MarkerKind::Manual,
                            label,
                        }
                    };
                    replay_markers.push((abs_us, marker.clone()));
                    if replay_markers.len() > 256 {
                        replay_markers.drain(..128);
                    }
                    let _ = reply.send(marker);
                }
            }
        }

        if stop_flag.load(Ordering::Relaxed) {
            break;
        }

        // 2. Pace cleanly to target FPS while pulling the latest compositor frame.
        let now = Instant::now();
        if stream_interrupted {
            // Capture target closed (e.g. game window exited): never busy-spin or flood logs.
            if active_rec.is_none() {
                let snap = {
                    let mut st = status.lock();
                    st.state = RecorderState::Idle;
                    st.last_error = Some("Captured window closed".to_string());
                    st.clone()
                };
                if let Some(ref cb) = state_listener {
                    cb(snap);
                }
                stop_flag.store(true, Ordering::SeqCst);
                break;
            }
            if next_tick > now {
                thread::sleep(
                    next_tick
                        .saturating_duration_since(now)
                        .min(Duration::from_millis(20)),
                );
            }
        } else if next_tick > now {
            let wait_ms = next_tick.saturating_duration_since(now).as_millis() as u32;
            match stream.next_frame(wait_ms.clamp(1, 20)) {
                Ok(f) => latest_frame = f,
                Err(CaptureError::Timeout) => {}
                Err(err) => {
                    stream_interrupted = true;
                    warn!(error = %err, "Capture stream interrupted (target window closed); holding last frame cleanly");
                    let rem = next_tick.saturating_duration_since(Instant::now());
                    if !rem.is_zero() {
                        thread::sleep(rem.min(Duration::from_millis(20)));
                    }
                }
            }
        } else {
            match stream.next_frame(0) {
                Ok(f) => latest_frame = f,
                Err(CaptureError::Timeout) => {}
                Err(err) => {
                    stream_interrupted = true;
                    warn!(error = %err, "Capture stream interrupted (target window closed); holding last frame cleanly");
                }
            }
        }

        let now2 = Instant::now();
        if now2 < next_tick {
            continue;
        }
        next_tick += frame_period;
        if next_tick + frame_period * 4 < now2 {
            next_tick = now2 + frame_period;
        }

        // 3. Encode zero-copy GPU frame on strictly monotonic CFR-locked timestamps
        // (avoids Windows 1-15ms thread::sleep wakeup jitter AND prevents wall-clock re-anchors
        // under heavy CPU/GPU spikes from ever stepping PTS/DTS backwards).
        let nominal_pts_us = frame_idx as i64 * frame_period_us;
        let wall_pts_us = (shared_monotonic_us() - base_pts_us).max(0);
        let mut rel_pts_us = if wall_pts_us > nominal_pts_us + frame_period_us * 4 {
            frame_idx = (wall_pts_us / frame_period_us).max(frame_idx as i64) as u64;
            wall_pts_us
        } else {
            nominal_pts_us
        };
        if rel_pts_us <= last_video_pts_us {
            rel_pts_us = last_video_pts_us + frame_period_us;
        }
        last_video_pts_us = rel_pts_us;
        latest_frame.pts_us = rel_pts_us;
        let force_kf = force_next_keyframe || frame_idx.is_multiple_of(keyframe_interval_frames);
        force_next_keyframe = false;
        frame_idx = frame_idx.saturating_add(1);

        let mut disk_write_err: Option<String> = None;

        match encoder.encode(&latest_frame, force_kf) {
            Ok(pkts) => {
                consecutive_encode_errs = 0;
                for p in pkts {
                    if let Some(ref mut rec) = active_rec {
                        if disk_write_err.is_none() {
                            if let Err(e) = rec.writer.push_packet(p.clone()) {
                                warn!(error = %e, "Failed writing video packet to fMP4");
                                disk_write_err = Some(e.to_string());
                            }
                        }
                    }
                    ring.push(p);
                }
            }
            Err(err) => {
                consecutive_encode_errs = consecutive_encode_errs.saturating_add(1);
                warn!(error = %err, consecutive = consecutive_encode_errs, "Video encode error");
                if consecutive_encode_errs >= 10 && active_rec.is_some() && disk_write_err.is_none()
                {
                    disk_write_err = Some(format!("GPU encoder fault ({err})"));
                }
            }
        }

        // 4. Drain multi-track WASAPI streams, encode exact-tick AAC-LC, feed fMP4 + RAM ring.
        let sil_dur_us = ((silence_frames_per_tick as i64) * 1_000_000
            + i64::from(TARGET_SAMPLE_RATE) / 2)
            / i64::from(TARGET_SAMPLE_RATE);
        for track in &mut audio_tracks {
            let chunks = track.stream.drain_packets();
            for mut chunk in chunks {
                if track.apply_limiter {
                    track.limiter.process_in_place(&mut chunk.stereo_f32);
                }
                let frames = chunk.stereo_f32.len() / 2;
                let chunk_pts = (chunk.pts_us - base_pts_us).max(0);

                // Pad exact silent PCM across any >1 AAC frame gap (e.g. after 120 ms silence
                // hysteresis or WASAPI device reconnect) so contiguous AAC sample durations
                // inside MP4 stay locked 1:1 with the video timeline (zero cumulative A/V drift!).
                let pad_frames = compute_audio_gap_pad_frames(
                    track.pts_cursor_us,
                    chunk_pts,
                    TARGET_SAMPLE_RATE,
                );
                if pad_frames > 0 {
                    let mut remaining = pad_frames;
                    let mut pad_pts = track.pts_cursor_us;
                    let zero_chunk = [0.0f32; 1024 * 2];
                    while remaining > 0 {
                        let take = remaining.min(1024);
                        if let Ok(apks) = track
                            .encoder
                            .encode_stereo_f32(&zero_chunk[..take * 2], pad_pts)
                        {
                            for p in apks {
                                if let Some(ref mut rec) = active_rec {
                                    if disk_write_err.is_none() {
                                        if let Err(e) = rec.writer.push_packet(p.clone()) {
                                            disk_write_err = Some(e.to_string());
                                        }
                                    }
                                }
                                ring.push(p);
                            }
                        }
                        let step_us = ((take as i64) * 1_000_000
                            + i64::from(TARGET_SAMPLE_RATE) / 2)
                            / i64::from(TARGET_SAMPLE_RATE);
                        pad_pts += step_us;
                        remaining -= take;
                    }
                    track.pts_cursor_us = pad_pts;
                }

                let encode_pts = track.pts_cursor_us.max(chunk_pts);
                if let Ok(apks) = track
                    .encoder
                    .encode_stereo_f32(&chunk.stereo_f32, encode_pts)
                {
                    for p in apks {
                        if let Some(ref mut rec) = active_rec {
                            if disk_write_err.is_none() {
                                if let Err(e) = rec.writer.push_packet(p.clone()) {
                                    disk_write_err = Some(e.to_string());
                                }
                            }
                        }
                        ring.push(p);
                    }
                }
                let chunk_dur_us = ((frames as i64) * 1_000_000
                    + i64::from(TARGET_SAMPLE_RATE) / 2)
                    / i64::from(TARGET_SAMPLE_RATE);
                track.pts_cursor_us = encode_pts + chunk_dur_us;
            }
            // Keep silent loopback tracks locked to the shared monotonic video clock (`rel_pts_us`)
            // with >= 120 ms burst-jitter hysteresis so Bluetooth/Sonar/20 ms WASAPI bursts never
            // inject false silence or cause audible stutter/drift.
            let mut silence_iters = 0;
            while should_inject_silence(
                track.pts_cursor_us,
                rel_pts_us,
                sil_dur_us,
                AUDIO_SILENCE_GRACE_US,
            ) && silence_iters < 4
            {
                if let Ok(apks) = track
                    .encoder
                    .encode_stereo_f32(&track.silence_frame_buf, track.pts_cursor_us)
                {
                    for p in apks {
                        if let Some(ref mut rec) = active_rec {
                            if disk_write_err.is_none() {
                                if let Err(e) = rec.writer.push_packet(p.clone()) {
                                    disk_write_err = Some(e.to_string());
                                }
                            }
                        }
                        ring.push(p);
                    }
                }
                track.pts_cursor_us += sil_dur_us;
                silence_iters += 1;
            }
        }

        // If disk became full (ENOSPC) or inaccessible mid-recording, cleanly finalize all
        // prior intact GOPs, stop the recording, and notify Tray/HUD/UI immediately.
        if let Some(io_err) = disk_write_err {
            if let Some(rec) = active_rec.take() {
                warn!(
                    path = %rec.path.display(),
                    error = %io_err,
                    "Disk write failed mid-recording; finalizing intact footage and stopping cleanly"
                );
                let duration_ms = rec.writer.finalize().unwrap_or(0);
                let file_name = rec
                    .path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("recording.mp4")
                    .to_string();
                let vcfg = encoder.track_config();
                write_sidecar_for_output(
                    &rec.path,
                    &file_name,
                    duration_ms,
                    &vcfg,
                    fps,
                    audio_tracks.len() as u8,
                    capture_mode,
                    target_title.clone(),
                    &rec.markers,
                );
                let snap = {
                    let mut st = status.lock();
                    st.state = RecorderState::Error;
                    st.elapsed_secs = 0;
                    st.active_output_path = None;
                    st.markers_in_session = 0;
                    st.last_error = Some(format!(
                        "Recording stopped (disk full or I/O error): {io_err}"
                    ));
                    st.clone()
                };
                if let Some(ref cb) = state_listener {
                    cb(snap);
                }
            }
        }

        // 5. Tick HUD elapsed recording timer every second & refresh RAM ring telemetry.
        if let Some(ref mut rec) = active_rec {
            let secs = rec.started_at.elapsed().as_secs();
            if secs != rec.last_hud_tick_sec {
                rec.last_hud_tick_sec = secs;
                let rstats = ring.stats();
                let snap = {
                    let mut st = status.lock();
                    st.elapsed_secs = secs;
                    st.ring_buffered_secs = rstats.duration_us as f64 / 1_000_000.0;
                    st.ring_ram_bytes = rstats.byte_len;
                    st.clone()
                };
                if let Some(ref cb) = state_listener {
                    cb(snap);
                }
            }
        } else if last_stats_sync.elapsed() >= Duration::from_secs(1) {
            last_stats_sync = Instant::now();
            let rstats = ring.stats();
            let mut st = status.lock();
            st.ring_buffered_secs = rstats.duration_us as f64 / 1_000_000.0;
            st.ring_ram_bytes = rstats.byte_len;
        }
    }

    // Graceful teardown: finalize any in-flight recording so zero footage is ever lost on exit!
    if let Some(mut rec) = active_rec.take() {
        if let Ok(tail) = encoder.flush() {
            for p in tail {
                let _ = rec.writer.push_packet(p);
            }
        }
        for t in &mut audio_tracks {
            if let Ok(tail) = t.encoder.flush() {
                for p in tail {
                    let _ = rec.writer.push_packet(p);
                }
            }
        }
        if let Ok(duration_ms) = rec.writer.finalize() {
            let file_name = rec
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("recording.mp4")
                .to_string();
            let vcfg = encoder.track_config();
            write_sidecar_for_output(
                &rec.path,
                &file_name,
                duration_ms,
                &vcfg,
                fps,
                audio_tracks.len() as u8,
                capture_mode,
                target_title,
                &rec.markers,
            );
        }
    } else {
        let _ = encoder.flush();
    }

    for t in &mut audio_tracks {
        t.stream.stop();
    }
    stream.stop();
}

fn resolve_app_pid(
    cap_backend: &dyn qlen_capture::CaptureBackend,
    hint: &str,
) -> Option<(u32, String)> {
    let hint_lower = hint.trim().to_ascii_lowercase();
    if hint_lower.is_empty() {
        return None;
    }
    let windows = cap_backend.enumerate_windows().ok()?;
    windows
        .into_iter()
        .find(|w| {
            w.pid != 0
                && (w.process_name.to_ascii_lowercase().contains(&hint_lower)
                    || w.title.to_ascii_lowercase().contains(&hint_lower))
        })
        .map(|w| {
            let label = if !w.process_name.is_empty() {
                w.process_name
            } else {
                w.title
            };
            (w.pid, label)
        })
}

fn resolve_capture_target(
    cap_backend: &dyn qlen_capture::CaptureBackend,
    cfg_target: &CaptureTargetConfig,
) -> (CaptureTarget, CaptureModeKind, Option<u32>, Option<String>) {
    match cfg_target {
        CaptureTargetConfig::PrimaryMonitor | CaptureTargetConfig::AutoActiveGame => (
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
            if let Ok(windows) = cap_backend.enumerate_windows() {
                let hint_lower = title_hint.to_ascii_lowercase();
                let found = windows.into_iter().find(|w| {
                    w.id.to_string() == *title_hint
                        || w.title.to_ascii_lowercase().contains(&hint_lower)
                        || w.process_name.to_ascii_lowercase().contains(&hint_lower)
                });
                if let Some(w) = found {
                    return (
                        CaptureTarget::WindowId(w.id),
                        CaptureModeKind::Window,
                        Some(w.pid),
                        Some(w.title),
                    );
                }
            }
            (
                CaptureTarget::PrimaryMonitor,
                CaptureModeKind::Display,
                None,
                None,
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
    }
}

#[allow(clippy::too_many_arguments)]
fn write_sidecar_for_output(
    mp4_path: &Path,
    file_name: &str,
    duration_ms: u64,
    vcfg: &VideoTrackConfig,
    fps: u32,
    audio_tracks: u8,
    capture_mode: CaptureModeKind,
    target_title: Option<String>,
    markers: &[TimelineMarker],
) {
    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut sidecar = ClipSidecar::new(
        file_name,
        now_unix_ms,
        duration_ms,
        vcfg.width,
        vcfg.height,
        fps,
        1,
        vcfg.codec,
        capture_mode,
        target_title,
    );
    sidecar.audio_tracks = audio_tracks;
    sidecar.markers = markers.to_vec();
    let sc_path = sidecar_path_for_clip(mp4_path);
    if let Err(err) = sidecar.save_atomic(&sc_path) {
        warn!(path = %sc_path.display(), error = %err, "Failed to write clip sidecar");
    }
}

fn config_capture_fingerprint(cfg: &AppConfig) -> String {
    serde_json::json!({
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

/// Generates a unique, non-overwriting timestamped clip/recording filename in `clips_dir`.
pub fn generate_unique_media_path(clips_dir: &Path, suffix: &str) -> PathBuf {
    let _ = fs::create_dir_all(clips_dir);
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let base = format!("Qlen_{secs}_{suffix}");
    let candidate = clips_dir.join(format!("{base}.mp4"));
    if !candidate.exists() {
        return candidate;
    }
    for n in 1..1000u32 {
        let alt = clips_dir.join(format!("{base}_{n}.mp4"));
        if !alt.exists() {
            return alt;
        }
    }
    clips_dir.join(format!("{base}_{}.mp4", std::process::id()))
}

#[cfg(test)]
mod tests {
    use super::*;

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
