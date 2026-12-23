use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use qlen_core::shared_monotonic_us;
use tracing::{debug, warn};
use windows::core::{implement, Interface, GUID, PCWSTR};
use windows::Win32::Foundation::{CloseHandle, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Media::Audio::{
    eCapture, eCommunications, eConsole, eMultimedia, eRender, ActivateAudioInterfaceAsync,
    IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
    IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient, IMMDevice,
    IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING, AUDCLNT_SHAREMODE_SHARED,
    AUDCLNT_STREAMFLAGS_EVENTCALLBACK, AUDCLNT_STREAMFLAGS_LOOPBACK, AUDIOCLIENT_ACTIVATION_PARAMS,
    AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
    AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
    PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_ALL};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::Registry::{RegGetValueW, HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ};
use windows::Win32::System::Threading::{CreateEventW, SetEvent, WaitForSingleObject};

use super::devices::{ensure_com_mta, extensible, extract_channel_mask};
use crate::dsp::{
    AdaptiveMicGate, BurstJitterTracker, ChannelDownmixer, CleanMicDenoiser,
    PhaseContinuousResampler, XlrAutoCenter, TARGET_SAMPLE_RATE,
};
use crate::{AudioCaptureStream, AudioError, AudioPacketPcm, AudioResult, AudioSourceSpec};

/// Options controlling microphone DSP stages on a capture stream.
#[derive(Debug, Clone, Copy)]
pub struct CaptureDspOptions {
    pub xlr_auto_center: bool,
    pub mic_gate_enabled: bool,
    pub clean_mic_rnnoise: bool,
}

impl Default for CaptureDspOptions {
    fn default() -> Self {
        Self {
            xlr_auto_center: true,
            mic_gate_enabled: true,
            clean_mic_rnnoise: false,
        }
    }
}

/// Hardened Windows WASAPI capture stream:
/// - Native mix-format capture + phase-continuous resampler (no AUTOCONVERTPCM static)
/// - Exact speaker-mask downmix (2.1..7.1.4 Atmos)
/// - 4-tier init with fresh `IAudioClient` re-activation (event -> polling -> role fallback)
/// - Per-app process loopback (Win10 build >= 20348 / Win11) with seamless SystemLoopback fallback
/// - `AUDCLNT_E_DEVICE_INVALIDATED` automatic ~250 ms reconnect loop
/// - Bluetooth Hi-Fi protection (never uses RAW/communications-call options)
pub struct WasapiCaptureStream {
    stop_flag: Arc<AtomicBool>,
    queue: Arc<Mutex<Vec<AudioPacketPcm>>>,
    all_apps: Arc<AtomicBool>,
    worker: Option<JoinHandle<()>>,
}

impl WasapiCaptureStream {
    pub fn start(source: AudioSourceSpec, dsp: CaptureDspOptions) -> AudioResult<Self> {
        let stop_flag = Arc::new(AtomicBool::new(false));
        let queue = Arc::new(Mutex::new(Vec::<AudioPacketPcm>::with_capacity(64)));

        // Validate process loopback OS build upfront (Microsoft introduced process loopback in
        // Windows build 20348 / Windows 11 21H2, NOT Windows 10 19041).
        if matches!(
            source,
            AudioSourceSpec::ProcessLoopback { .. } | AudioSourceSpec::AppLoopback { .. }
        ) && !supports_process_loopback_os_build()
        {
            return Err(AudioError::InitFailed(
                "Windows per-app process loopback requires Windows build 20348+ (Windows 11)"
                    .into(),
            ));
        }

        let stop_clone = Arc::clone(&stop_flag);
        let queue_clone = Arc::clone(&queue);
        let all_apps = Arc::new(AtomicBool::new(false));
        let all_apps_clone = Arc::clone(&all_apps);
        let worker = thread::Builder::new()
            .name(format!("qlen-wasapi-{:?}", source.role()))
            .spawn(move || {
                capture_thread_main(source, dsp, stop_clone, queue_clone, &all_apps_clone);
            })
            .map_err(|e| AudioError::InitFailed(format!("spawn audio thread failed: {e}")))?;

        Ok(Self {
            stop_flag,
            queue,
            all_apps,
            worker: Some(worker),
        })
    }
}

/// Returns `true` if the system currently has at least one active WASAPI microphone endpoint.
pub fn has_active_mic_endpoint() -> bool {
    ensure_com_mta();
    let Ok(enumerator): Result<IMMDeviceEnumerator, _> =
        (unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) })
    else {
        return false;
    };
    for role in [eConsole, eCommunications, eMultimedia] {
        if unsafe { enumerator.GetDefaultAudioEndpoint(eCapture, role) }.is_ok() {
            return true;
        }
    }
    false
}

