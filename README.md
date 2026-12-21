<p align="center">
  <img src="assets/brand/banner.svg" alt="Qlen: zero-copy screen and game recorder" width="880">
</p>

<p align="center">
  <a href="https://github.com/QubitMan-hub/Qlen/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/QubitMan-hub/Qlen/ci.yml?branch=main&style=flat-square&label=CI&color=22C55E&labelColor=111318" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-F4F4F5?style=flat-square&labelColor=111318" alt="GPL-3.0 License"></a>
  <img src="https://img.shields.io/badge/Windows%2010%2F11-v0.1.0%20Live%20Verified-22C55E?style=flat-square&labelColor=111318" alt="Windows Live Verified">
  <img src="https://img.shields.io/badge/macOS%2013%2B%20%7C%20Linux-v0.2%20CI%20Tested-F59E0B?style=flat-square&labelColor=111318" alt="macOS and Linux v0.2">
  <img src="https://img.shields.io/badge/built%20with-Rust-FF3B30?style=flat-square&labelColor=111318" alt="Built with Rust">
</p>

<p align="center">
  <sub><b>Cross-Platform Native Rust Recorder</b> &middot; <a href="https://github.com/QubitMan-hub/Qlen/releases">Releases</a> &middot; <a href="docs/DESIGN.md">Design System</a> &middot; Dropping a &#9733; Star helps a lot!</sub>
</p>

Got tired of screen recorders tanking FPS, chewing through SSD writes, or hiding simple clipping behind Electron bloat, ads, and forced accounts, so I built **Qlen**. It sits quietly in your system tray at **0.00% idle CPU** and **~2.7 MB private RAM** until you hit **Alt+F9** to record or **Alt+F10** to save the last 2 minutes straight from RAM.

## Platform Status

| Platform | Verification | Native Pipeline |
| :--- | :--- | :--- |
| **Windows 10 / 11 (x64)** | **v0.1.0 Live Hardware Verified** | Zero-copy WGC `ID3D11Texture2D` -> Media Foundation NVENC/QSV/AMF, WASAPI multi-track audio, crash-safe fMP4, Win32 tray + capture-excluded HUD, single portable `Qlen.exe` |
| **macOS 13+ (arm64 / x86_64)** | **v0.2 Compiled & CI-Tested** *(awaiting physical Mac hardware sign-off)* | Native `ScreenCaptureKit` zero-copy `IOSurface` + driver-free system/app audio, `VideoToolbox` H.264/HEVC 10-bit/AV1, CoreAudio mic + `AudioToolbox` AAC-LC, `NSStatusItem` menu bar, `NSWindowSharingNone` HUD, Carbon hotkeys, `NSPasteboard`, `Qlen.dmg` |
| **Linux (Wayland & X11)** | **v0.2 Compiled & CI-Tested** *(awaiting physical Linux desktop hardware sign-off)* | `xdg-desktop-portal` ScreenCast (persisted `restore_token`) + PipeWire DMA-BUF/MemFd + X11 fallback, VA-API (NV12 DMA-BUF / RGB upload) and NVENC hardware encode, PipeWire audio + AAC-LC, zero-GTK D-Bus `StatusNotifierItem` tray, portal `GlobalShortcuts` + X11 `XGrabKey`, `qlen-kms-helper` DRM/KMS DMA-BUF export, `Qlen.AppImage` & Flatpak |

## Measured Footprint (Windows 11, 1080p60 Live Hardware)

| Metric | Measured Result |
| :--- | :--- |
| **Idle tray daemon CPU** | **`0.000%`** (event-driven blocking sockets, zero polling wakeups) |
| **Idle tray daemon RAM** | **`2.69 MB`** private (`15.07 MB` working set) |
| **UI window RAM when closed** | **`0 MB`** (on-demand OS WebView child process exits completely on close) |
| **Replay buffer SSD writes** | **`0 bytes`** while buffering (in-RAM keyframe-aligned ring) |
| **Instant Replay clip save** | **`<100 ms`** core mux (`~180 ms` full CLI round-trip for 10s 1080p60 MP4) |
| **Active 1080p60 GPU + Dual Audio** | **`~2.3%` CPU** (in-process WGC + Intel QSV H.264 + dual WASAPI 48 kHz AAC) |
| **Single portable executable** | **`3.53 MB`** `Qlen.exe` (daemon + on-demand UI + CLI, zero FFmpeg required to record or trim) |

