<p align="center">
  <img src="assets/brand/banner.svg" alt="Qlen: zero-copy screen and game recorder" width="880">
</p>

<p align="center">
  <a href="https://github.com/QubitMan-hub/Qlen/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/QubitMan-hub/Qlen/ci.yml?branch=main&style=flat-square&label=CI&color=22C55E&labelColor=111318" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-F4F4F5?style=flat-square&labelColor=111318" alt="GPL-3.0 License"></a>
  <img src="https://img.shields.io/badge/v0.1.0-Windows%2010%2F11-22C55E?style=flat-square&labelColor=111318" alt="Windows 10 and 11">
  <img src="https://img.shields.io/badge/built%20with-Rust-FF3B30?style=flat-square&labelColor=111318" alt="Built with Rust">
</p>

<p align="center">
  <sub><b>v0.1.0 (Windows 10/11 Focus; macOS &amp; Linux in progress for v0.2)</b> &middot; <a href="https://github.com/QubitMan-hub/Qlen/releases">Releases</a> &middot; <a href="docs/DESIGN.md">Design System</a> &middot; Dropping a &#9733; Star helps a lot!</sub>
</p>

Got tired of screen recorders tanking FPS, chewing through SSD writes, or hiding simple clipping behind Electron bloat, ads, and forced accounts, so I built **Qlen**. It sits quietly in your Windows system tray at **0.00% idle CPU** and **~2.8 MB private RAM** until you hit **Alt+F9** to record or **Alt+F10** to save the last 2 minutes straight from RAM in **~43 ms**.

## Platform Status

| Platform | Target | Status |
| :--- | :--- | :--- |
| **Windows 10 / 11 (x64)** | **v0.1.0** | Live zero-copy WGC capture, Media Foundation NVENC/QSV/AMF encode, WASAPI multi-track audio, crash-safe fMP4, RAM replay ring, single portable `Qlen.exe` |
| **macOS 13+** | **v0.2 (In Progress)** | CoreGraphics/VideoToolbox/CoreAudio foundation and `.dmg` packaging scaffold in repo; full live `ScreenCaptureKit` capture, menu bar tray, and global hotkeys planned for v0.2 |
| **Linux (Wayland / X11)** | **v0.2 (In Progress)** | DRM/VA-API/PipeWire probe, `qlen-kms-helper` scaffold, and AppImage/Flatpak packaging in repo; full live PipeWire DMA-BUF capture and portal shortcuts planned for v0.2 |

## Measured Footprint (Windows 11, 1080p60 Live)

| Metric | Measured Result |
| :--- | :--- |
| **Idle tray daemon CPU** | **`0.000%`** (event-driven blocking sockets, zero polling wakeups) |
| **Idle tray daemon RAM** | **`2.8 MB`** private (`9.9 MB` pre-tray / `14.7 MB` tray working set) |
| **UI window RAM when closed** | **`0 MB`** (on-demand Edge WebView2 child process exits completely on close) |
| **Replay buffer SSD writes** | **`0 bytes`** while buffering (in-RAM keyframe-aligned ring) |
| **Instant Replay clip save** | **`~43 ms`** (direct fast-start MP4 mux, zero re-encoding) |
| **Active 1080p60 GPU + Audio** | **`~2.1 to 2.9%` CPU** (in-process WGC + Media Foundation + WASAPI) |
| **Single portable executable** | **`~3.3 MB`** `Qlen.exe` (daemon + on-demand UI + CLI, zero FFmpeg required to record or trim) |

## What Makes It Different

- **True zero-copy GPU capture:** Keeps frames in VRAM from Windows Graphics Capture to hardware NVENC / Quick Sync / AMF encoding with zero CPU pixel readback.
- **In-RAM replay buffer + crash-safe fMP4:** Continuous Instant Replay without burning SSD lifespan, plus fragmented MP4 recording with automatic in-place startup repair if your PC crashes or loses power.
- **Per-app isolated audio + clean mic:** Captures system/game loopback and optional microphone on separate exact-sync 48 kHz AAC-LC tracks, with Bluetooth A2DP protection, XLR auto-centering, adaptive noise gate, and optional pure-Rust `nnnoiseless` (RNNoise) cleanup.
- **10-second share loop:** Pure-Rust streaming lossless trim (supports both MP4 and fMP4), 1-click Discord `10 MB` / `50 MB` clipboard copy (`Ctrl+V`), 9:16 vertical crop, GIF loops, and YouTube upload with auto `0:00` chapters from `Alt+M` markers.
- **10-bit HDR support:** Records native HDR10 masters or tone-maps to Rec.709 SDR on the GPU without washed-out colors.
- **Zero bloat policy:** No Electron, no background browser, no accounts, no cloud lock-in, no telemetry, no watermarks.

## Download & Install (Windows v0.1.0)

1. Download **`Qlen.exe`** (~3.3 MB) from [Releases](https://github.com/QubitMan-hub/Qlen/releases) and double-click it (zero installer wizard, zero external runtime setup).
2. Config is stored cleanly in `%APPDATA%\Qlen\config.json` and WebView2 cache in `%LOCALAPPDATA%\Qlen\WebView2` (never leaves stray files next to `Qlen.exe`).
3. In-app updates verify `SHA256SUMS.txt` over TLS 1.2+ from GitHub Releases and swap atomically with automatic rollback.

## Hotkeys

| Shortcut | Action |
| :--- | :--- |
| **`Alt+F9`** | Start / Stop recording |
| **`Alt+F10`** | Save instant replay clip from RAM |
| **`Alt+M`** | Drop timeline bookmark (auto-becomes YouTube chapter) |

## Build From Source

Requires [Rust stable](https://rustup.rs/) (Windows 10/11 for live v0.1.0 recording; workspace builds and tests cleanly on Windows, macOS, and Linux).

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