impl AudioCaptureStream for WasapiCaptureStream {
    fn drain_packets(&mut self) -> Vec<AudioPacketPcm> {
        let mut guard = self.queue.lock();
        std::mem::take(&mut *guard)
    }

    fn records_all_apps(&self) -> bool {
        self.all_apps.load(Ordering::Relaxed)
    }

    fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        if let Some(handle) = self.worker.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for WasapiCaptureStream {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ActiveClient {
    client: IAudioClient,
    capture: IAudioCaptureClient,
    event: Option<HANDLE>,
    sample_rate: u32,
    channels: u16,
    channel_mask: u32,
    bits_per_sample: u16,
    is_float: bool,
}

impl Drop for ActiveClient {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
            if let Some(ev) = self.event.take() {
                let _ = CloseHandle(ev);
            }
        }
    }
}

fn capture_thread_main(
    source: AudioSourceSpec,
    dsp: CaptureDspOptions,
    stop: Arc<AtomicBool>,
    queue: Arc<Mutex<Vec<AudioPacketPcm>>>,
    all_apps: &AtomicBool,
) {
    ensure_com_mta();
    let is_mic = matches!(
        source,
        AudioSourceSpec::DefaultMic | AudioSourceSpec::MicDevice(_)
    );

    let mut xlr = XlrAutoCenter::new(is_mic && dsp.xlr_auto_center);
    let mut gate = AdaptiveMicGate::new(TARGET_SAMPLE_RATE, is_mic && dsp.mic_gate_enabled);
    let mut denoiser = CleanMicDenoiser::new(is_mic && dsp.clean_mic_rnnoise);
    let mut jitter = BurstJitterTracker::new(TARGET_SAMPLE_RATE);

    let mut f32_scratch = Vec::with_capacity(4096);
    let mut stereo_scratch = Vec::with_capacity(4096);
    let mut resampled_scratch = Vec::with_capacity(4096);

    // The app whose own sound cannot be captured. All sound is recorded instead until it restarts.
    let mut broken: Option<AudioSourceSpec> = None;
    let mut consecutive_open_failures: u32 = 0;
    let mut logged_permission_denied = false;

    while !stop.load(Ordering::Relaxed) {
        let route = current_route(&source, broken.as_ref());
        let Some(effective_source) = route.source.clone() else {
            // The app is not running yet.
            sleep_interruptible(&stop, ROUTE_CHECK_INTERVAL);
            continue;
        };
        let active = match open_wasapi_4tier(&effective_source) {
            Ok(c) => {
                consecutive_open_failures = 0;
                all_apps.store(broken.is_some(), Ordering::Relaxed);
                c
            }
            Err(err) => {
                consecutive_open_failures = consecutive_open_failures.saturating_add(1);
                let err_text = err.to_string();
                let is_perm_denied = err_text.contains("0x80070005")
                    || err_text.to_ascii_lowercase().contains("access is denied");
                let is_not_impl = err_text.contains("0x80004001")
                    || err_text.contains("0x80070057")
                    || err_text.to_ascii_lowercase().contains("not implemented");

                // Seamless fallback: if per-app ProcessLoopback is unsupported on this OS/PID
                // (e.g. Win10, elevated game, or UWP sandbox), fall back to SystemLoopback
                // immediately instead of producing a silent recording.
                // Only for a source that is meant to end up with all system audio. A voice chat track
                // must never fill up with game sound.
                let may_use_system = match &source {
                    AudioSourceSpec::ProcessLoopback { .. } => true,
                    AudioSourceSpec::AppLoopback { include, .. } => !include,
                    _ => false,
                };
                if may_use_system
                    && matches!(effective_source, AudioSourceSpec::ProcessLoopback { .. })
                    && (is_not_impl || is_perm_denied || consecutive_open_failures >= 2)
                {
                    warn!(
                        error = %err,
                        "Per-app process loopback unavailable; falling back to SystemLoopback"
                    );
                    broken = Some(effective_source);
                    continue;
                }
                // Nothing opens right now, so the app itself may be fine.
                broken = None;

                if is_mic && is_perm_denied {
                    if !logged_permission_denied {
                        warn!(
                            error = %err,
                            "Windows Microphone privacy permission denied; continuing without mic"
                        );
                        logged_permission_denied = true;
                    }
                    sleep_interruptible(&stop, Duration::from_secs(10));
                    continue;
                }

                // Exponential backoff (250 ms -> 2 s -> 5 s) so missing/unplugged devices
                // never burn CPU polling 4x/sec while still hot-reconnecting cleanly.
                let backoff_ms = match consecutive_open_failures {
                    1..=2 => 250,
                    3..=5 => 2_000,
                    _ => 5_000,
                };
                debug!(
                    error = %err,
                    backoff_ms,
                    "WASAPI open failed; retrying after backoff"
                );
                sleep_interruptible(&stop, Duration::from_millis(backoff_ms));
                continue;
            }
        };

        let downmixer = ChannelDownmixer::new(active.channels, active.channel_mask);
        let mut resampler = PhaseContinuousResampler::new(active.sample_rate, TARGET_SAMPLE_RATE);
        jitter.reset();

        debug!(
            rate = active.sample_rate,
            channels = active.channels,
            float = active.is_float,
            event_driven = active.event.is_some(),
            "WASAPI stream started"
        );

        let mut invalidated = false;
        let mut last_route_check = Instant::now();
        let mut waiting: Vec<(AudioPacketPcm, bool)> = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            // Follow the user: another default device, or the chosen app started or closed.
            if last_route_check.elapsed() >= ROUTE_CHECK_INTERVAL {
                last_route_check = Instant::now();
                if current_route(&source, broken.as_ref()) != route {
                    debug!("Audio route changed; reopening the stream");
                    break;
                }
            }
            if let Some(ev) = active.event {
                let _ = unsafe { WaitForSingleObject(ev, 25) };
            } else {
                thread::sleep(Duration::from_millis(10));
            }

            loop {
                let next_len = match unsafe { active.capture.GetNextPacketSize() } {
                    Ok(n) => n,
                    Err(e) if is_invalidated_hr(e.code()) => {
                        warn!("WASAPI device invalidated (0x88890004); reconnecting in ~250 ms");
                        invalidated = true;
                        break;
                    }
                    Err(e) => {
                        warn!(error = %e, "WASAPI stream failed; reconnecting");
                        invalidated = true;
                        break;
                    }
                };
                if next_len == 0 {
                    break;
                }

                let mut data_ptr: *mut u8 = std::ptr::null_mut();
                let mut num_frames: u32 = 0;
                let mut flags: u32 = 0;
                let get_res = unsafe {
                    active
                        .capture
                        .GetBuffer(&mut data_ptr, &mut num_frames, &mut flags, None, None)
                };
                if get_res.is_err() {
                    invalidated = true;
                    break;
                }

                let is_silent = (flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32)) != 0;
                f32_scratch.clear();
                let total_samples = (num_frames as usize) * usize::from(active.channels);
                if is_silent || data_ptr.is_null() {
                    f32_scratch.resize(total_samples, 0.0);
                } else {
                    decode_pcm_to_f32(
                        data_ptr,
                        total_samples,
                        active.bits_per_sample,
                        active.is_float,
                        &mut f32_scratch,
                    );
                }

                let _ = unsafe { active.capture.ReleaseBuffer(num_frames) };

                // 1. Exact speaker-mask stereo downmix
                downmixer.downmix(&f32_scratch, &mut stereo_scratch);
                // 2. Phase-continuous resampler to 48 kHz across audio AND silence
                resampler.process(&stereo_scratch, &mut resampled_scratch);

                // 3. Microphone DSP chain: XLR auto-center -> Adaptive MicGate -> optional nnnoiseless
                if is_mic && !resampled_scratch.is_empty() {
                    xlr.process_in_place(&mut resampled_scratch);
                    gate.process_in_place(&mut resampled_scratch);
                    denoiser.process_in_place(&mut resampled_scratch);
                }

                if !resampled_scratch.is_empty() {
                    let packet = AudioPacketPcm {
                        pts_us: 0,
                        sample_rate: TARGET_SAMPLE_RATE,
                        stereo_f32: resampled_scratch.clone(),
                    };
                    waiting.push((packet, is_silent));
                }
            }

            stamp_waiting(&mut jitter, shared_monotonic_us(), &mut waiting);
            let mut q = queue.lock();
            // Cap backlog at ~2 seconds if consumer stalls so RAM stays strictly bounded.
            if q.len() > 256 {
                q.drain(..128);
            }
            q.extend(waiting.drain(..).map(|(packet, _)| packet));
            drop(q);

            if invalidated {
                break;
            }
        }

        drop(active);
        if invalidated && !stop.load(Ordering::Relaxed) {
            sleep_interruptible(&stop, Duration::from_millis(250));
        }
    }
}

