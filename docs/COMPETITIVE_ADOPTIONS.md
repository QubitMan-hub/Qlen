# Qlen Competitive Adoptions & Design Spec

This document captures the highest-leverage engineering patterns and UX features observed across leading lightweight recorders (**GPU Screen Recorder**, **QuickRecorder**, **ObsLite**, **Echo (`echoclip`)**, **Steam Game Recording**, **Screen Studio**, **Cap.so**, and **ShareX**), filtered strictly through Qlen's core goals.

## Non-Negotiable Product Invariants

Every adoption below must satisfy all five invariants. If an implementation violates any of these, simplify or defer it rather than compromising the core:

1. **Zero recording quality loss:** Keep the capture-to-encode pipeline GPU-resident (zero-copy). Local masters preserve full fidelity, frame pacing, and native HDR when enabled. Untrimmed exports and trims use lossless stream copy wherever possible.
2. **Lightweight & fast:** Target `< 1.5%` CPU and `< 60 MB` RAM when the daemon is armed/idle (`< 100 MB` active recording). No background browser/Electron engine. Instant hotkey response and fast cold start.
3. **Zero-config ease of setup:** Must work reliably on first launch across varied GPUs, multi-monitor setups, Bluetooth/USB/XLR audio gear, and OS permission models. Smart defaults, progressive disclosure.
4. **Minimal, professional UI/UX:** Calm, modern, uncluttered visual design. Every control earns its pixels. No gamified clutter, no ads, no forced accounts, no watermarks.
5. **Production-ready from Day 1:** Crash-safe file formats, deterministic automated tests, clean error diagnostics, strict compiler/clippy hygiene, and cross-platform CI parity (Windows, macOS, Linux).

---

## Stage 1: Bake Into Foundation & Milestone 1 (Format & Pipeline Decisions)

These decisions are cheapest and cleanest to lock in right now before recording/storage formats solidify:

### 1. In-Place Crash-Safe fMP4 + Startup Repair (from `ObsLite`)
- Write fragmented MP4 (`moof`/`mdat` segments) directly during capture so a power cut, GPU driver reset, or crash never corrupts a recording.
- On daemon startup, detect any unfinalized `.mp4` and repair its header/index **in place** without copying or re-encoding payload bytes.
- Benefit: Instant crash survival, zero MKV-to-MP4 remux delay, and half the SSD write amplification.

### 2. Versioned Sidecar Metadata Schema (`<clip>.qlen.json`)
Reserve a tiny, forward-compatible sidecar file alongside recordings from day 1:
- **1-key Timeline Bookmark Markers (`Alt+M`):** Inspired by Steam Game Recording. Drops `{ "t_ms": ..., "kind": "manual", "label": null }` with zero capture overhead. Lets users jump straight to key moments in long recordings and auto-generates `0:00` YouTube chapters on export.
- **Optional Cursor/Click Event Log (Desktop/Window mode only):** Inspired by Screen Studio, done the zero-overhead way. Logging `(t_ms, x, y, button_state)` at 60 Hz takes `~0.01%` CPU and `~50 KB/min`. Disabled automatically for fullscreen/game capture; enables optional export-time smooth cursor & click auto-zoom later with **zero** live capture cost.

### 3. Hybrid Replay Ring Architecture (from `GPU Screen Recorder` + `Steam`)
- **Default:** In-RAM keyframe-aligned ring buffer (zero SSD wear, sub-second clip dump for 30s to 5min clips).
- **Optional bounded disk-ring mode:** Design the ring trait so a disk-backed circular buffer (e.g., max 4-10 GB for 8 GB RAM laptops or 20+ minute rewind) plugs into the same interface cleanly without rewriting buffer logic later.

### 4. Privacy-First Isolated App/Window Capture (from `QuickRecorder`)
- Leverage native single-window/app capture (`WGC` on Windows, `ScreenCaptureKit` `SCContentFilter` on macOS, `xdg-desktop-portal` on Linux) so notifications, DMs, or password managers popping up over a window never leak into the recording.
- On Linux, keep the background daemon free of GTK/WebKit dependencies by using `ksni` (D-Bus tray) and `ashpd` (XDG Desktop Portals).