## What Makes It Different

- **Hardware-accelerated capture and encode:** Zero-copy GPU capture on Windows (`WGC` -> `Media Foundation`) and macOS (`ScreenCaptureKit` `IOSurface` -> `VideoToolbox`), plus native Linux `PipeWire` / `X11` -> `VA-API` / `NVENC` hardware encoding.
- **In-RAM replay buffer + crash-safe fMP4:** Continuous Instant Replay without burning SSD lifespan, plus fragmented MP4 recording with automatic in-place startup repair if your machine crashes or loses power (never touches finalized Fast-Start MP4s).
- **Per-app isolated audio + clean mic:** Captures system/app loopback and optional microphone on separate exact-sync 48 kHz AAC-LC tracks, with Bluetooth A2DP protection, XLR auto-centering, adaptive noise gate, and optional pure-Rust `nnnoiseless` (RNNoise) cleanup.
- **10-second share loop:** Pure-Rust streaming lossless trim (supports both MP4 and fMP4), 1-click Discord `10 MB` / `50 MB` file clipboard copy (`Ctrl+V` / `Cmd+V`), 9:16 vertical crop, GIF loops, and YouTube upload with auto `0:00` chapters from `Alt+M` markers.
- **HDR display support:** Clean GPU Rec.709 SDR tone-mapping on Windows v0.1.0 (with 10-bit HDR10 encoding on macOS VideoToolbox and Linux HEVC/AV1), plus SDR tone-mapping on web share.
- **Zero bloat policy:** No Electron, no background browser, no accounts, no cloud lock-in, no telemetry, no watermarks.

## Download & Install

- **Windows:** Download **`Qlen.exe`** (~3.5 MB) from [Releases](https://github.com/QubitMan-hub/Qlen/releases) and double-click it (zero installer wizard). Config lives in `%APPDATA%\Qlen\config.json` and WebView2 cache in `%LOCALAPPDATA%\Qlen\WebView2`.
- **macOS:** Download **`Qlen-<version>-macos-arm64.dmg`** (Apple Silicon) or **`x86_64.dmg`** (Intel) and drag `Qlen.app` to Applications. Grant Screen & System Audio Recording when prompted.
- **Linux:** Download **`Qlen-<version>-linux-x86_64.AppImage`** (or `aarch64.AppImage`), mark executable (`chmod +x`), and run. Config respects `$XDG_CONFIG_HOME/qlen/config.json`.
- **Verified self-updates:** In-app updates verify `SHA256SUMS.txt` over TLS 1.2+ from GitHub Releases and swap `Qlen.exe` / `$APPIMAGE` atomically with rollback (or stage `.dmg` into `~/Downloads` on macOS).

## Hotkeys

| Shortcut | Action |
| :--- | :--- |
| **`Alt+F9`** | Start / Stop recording |
| **`Alt+F10`** | Save instant replay clip from RAM |
| **`Alt+M`** | Drop timeline bookmark (auto-becomes YouTube chapter) |

## Build From Source

Requires [Rust stable](https://rustup.rs/) (and `libwebkit2gtk-4.1-dev libgtk-3-dev` on Linux for the on-demand UI shell).

```bash
git clone https://github.com/QubitMan-hub/Qlen.git
cd Qlen
cargo build --release --bin Qlen
```

Run the hardware probe or selftest:

```bash
cargo run --release --bin Qlen -- probe
cargo run --release --bin Qlen -- selftest
```

<p align="center">
  Like Qlen? Drop a &#9733; Star above, <a href="https://github.com/QubitMan-hub/Qlen/issues">open an issue</a>, or <a href="https://github.com/sponsors/QubitMan-hub"><b>&#9829; Sponsor on GitHub</b></a>
</p>

<p align="center"><sub>GNU General Public License v3.0 (<a href="LICENSE">LICENSE</a>). Built by <a href="https://github.com/QubitMan-hub">QubitMan</a> (creator of <a href="https://github.com/QubitMan-hub/ZergVOD">ZergVOD</a>).</sub></p>