/// Sets the times of packets that were all waiting at `now_us`. After a stall of this thread the
/// first ones are old, and how much sound waits behind them tells how old.
fn stamp_waiting(
    jitter: &mut BurstJitterTracker,
    now_us: i64,
    waiting: &mut [(AudioPacketPcm, bool)],
) {
    let mut behind: usize = waiting.iter().map(|(p, _)| p.stereo_f32.len() / 2).sum();
    for (packet, is_silent) in waiting {
        let frames = packet.stereo_f32.len() / 2;
        behind -= frames;
        let arrived_us = now_us - (behind as i64 * 1_000_000) / i64::from(TARGET_SAMPLE_RATE);
        packet.pts_us = jitter.align_pts_us(arrived_us, frames, *is_silent);
    }
}

const ROUTE_CHECK_INTERVAL: Duration = Duration::from_secs(2);

/// Where the audio of a source comes from right now.
#[derive(PartialEq)]
struct Route {
    /// `None` while the chosen app is not running.
    source: Option<AudioSourceSpec>,
    /// Endpoint id behind "default device" sources.
    default_device: Option<String>,
}

fn current_route(source: &AudioSourceSpec, broken: Option<&AudioSourceSpec>) -> Route {
    let mut source = match source {
        AudioSourceSpec::AppLoopback {
            process_name,
            include,
        } => match (find_process(process_name), include) {
            (Some(pid), _) => Some(AudioSourceSpec::ProcessLoopback {
                pid,
                include_tree: *include,
            }),
            (None, true) => None,
            // Nothing to leave out.
            (None, false) => Some(AudioSourceSpec::SystemLoopback),
        },
        other => Some(other.clone()),
    };
    if broken.is_some() && source.as_ref() == broken {
        source = Some(AudioSourceSpec::SystemLoopback);
    }
    let flow = match source {
        Some(AudioSourceSpec::SystemLoopback) => Some(eRender),
        Some(AudioSourceSpec::DefaultMic) => Some(eCapture),
        _ => None,
    };
    let default_device = flow.and_then(|flow| unsafe {
        let enumerator: IMMDeviceEnumerator =
            CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).ok()?;
        let id = enumerator
            .GetDefaultAudioEndpoint(flow, eConsole)
            .and_then(|d| d.GetId())
            .ok()?;
        let text = id.to_string().ok();
        CoTaskMemFree(Some(id.0.cast()));
        text
    });
    Route {
        source,
        default_device,
    }
}

