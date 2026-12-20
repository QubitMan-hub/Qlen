# Architecture Blueprint & Battle-Tested Lessons from ZergVOD

This document combines:
1. The **cross-platform zero-copy Rust architecture** designed to beat ZergVOD by 3-5x on CPU/RAM efficiency while running natively on Windows, macOS, and Linux.
2. **Every hard-won reliability lesson from 41 releases of ZergVOD (`v1.0` -> `v4.1.0`)** so none of those real-world bugs ever reappear.

---

## 1. Why This Will Be Way More Efficient Than ZergVOD

ZergVOD (C#/.NET Framework 4.x) achieved ~595 KB exe, 0% idle CPU, ~5 MB idle RAM, and ~4.5% active CPU / ~240 MB active RAM by spawning an external `ffmpeg.exe` subprocess fed by 5 Windows named pipes.

**VeloCap eliminates the FFmpeg subprocess bottleneck entirely for live capture & replay:**

| Layer | ZergVOD (v4.1.0) | VeloCap Target (Rust Native) |
|---|---|---|
| **Core binary** | Windows-only C# + external 100 MB FFmpeg | Native Rust binary per OS (Win/Mac/Linux), **zero external FFmpeg needed to record/replay/trim** |
| **Video capture** | `ffmpeg.exe` (`gfxcapture`) | **In-process native OS GPU handles:** WGC `ID3D11Texture2D` (Win), `ScreenCaptureKit` `IOSurface` (macOS), PipeWire `DMA-BUF` + optional KMS helper (Linux) |
| **Hardware encode** | Out-of-process FFmpeg encoder | **In-process GPU zero-copy:** Media Foundation / NVENC / QSV / AMF (Win), `VideoToolbox` (macOS), VA-API / NVENC / Vulkan Video (Linux) |
| **Audio pipeline** | C# WASAPI -> 5 named pipes -> FFmpeg AAC | In-process lock-free ring -> native AAC/Opus encoder (CoreAudio/AudioToolbox on Mac, MF/fdk-aac/opus on Win/Linux) |
| **Replay buffer** | MPEG-TS pipe parsed in RAM (~256 MB) | **Direct encoded packet ring** (NAL units + PTS/DTS + explicit `is_keyframe` flag) in bounded RAM (~80-150 MB) |
| **Clip save speed** | ~380 ms (spawns `ffmpeg.exe` remux) | **<50 ms** (in-process MP4/fMP4 muxer writes directly from RAM ring!) |
| **Active CPU** | ~4.5% (3.4% FFmpeg + 1.1% app) | **<1.5% total CPU** |
| **Active RAM (excl. ring)** | ~245 MB (202 MB FFmpeg + 43 MB app) | **<35 MB total** |
| **Idle in tray** | 0.00% CPU, ~5.4 MB RAM | **0.00% CPU, ~3-6 MB RAM** |

---

## 2. Clean Modular Workspace Structure (Organize From Commit #1)

```text
VeloCap/
  Cargo.toml                  # Rust workspace root
  crates/
    velocap-core/             # Config, state machine, encoded RAM ring, MP4/fMP4 muxer, storage/retention, updater
    velocap-capture/          # Platform traits + OS backends (win_wgc, mac_sck, linux_pipewire, linux_kms)
    velocap-encode/           # Zero-copy GPU encoders (win_mf/nvenc/qsv/amf, mac_vt, linux_vaapi/nvenc) + HDR tonemap shader
    velocap-audio/            # WASAPI / CoreAudio+SCK / PipeWire capture, resampler, channel-mask downmix, MicGate, soft-knee limiter
    velocap-export/           # Lossless trimmer, smart bitrate planner, 10MB/50MB/500MB compressor, YouTube helper
    velocap-hotkey/           # Cross-platform global hotkeys (combat-modifier tolerant + conflict fallback)
    velocap-daemon/           # Headless native tray/menubar daemon + local loopback API + CLI/self-test runner
  ui/                         # Minimal, ultra-clean Library/Player/Settings UI (loaded ONLY when window is open -> 0 MB UI RAM when closed!)
  docs/                       # Research, architecture, user guide
  .github/workflows/          # Cross-platform CI (Windows, macOS arm64/x64, Linux) + signed/checksummed releases
```

### UI Architecture Decision (Zero Electron Rule)
- **NEVER keep a WebView or browser renderer alive when the window is closed.**
- The tray/menubar daemon runs pure Rust (~3-6 MB RAM).
- For the on-demand Library/Player/Settings UI, evaluate cleanly in Phase 1:
  - **Option 1 (Recommended for ultra-crisp video playback + minimal footprint):** Embedded pure-Rust **localhost loopback HTTP+Range server** + lightweight on-demand **native WebView window** (or Tauri v2 window that completely **destroys its WebView process on close**, or **Slint/GPUI** if video decode + canvas drawing + WebAudio live 5-track mixer can be matched cleanly). Note: `<video>` + `<canvas>` + WebAudio in an on-demand system WebView gives hardware-decoded 4K60 playback, native scrubbing, smooth drawing/blur annotations, and 5-track live audio mixing for ~0 KB of bundled media codecs — and **0 MB RAM the moment the window closes**!
  - Whichever UI shell is chosen, **strictly enforce**: minimal modern design, dark/light system theme, zero visual clutter, zero animations that lag, instant <150 ms window open.

---

## 3. Battle-Tested Lessons from ZergVOD (Build Into VeloCap From Day 1)

Every single item below was a REAL bug caught and fixed in ZergVOD production across 41 releases. Never repeat any of them:

### Capture & Encoding
1. **Keyframe-exact RAM ring boundaries:** Never guess keyframes by wall clock or periodic container headers (like MPEG-TS 100 ms PAT). Tag every encoded packet directly with the encoder's `is_keyframe` boolean so every replay clip & session ALWAYS starts on byte 0 of an IDR keyframe (zero frozen opening frames!).
2. **Atomic tail snapshot + drain on stop:** When stopping a session, atomically snapshot remaining completed chunks + live tail under one lock, and drain the encoder queue before flushing so the last 1-5 seconds are NEVER dropped.
3. **Never pass wall-clock `-t` when remuxing streams to EOF:** Wall-clock duration drifts slightly from PTS on multi-minute sessions, causing premature broken-pipe aborts. Always remux cleanly to EOF and record actual PTS duration.
4. **Never delete part files before reader finishes:** Guard streaming deletion with an explicit `fed_parts` atomic counter; track `active_dirs` so startup crash-recovery NEVER touches a newly started live session.
5. **Retry zero-copy GPU probe once & never overwrite good cache during tests:** A transient compositor/WGC glitch during startup must never permanently downgrade a user from <1% GPU zero-copy to 15% CPU copy.
6. **Exclude on-screen HUD from capture:** On Windows call `SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)`; on macOS set `NSWindow.sharingType = .none`; on Linux use layer-shell/exclusion so the REC timer pill is NEVER burned into full-monitor recordings.
7. **HDR-to-SDR tone-mapping:** Detect HDR monitors/swapchains (`DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020`, macOS EDR, Linux color-management) and apply a fast GPU shader tone-map to SDR Rec.709 (or optionally record HDR10) so clips never look washed out on Discord/YouTube.
8. **Window capture sanity:** On Windows, enumerate real visible non-cloaked non-iconic game HWNDs (ignoring 0x0 Win11 UAC/IME helper windows like `UAC_InputIndicatorOverlayWnd` and anti-cheat launchers). Handle game resize/minimize gracefully without breaking an active session.

### Audio (The #1 Source of Real-World Bug Reports)
9. **Native mix-format capture + clean resampler:** Capture endpoints in their native sample rate/bit depth/channel layout (avoiding Windows `AUTOCONVERTPCM` loopback static on 44.1/96/192 kHz DACs and 5.1/7.1 headsets), with phase-continuous resampling across audio AND silent packets (8 kHz to 384 kHz).
10. **Exact speaker-mask downmixing:** Parse `WAVEFORMATEXTENSIBLE.dwChannelMask` (Windows) / CoreAudio `AudioChannelLayout` (macOS) / PipeWire `SPA_AUDIO_CHANNEL_*` (Linux) so 2.1, Quad, 5.1, 5.1 Side, 7.1, and 7.1.4 Dolby Atmos/Spatial Audio downmix symmetrically with zero LFE imbalance.
11. **2-channel XLR mic auto-centering:** Detect single-input interfaces (Focusrite Scarlett, Behringer, Audient, GoXLR) where Input 1 (Left) or Input 2 (Right) is active and the other channel is >20 dB quieter, and center to mono automatically (preserving true stereo mics).
12. **80 ms burst jitter tolerance:** USB 1 ms SOF jitter, Bluetooth A2DP/HFP batching, and virtual audio drivers (Sonar, VoiceMeeter) routinely burst 40-80 ms packets. Stay strictly contiguous within +/-80 ms during active audio and only gently re-sync clock drift on silent packets (eliminates all micro-gap crackles).
13. **Device invalidation & hotplug recovery:** Explicitly check capture error codes (`AUDCLNT_E_DEVICE_INVALIDATED` / `0x88890004`, CoreAudio device-list change, PipeWire node disconnect) and reconnect in ~250 ms instead of recording permanent silence.
14. **4-tier Windows WASAPI init + fresh `IAudioClient`:** Always re-activate a fresh `IAudioClient` before fallback retries; support event-driven -> polling fallback (for VoiceMeeter/Nahimic/VB-Cable/BT HFP) and `eConsole` -> `eCommunications` -> `eMultimedia` default endpoint fallback.
15. **Per-app capture dead-PID tolerance:** On Windows 10 2004+/11, never permanently mark per-app loopback as `"unsupported"` when an app restarts (`0x80070057`/`0x80070490`); check OS build first and retry cleanly.
16. **Bluetooth Hi-Fi protection:** Never open Bluetooth headset mics with `AUDCLNT_STREAMOPTIONS_RAW` or communications-call category that forces A2DP -> Hands-Free muffled audio; provide a clear `Microphone: None` option + live `"Test audio"` diagnostic showing exact detected format and same-headset warning.
17. **Adaptive soft `MicGate` + 80 Hz HPF + soft-knee Mix limiter:** Learn steady analog preamp static hiss (even loud -30 dBFS open-mic hiss) over rolling 0.5s minimum windows, attenuate smoothly (-34 dB idle, 5 ms attack to exact 1.0 unity gain, 440 ms hold), and apply a transparent soft-knee limiter above -1.3 dBFS on Mix so loud game + boosted mic peaks never digitally clip.

### Hotkeys & Reliability
18. **Combat-modifier-tolerant hotkeys + conflict fallback:** Users hold `Shift` or `Ctrl` during gameplay (and EU `AltGr` sends `Ctrl+Alt`). Register all primary hotkeys first, then register `+Shift`/`+Ctrl` tolerance variants only when non-colliding. If another app (like NVIDIA ShadowPlay on `Alt+F10`) already owns a hotkey (`err 1409`), automatically install a read-only pass-through observer (never blocks keys) and log every hotkey registration + press.
19. **Instant Replay ON by default (with 0% CPU when idle):** Gamers expect the Save Clip hotkey to work out of the box without remembering to start a recording first. Keep 0% CPU when idle / no target active, and make the behavior unmistakable via HUD pill + crisp audible SFX.
20. **Monotonic 64-bit clocks everywhere:** Never use 32-bit signed `TickCount` for timers/debounces (breaks after 24.9 days of Modern Standby uptime).
21. **Atomic config & cache files:** Write all JSON/cache files via `.tmp` + atomic rename; if config JSON is corrupt, reset cleanly to `CurrentVersion` without running legacy migrations.
22. **Signed auto-updates with rollback:** Verify SHA-256 + asymmetric signature (Ed25519 / RSA-3072) before replacing binary, and roll back cleanly if launching the new binary fails.

### Player, Editor & Share UX
23. **Strict media/WebAudio cleanup on switch & delete:** Always pause, strip `src`, `load()`, and disconnect WebAudio source/gain nodes before replacing DOM or switching videos (prevents phantom audio playing over the next video).
24. **Minimal Pro Fullscreen Player:** Single click in fullscreen toggles play/pause and NEVER accidentally exits on rapid clicks; auto-hiding HUD + cursor; YouTube-style hover-expand draggable volume slider; smooth exponential trackpad pinch-to-zoom (`Math.exp(-dy * k)`); `Space`/`K`/`J`/`L`/`,`/`.`/`M`/`F`/`0`/`[`/`]` shortcuts; guard sidebar arrow keys when fullscreen is active.
25. **Live refresh must never wipe active edits/drawings:** Guard background library polling so active drawing sessions or open Share panels are never clobbered; keep drawings visible for ~3.5s during playback with smooth fade-out; prevent callout auto-pause re-trigger loops on resume.
26. **Lossless-first Share + YouTube 1-Click Upload:**
    - Instant lossless stream-copy (`-c copy`) whenever source already fits size target or Original/YouTube mode is chosen.
    - 1-click `<10 MB` Discord / `50 MB` / `500 MB` / `Original` / `YouTube` (direct YouTube Studio upload dialog + Explorer file highlight + auto `0:00` chapters from markers/callouts/audio spikes + 0 ms passthrough on untrimmed whole videos).
    - Clipboard writes with retry loop (handles transient OS clipboard locks).
    - Background delete retries + cache invalidation + never leave orphaned sidecar files.