### 5. First-Class Scriptable CLI (`qlen`) Over Daemon IPC (from `Cap.so` + `ShareX`)
- Expose clean CLI subcommands over the existing `qlen-daemon` IPC: `qlen probe`, `qlen record`, `qlen clip`, `qlen mark`, `qlen export`, `qlen status`.
- Benefit: End-to-end automated testing in CI, power-user automation, and clean scripting/agent workflows at near-zero extra code cost.

---

## Stage 2: Milestone 2 (Audio, HDR & Platform Depth)

### 6. Per-App Multi-Track Audio Isolation + Post-Record Mix (from `Echo` + `GPU Screen Recorder` + `ZergVOD`)
- Capture Game/Target App, Voice Chat (e.g., Discord), Microphone, and System/Music into separate tracks inside the MP4 using native APIs:
  - Windows: WASAPI Process Loopback (`AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS`) + hardened device/channel handling (auto-center 2ch XLR mono, downmix 5.1/7.1/Atmos cleanly, auto-recover on `AUDCLNT_E_DEVICE_INVALIDATED`, jitter-tolerant buffering for Bluetooth/Sonar).
  - macOS: ScreenCaptureKit native per-app audio (driver-free, no BlackHole required).
  - Linux: PipeWire per-stream audio hooks with unified A/V clock sync.
- Users can mute copyrighted music or adjust voice/mic balance **after** recording before sharing.

### 7. Pure-Rust Real-Time Mic Noise Suppression (`nnnoiseless`) (from `ObsLite`)
- Optional 1-click "Clean mic" toggle powered by `nnnoiseless` (pure-Rust RNNoise port, `< 1%` CPU, zero external runtime/VRAM).
- Strictly bypasses audio untouched when disabled so calibrated studio mics suffer zero quality degradation.

### 8. Native 10-Bit HDR Capture + Auto SDR Tone-Map on Share (from `GPU Screen Recorder`)
- Capture HDR displays natively in 10-bit HEVC/AV1 so local recordings never look washed out.
- Automatically tone-map to SDR **only** when exporting for SDR targets (Discord/web/GIF), keeping local masters pristine.

### 9. Optional Isolated Linux KMS Helper (`qlen-kms-helper`) (from `GPU Screen Recorder`)
- Wayland PipeWire portal remains the default zero-privilege path.
- For power users wanting maximum-FPS full-monitor capture bypassing compositor overhead, isolate only the tiny privileged KMS reader into a minimal helper binary while keeping `qlen-daemon` and `qlen-ui-shell` completely unprivileged.

---

## Stage 3: Milestone 3 (The 10-Second Capture-to-Share Workflow)

Keep the on-demand UI shell minimal, calm, and fast (spawn on open, exit cleanly on close):

### 10. Minimal 10-Second Share Bar (from `ZergVOD` + `Echo` + `ShareX`)
- **Instant lossless trim:** Keyframe-accurate stream copy (no re-encode, 0 quality loss, ~1s export).
- **1-click Discord fit:** Auto-size to 10 MB / 50 MB / Original + copy the `.mp4` directly to the OS clipboard (`Ctrl+V` into Discord).
- **1-click YouTube upload:** Zero-copy passthrough for untrimmed clips, auto-generated `0:00` timeline chapters from `Alt+M` markers, opens upload flow directly.
- **1-click 9:16 vertical crop:** Quick center/reframe export for Shorts, Reels, and TikTok.
- **1-click GIF / WebP loop:** Fast short loop export for GitHub PRs, Slack, Linear, and bug reports.

### 11. Opt-In Export-Time "Demo Polish" (from `Screen Studio`)
- Powered purely by the sidecar cursor/click log on desktop/window recordings (hidden or off by default for game clips).
- Lets devs and creators toggle smooth cursor paths, subtle click zoom, and clean padded framing at export time without slowing down recording by even 1 FPS.

---

## Explicit Anti-Goals (What We Will NOT Build)

- **No accounts, cloud hosting, social feeds, telemetry bloat, or watermarks.**
- **No always-running Electron/Chromium shell or idle GPU preview canvas.**
- **No OBS-style multi-scene/source graph UI.** Capture targets stay 1-click: Display, Window/App, Region, or Game.
- **No bundled 500 MB+ local AI/Whisper weights in the core installer.** Keep the binary lean and fast.
- **No unverified UI controls.** Every setting exposed in the UI must have working backend wiring, sane fallback behavior, and test coverage.