/// Process id of a running app. Browsers and chat apps run many processes under one name. Their
/// audio belongs to the whole tree, so this returns the top one.
fn find_process(name: &str) -> Option<u32> {
    let mut found: Vec<(u32, u32)> = Vec::new();
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let mut next = Process32FirstW(snapshot, &mut entry);
        while next.is_ok() {
            let exe = &entry.szExeFile;
            let len = exe.iter().position(|&c| c == 0).unwrap_or(exe.len());
            if same_app(&String::from_utf16_lossy(&exe[..len]), name) {
                found.push((entry.th32ProcessID, entry.th32ParentProcessID));
            }
            next = Process32NextW(snapshot, &mut entry);
        }
        let _ = CloseHandle(snapshot);
    }
    top_process(&found)
}

/// Compares process names. Users may type "Discord" for "Discord.exe".
fn same_app(a: &str, b: &str) -> bool {
    let stem = |s: &str| s.trim().to_lowercase().trim_end_matches(".exe").to_string();
    stem(a) == stem(b)
}

/// From `(pid, parent pid)` pairs of one app, the first whose parent is not the same app.
fn top_process(found: &[(u32, u32)]) -> Option<u32> {
    found
        .iter()
        .find(|(_, parent)| !found.iter().any(|(pid, _)| pid == parent))
        .or(found.first())
        .map(|&(pid, _)| pid)
}

