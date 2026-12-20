# Market Research: Real User Pain Points Across Windows, macOS & Linux

Synthesized from community threads across `r/pcmasterrace`, `r/obs`, `r/GeForceExperience`, `r/windowsapps`, `r/software`, `r/linux_gaming`, `r/linuxquestions`, `r/macgaming`, `r/macapps`, `r/opensource`, and Hacker News.

---

## 1. Windows Pain Points

### Competitor Failures
- **Medal.tv & Overwolf / Outplayed:** Widely criticized as heavy Electron/overlay RAM hogs (500 MB to 1.5 GB RAM idle), mandatory accounts, social feed clutter, ads, watermarks, and periodic game micro-stutters.
- **SteelSeries GG (Moments):** Panned on Reddit as bloated peripheral software pushing ads, giveaways, and heavy background processes just to get simple clipping.
- **NVIDIA ShadowPlay / AMD ReLive:** Very low CPU when working, but GPU-vendor locked, notorious for "Instant Replay randomly turning itself off", DRM/browser desktop-capture lockouts, mandatory login friction, zero multi-track live playback mixer, and zero 1-click `<10 MB` Discord export.
- **OBS Studio:** The open-source gold standard, but universally called "overbuilt for everyday recording and clipping": ~400 MB install, confusing scenes/sources/bitrate setup, no built-in clip library or instant trim/share UI, easy to misconfigure into CPU/GPU spikes or huge raw files that can't be pasted into Discord.
- **Windows Game Bar / Snipping Tool:** Inconsistent capture on exclusive fullscreen games, no reliable instant replay buffer, poor multi-track audio isolation.

### Top Windows User Demands
1. **Zero-setup Instant Replay** that actually stays ON and never silently fails or turns itself off.
2. **True zero-SSD-wear RAM ring buffer** so continuous 2-minute replay never burns through NVMe TBW.
3. **Automatic per-app audio isolation** (Game + Discord/VoIP + Mic + System Mix) without VoiceMeeter / virtual audio cables, plus a simple live volume mixer during playback.
4. **1-click `<10 MB` Discord compressor** (free Discord tier limit) and **fast YouTube upload** (lossless trim + auto chapters).
5. **Proper HDR-to-SDR tone-mapping** (biggest recurring complaint on modern OLED/HDR monitors: washed-out/blown-out clips).
6. **Rock-solid audio hardware support** (Bluetooth A2DP/HFP headsets, 44.1/96/192 kHz USB DACs, 2-ch XLR interfaces like Focusrite Scarlett where mic is Left-only, 5.1/7.1/Atmos surround, headset hotplug/replug).

---

## 2. macOS Pain Points

### Competitor Failures
- **QuickTime / `Cmd+Shift+5`:** Built-in and lightweight, but **cannot capture internal system/app audio** natively without installing third-party virtual audio drivers (BlackHole/Soundflower) and lacks a replay buffer entirely.
- **OBS Studio on macOS:** Tedious Replay Buffer + audio routing setup; misconfigured scenes quickly spin up fans and heat up MacBooks.
- **CleanShot X / Screen Studio:** Beloved for crisp UI and productivity tutorials, but expensive ($29+ to $229+/yr subscriptions) and **not built for background game replay buffering or multi-track audio**.
- **Medal / ShadowPlay:** Effectively absent or second-class on macOS.

### Top macOS User Demands
1. **Native `ScreenCaptureKit` video + built-in system/per-app audio** (macOS 13+ supports system & app audio natively with ZERO BlackHole/virtual kext!).
2. **Apple Silicon `VideoToolbox` zero-copy hardware encoding** (`IOSurface` -> `VTCompressionSession`, HEVC/H.264/AV1 on M3/M4) keeping MacBooks completely cool and silent (<1% CPU).
3. **Lightweight menu bar app** with instant replay + screen/region/window recording + quick trim/export for Discord/Slack/YouTube.

---

## 3. Linux (Wayland & X11) Pain Points

### Competitor Failures
- **OBS Studio on Wayland:** Flatpak sandbox friction, needing manual `obs-vkcapture` + `OBS_VKCAPTURE=1 %command%` per Steam game, high CPU/GPU overhead on high-refresh-rate monitors, occasional HEVC block-alignment bugs in editors.
- **Wayland `xdg-desktop-portal` friction:** Repeated permission popups break hands-off background replay buffers unless portal restore tokens (`persist_mode = 2`) are properly persisted or direct DRM/KMS capture is available.
- **`gpu-screen-recorder` ("ShadowPlay for Linux"):** Praised heavily for <1% CPU via DRM/KMS + DMA-BUF + PipeWire zero-copy, **but** users constantly complain about missing polish: needing custom bash scripts, `killall -SIGUSR1` keybindings, no built-in minimal library/trimmer/mixer/Discord-compressor UI.

### Top Linux User Demands
1. **True zero-copy DMA-BUF pipeline** (PipeWire via `xdg-desktop-portal` with persisted restore tokens for Wayland, plus optional tiny privileged DRM/KMS helper for zero-prompt full-monitor capture like `gpu-screen-recorder`).
2. **Native PipeWire per-app audio isolation** (isolating Game + Discord + Mic cleanly out of the box, no JACK/PulseAudio hacks).
3. **Clean tray daemon + minimal built-in clip library, trimmer, multi-track mixer, and `<10 MB` Discord export** so Linux users finally get the same polish as commercial apps with 0% bloat.

---

## 4. Universal "Killer Product" Formula

Across all three OSes, users are begging for the exact same thing:
1. **Invisible when idle:** Native tray/menubar daemon at **0.00% CPU, <10 MB RAM**.
2. **True GPU zero-copy while recording:** **<1.5% CPU**, zero frame drops, zero PCIe readback, zero SSD wear (RAM replay ring).
3. **Universal capture modes:** Auto-detect active game, pick any window, pick any monitor, or draw a screen region (with clean cursor & privacy masking options).
4. **Effortless audio:** Automatic Game/App + Discord/VoIP + Mic + Mix tracks, built-in adaptive mic noise gate, XLR mono auto-center, surround/Atmos downmix, and live playback mixer.
5. **Instant Review & Share (zero clutter):** Open library instantly -> scrub timeline -> trim visually -> annotate/draw (pen, arrows, boxes, text, blur/redact sensitive info for tutorials!) -> **1-click `<10 MB` Discord copy** (auto-targets 10 MB / 50 MB / 500 MB / Original) OR **1-click YouTube upload** with auto `0:00` chapters.
6. **100% honest software:** Open source, zero accounts, zero telemetry, zero ads, zero Electron, signed auto-updates.