/// 4-tier WASAPI initializer that ALWAYS activates a fresh `IAudioClient` before every retry.
fn open_wasapi_4tier(source: &AudioSourceSpec) -> AudioResult<ActiveClient> {
    if let AudioSourceSpec::ProcessLoopback { pid, include_tree } = *source {
        return open_process_loopback_client(pid, include_tree);
    }

    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .map_err(|e| AudioError::InitFailed(format!("MMDeviceEnumerator: {e}")))?
    };

    let (flow, is_loopback) = match source {
        AudioSourceSpec::SystemLoopback | AudioSourceSpec::LoopbackDevice(_) => (eRender, true),
        AudioSourceSpec::DefaultMic | AudioSourceSpec::MicDevice(_) => (eCapture, false),
        // `current_route` turns an app into one of the other sources.
        AudioSourceSpec::ProcessLoopback { .. } | AudioSourceSpec::AppLoopback { .. } => {
            return Err(AudioError::InitFailed("not a device source".into()));
        }
    };

    let candidate_devices: Vec<IMMDevice> = match source {
        AudioSourceSpec::LoopbackDevice(id) | AudioSourceSpec::MicDevice(id) => {
            let wide: Vec<u16> = id.encode_utf16().chain(std::iter::once(0)).collect();
            match unsafe { enumerator.GetDevice(PCWSTR(wide.as_ptr())) } {
                Ok(d) => vec![d],
                Err(e) => return Err(AudioError::InitFailed(format!("GetDevice failed: {e}"))),
            }
        }
        _ => {
            // Tier 1-4 endpoint role cascade: eConsole -> eCommunications -> eMultimedia.
            let mut list = Vec::new();
            for role in [eConsole, eCommunications, eMultimedia] {
                if let Ok(d) = unsafe { enumerator.GetDefaultAudioEndpoint(flow, role) } {
                    list.push(d);
                }
            }
            list
        }
    };

    if candidate_devices.is_empty() {
        return Err(AudioError::InitFailed(
            "no active WASAPI endpoint found".into(),
        ));
    }

    let mut last_err = String::new();
    for dev in candidate_devices {
        // Tier A: Event-driven native mix format on a fresh IAudioClient.
        match init_device_client(&dev, is_loopback, true) {
            Ok(c) => return Ok(c),
            Err(e) => {
                debug!(error = %e, "WASAPI event-driven tier failed; retrying fresh IAudioClient in polling mode");
            }
        }
        // Tier B: Polling fallback on a FRESH IAudioClient (VoiceMeeter/Nahimic/VB-Cable/BT HFP).
        match init_device_client(&dev, is_loopback, false) {
            Ok(c) => return Ok(c),
            Err(e) => last_err = e.to_string(),
        }
    }

    Err(AudioError::InitFailed(format!(
        "all 4 WASAPI init tiers failed: {last_err}"
    )))
}

fn init_device_client(
    dev: &IMMDevice,
    is_loopback: bool,
    event_driven: bool,
) -> AudioResult<ActiveClient> {
    unsafe {
        let client: IAudioClient = dev
            .Activate(CLSCTX_ALL, None)
            .map_err(|e| AudioError::InitFailed(format!("Activate(IAudioClient): {e}")))?;

        let fmt_ptr = client
            .GetMixFormat()
            .map_err(|e| AudioError::InitFailed(format!("GetMixFormat: {e}")))?;
        if fmt_ptr.is_null() {
            return Err(AudioError::InitFailed("GetMixFormat returned null".into()));
        }

        let wf = &*fmt_ptr;
        let sample_rate = wf.nSamplesPerSec;
        let channels = wf.nChannels;
        let bits_per_sample = wf.wBitsPerSample;
        let channel_mask = extract_channel_mask(wf);
        let is_float = is_ieee_float_format(wf);

        let mut flags = 0u32;
        if is_loopback {
            flags |= AUDCLNT_STREAMFLAGS_LOOPBACK;
        }
        if event_driven {
            flags |= AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
        }

        // 100 ms buffer (1_000_000 in 100ns units) gives generous headroom for 80 ms BT/Sonar bursts.
        let init_res =
            client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 1_000_000, 0, fmt_ptr, None);
        CoTaskMemFree(Some(fmt_ptr.cast()));
        init_res.map_err(|e| AudioError::InitFailed(format!("IAudioClient::Initialize: {e}")))?;

        let event = if event_driven {
            let ev = CreateEventW(None, false, false, None)
                .map_err(|e| AudioError::InitFailed(format!("CreateEventW: {e}")))?;
            if let Err(e) = client.SetEventHandle(ev) {
                let _ = CloseHandle(ev);
                return Err(AudioError::InitFailed(format!("SetEventHandle: {e}")));
            }
            Some(ev)
        } else {
            None
        };

        let capture: IAudioCaptureClient = match client.GetService() {
            Ok(c) => c,
            Err(e) => {
                if let Some(ev) = event {
                    let _ = CloseHandle(ev);
                }
                return Err(AudioError::InitFailed(format!(
                    "GetService(IAudioCaptureClient): {e}"
                )));
            }
        };

        if let Err(e) = client.Start() {
            if let Some(ev) = event {
                let _ = CloseHandle(ev);
            }
            return Err(AudioError::InitFailed(format!("IAudioClient::Start: {e}")));
        }

        Ok(ActiveClient {
            client,
            capture,
            event,
            sample_rate,
            channels,
            channel_mask,
            bits_per_sample,
            is_float,
        })
    }
}

struct OwnedEventHandle(HANDLE);

// SAFETY: Win32 Event HANDLEs are thread-safe kernel objects closed once when the last Arc drops.
unsafe impl Send for OwnedEventHandle {}
unsafe impl Sync for OwnedEventHandle {}

impl Drop for OwnedEventHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

#[implement(IActivateAudioInterfaceCompletionHandler)]
struct ProcessLoopbackHandler {
    event: Arc<OwnedEventHandle>,
}

impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackHandler_Impl {
    fn ActivateCompleted(
        &self,
        _op: windows_core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
    ) -> windows::core::Result<()> {
        unsafe {
            let _ = SetEvent(self.event.0);
        }
        Ok(())
    }
}

/// Opens a Windows 10 2004+/11 per-app process loopback stream via `ActivateAudioInterfaceAsync`.
fn open_process_loopback_client(pid: u32, include_tree: bool) -> AudioResult<ActiveClient> {
    unsafe {
        let done_ev = Arc::new(OwnedEventHandle(
            CreateEventW(None, false, false, None)
                .map_err(|e| AudioError::InitFailed(format!("CreateEventW: {e}")))?,
        ));

        let mode = if include_tree {
            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
        } else {
            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
        };

        let mut activation_params = AUDIOCLIENT_ACTIVATION_PARAMS {
            ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
            Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                    TargetProcessId: pid,
                    ProcessLoopbackMode: mode,
                },
            },
        };

        // Construct VT_BLOB PROPVARIANT manually without leaking memory.
        let mut prop = PROPVARIANT::default();
        let raw_vt = &mut (*prop.Anonymous.Anonymous);
        raw_vt.vt = windows::Win32::System::Variant::VT_BLOB;
        raw_vt.Anonymous.blob.cbSize = std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32;
        raw_vt.Anonymous.blob.pBlobData =
            (&mut activation_params as *mut AUDIOCLIENT_ACTIVATION_PARAMS).cast::<u8>();

        let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackHandler {
            event: Arc::clone(&done_ev),
        }
        .into();

        let op_res = ActivateAudioInterfaceAsync(
            VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
            &IAudioClient::IID,
            Some(&prop),
            &handler,
        );
        // Zero out borrowed blob pointer before PROPVARIANT drops so PropVariantClear doesn't free stack!
        {
            let raw_vt_clear = &mut (*prop.Anonymous.Anonymous);
            raw_vt_clear.vt = windows::Win32::System::Variant::VT_EMPTY;
            raw_vt_clear.Anonymous.blob.cbSize = 0;
            raw_vt_clear.Anonymous.blob.pBlobData = std::ptr::null_mut();
        }

        let op = op_res.map_err(|e| {
            AudioError::InitFailed(format!("ActivateAudioInterfaceAsync(pid={pid}): {e}"))
        })?;

        let wait = WaitForSingleObject(done_ev.0, 2000);
        if wait != WAIT_OBJECT_0 {
            return Err(AudioError::InitFailed(
                "ActivateAudioInterfaceAsync timed out".into(),
            ));
        }

        let mut hr = windows::core::HRESULT(0);
        let mut unk = None;
        op.GetActivateResult(&mut hr, &mut unk)
            .map_err(|e| AudioError::InitFailed(format!("GetActivateResult: {e}")))?;
        hr.ok()
            .map_err(|e| AudioError::InitFailed(format!("Process loopback activate HR: {e}")))?;

        let client: IAudioClient = unk
            .ok_or_else(|| AudioError::InitFailed("null process loopback IAudioClient".into()))?
            .cast()
            .map_err(|e| AudioError::InitFailed(format!("QI IAudioClient: {e}")))?;

        // Process loopback always uses 48 kHz 32-bit float stereo cleanly.
        let wf = WAVEFORMATEX {
            wFormatTag: 3, // WAVE_FORMAT_IEEE_FLOAT
            nChannels: 2,
            nSamplesPerSec: TARGET_SAMPLE_RATE,
            nAvgBytesPerSec: TARGET_SAMPLE_RATE * 8,
            nBlockAlign: 8,
            wBitsPerSample: 32,
            cbSize: 0,
        };

        let ev = CreateEventW(None, false, false, None)
            .map_err(|e| AudioError::InitFailed(format!("CreateEventW: {e}")))?;

        let init_res = client.Initialize(
            AUDCLNT_SHAREMODE_SHARED,
            AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK,
            1_000_000,
            0,
            &wf,
            None,
        );
        if let Err(e) = init_res {
            let _ = CloseHandle(ev);
            return Err(AudioError::InitFailed(format!(
                "Process loopback Initialize: {e}"
            )));
        }
        if let Err(e) = client.SetEventHandle(ev) {
            let _ = CloseHandle(ev);
            return Err(AudioError::InitFailed(format!(
                "Process loopback SetEventHandle: {e}"
            )));
        }

        let capture: IAudioCaptureClient = match client.GetService() {
            Ok(c) => c,
            Err(e) => {
                let _ = CloseHandle(ev);
                return Err(AudioError::InitFailed(format!("GetService: {e}")));
            }
        };
        if let Err(e) = client.Start() {
            let _ = CloseHandle(ev);
            return Err(AudioError::InitFailed(format!("Start: {e}")));
        }

        Ok(ActiveClient {
            client,
            capture,
            event: Some(ev),
            sample_rate: TARGET_SAMPLE_RATE,
            channels: 2,
            channel_mask: 0x3,
            bits_per_sample: 32,
            is_float: true,
        })
    }
}

/// Returns `true` if the Windows build number supports `AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK`.
///
/// Microsoft introduced per-process WASAPI loopback in Windows build 20348 (Windows Server 2022 /
/// Windows 11 21H2 build 22000). Windows 10 2004-22H2 (builds 19041-19045) do NOT support it.
pub const fn build_number_supports_process_loopback(build: u32) -> bool {
    build >= 20348
}

/// Checks CurrentBuildNumber in HKLM to confirm Windows build >= 20348 (Windows 11 / Server 2022).
pub fn supports_process_loopback_os_build() -> bool {
    let subkey: Vec<u16> = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\0"
        .encode_utf16()
        .collect();
    let value: Vec<u16> = "CurrentBuildNumber\0".encode_utf16().collect();
    let mut buf = [0u16; 32];
    let mut byte_len = (buf.len() * 2) as u32;
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            PCWSTR(value.as_ptr()),
            RRF_RT_REG_SZ,
            None,
            Some(buf.as_mut_ptr().cast::<c_void>()),
            Some(&mut byte_len),
        )
    };
    if status.is_err() {
        return false; // Safely fall back to SystemLoopback if registry query is restricted.
    }
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    let build_str = String::from_utf16_lossy(&buf[..end]);
    build_str
        .trim()
        .parse::<u32>()
        .is_ok_and(build_number_supports_process_loopback)
}

const KSDATAFORMAT_SUBTYPE_IEEE_FLOAT: GUID =
    GUID::from_u128(0x0000_0003_0000_0010_8000_00aa_0038_9b71);

fn is_ieee_float_format(wf: &WAVEFORMATEX) -> bool {
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    wf.wFormatTag == WAVE_FORMAT_IEEE_FLOAT
        || extensible(wf).is_some_and(|ext| {
            let subformat = ext.SubFormat;
            subformat == KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
        })
}

fn decode_pcm_to_f32(
    ptr: *const u8,
    total_samples: usize,
    bits_per_sample: u16,
    is_float: bool,
    out: &mut Vec<f32>,
) {
    out.reserve(total_samples);
    unsafe {
        if is_float && bits_per_sample == 32 {
            let slice = std::slice::from_raw_parts(ptr.cast::<f32>(), total_samples);
            out.extend_from_slice(slice);
        } else if bits_per_sample == 16 {
            let slice = std::slice::from_raw_parts(ptr.cast::<i16>(), total_samples);
            for &s in slice {
                out.push(f32::from(s) / 32768.0);
            }
        } else if bits_per_sample == 24 {
            let bytes = std::slice::from_raw_parts(ptr, total_samples * 3);
            for chunk in bytes.as_chunks::<3>().0 {
                let raw = ((i32::from(chunk[2]) << 24)
                    | (i32::from(chunk[1]) << 16)
                    | (i32::from(chunk[0]) << 8))
                    >> 8;
                out.push(raw as f32 / 8_388_608.0);
            }
        } else if bits_per_sample == 32 {
            let slice = std::slice::from_raw_parts(ptr.cast::<i32>(), total_samples);
            for &s in slice {
                out.push(s as f32 / 2_147_483_648.0);
            }
        } else {
            out.resize(total_samples, 0.0);
        }
    }
}

fn is_invalidated_hr(hr: windows::core::HRESULT) -> bool {
    hr == AUDCLNT_E_DEVICE_INVALIDATED || hr == AUDCLNT_E_SERVICE_NOT_RUNNING
}

fn sleep_interruptible(stop: &AtomicBool, total: Duration) {
    let end = Instant::now() + total;
    while !stop.load(Ordering::Relaxed) && Instant::now() < end {
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_audio_is_found_by_process_name() {
        // Electron style: 10 is the app, 11 and 12 are its helpers, 5 is Explorer.
        assert_eq!(top_process(&[(11, 10), (10, 5), (12, 10)]), Some(10));
        assert_eq!(top_process(&[]), None);
        assert!(same_app("Discord.exe", "discord"));
        assert!(!same_app("DiscordHelper.exe", "Discord"));

        let me = std::env::current_exe().expect("exe");
        let name = me.file_name().expect("name").to_string_lossy();
        assert!(find_process(&name).is_some());
        assert_eq!(find_process("no-such-app-for-qlen-test"), None);
        let route = |process_name: &str, include, broken: Option<&AudioSourceSpec>| {
            let process_name = process_name.to_string();
            let source = AudioSourceSpec::AppLoopback {
                process_name,
                include,
            };
            current_route(&source, broken).source
        };
        let missing = "no-such-app-for-qlen-test";
        let all_sound = Some(AudioSourceSpec::SystemLoopback);
        assert_eq!(route(missing, true, None), None);
        assert_eq!(route(missing, false, None), all_sound);
        // An app that cannot be left out gives all sound, but only until it has a new process id.
        let app = route(&name, false, None).expect("this test runs");
        assert_eq!(route(&name, false, Some(&app)), all_sound);
        let before_restart = AudioSourceSpec::ProcessLoopback {
            pid: 4,
            include_tree: false,
        };
        assert_eq!(route(&name, false, Some(&before_restart)), Some(app));
    }

    #[test]
    fn sound_that_waited_during_a_stall_keeps_its_place() {
        let mut jitter = BurstJitterTracker::new(TARGET_SAMPLE_RATE);
        let mut last = None;
        // 10 ms packets. The thread stalls once, and 9 packets wait for it.
        for (now_ms, count) in [(10, 1), (20, 1), (115, 9), (120, 1), (130, 1)] {
            let packet = AudioPacketPcm {
                pts_us: 0,
                sample_rate: TARGET_SAMPLE_RATE,
                stereo_f32: vec![0.5; 480 * 2],
            };
            let mut waiting = vec![(packet, false); count];
            stamp_waiting(&mut jitter, now_ms * 1_000, &mut waiting);
            for (packet, _) in waiting {
                if let Some(last) = last.replace(packet.pts_us) {
                    let step: i64 = packet.pts_us - last;
                    assert!((9_900..=10_100).contains(&step), "{step} us at {now_ms} ms");
                }
            }
        }
    }

    #[test]
    fn process_loopback_requires_build_20348_or_newer() {
        // Windows 10 2004-22H2 (builds 19041-19045) do NOT support process loopback.
        assert!(!build_number_supports_process_loopback(19041));
        assert!(!build_number_supports_process_loopback(19045));
        assert!(!build_number_supports_process_loopback(20347));
        // Windows Server 2022 (20348) and Windows 11 (22000+) DO support process loopback.
        assert!(build_number_supports_process_loopback(20348));
        assert!(build_number_supports_process_loopback(22000));
        assert!(build_number_supports_process_loopback(26100));
    }
}
