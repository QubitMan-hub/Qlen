<p align="center">
  <img src="assets/brand/banner.svg" alt="Qlen: zero-copy screen and game recorder" width="880">
</p>

<p align="center">
  <a href="https://github.com/QubitMan-hub/Qlen/actions/workflows/ci.yml"><img src="https://img.shields.io/github/actions/workflow/status/QubitMan-hub/Qlen/ci.yml?branch=main&style=flat-square&label=CI&color=22C55E&labelColor=111318" alt="CI status"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-F4F4F5?style=flat-square&labelColor=111318" alt="GPL-3.0 License"></a>
  <img src="https://img.shields.io/badge/platforms-Windows%20%C2%B7%20macOS%20%C2%B7%20Linux-A1A1AA?style=flat-square&labelColor=111318" alt="Windows, macOS, Linux">
  <img src="https://img.shields.io/badge/built%20with-Rust-FF3B30?style=flat-square&labelColor=111318" alt="Built with Rust">
</p>

<p align="center">
  <sub><b>Early Development (Pre-v0.1.0)</b> &middot; <a href="https://github.com/QubitMan-hub/Qlen/releases">Releases</a> &middot; <a href="docs/DESIGN.md">Design System</a> &middot; Dropping a &#9733; Star helps a lot!</sub>
</p>

Got tired of screen recorders tanking FPS, chewing through SSD writes, or hiding simple clipping behind Electron bloat, ads, and forced accounts, so I built **Qlen**. It sits quietly in your system tray at **~8.7 MB RAM** until you hit **Alt+F9** to record or **Alt+F10** to save the last 2 minutes straight from RAM in **~41 ms**.

## Measured footprint

| Metric | Measured (Windows 1080p60 live) |
| :--- | :--- |
| **Idle daemon RAM** | **`2.8 MB`** private (`9.9 MB` pre-GPU / `14.8 MB` tray working set), **`0.00%`** CPU |
| **UI window RAM when closed** | **0 MB** (on-demand OS WebView exits completely on close) |
| **Replay buffer SSD writes** | **0 bytes** while buffering (in-RAM keyframe-aligned ring) |
| **Instant Replay clip save** | **~43 ms** (direct fast-start MP4 mux, zero re-encoding) |
| **Active 1080p60 GPU + Audio** | **~2.1 to 2.8% CPU** (in-process WGC + Media Foundation + WASAPI) |
| **Single portable executable** | **`3.24 MB`** `Qlen.exe` (daemon + on-demand UI + CLI, zero FFmpeg required) |

## Download & Install

Zero setup wizards and zero external runtime downloads:

- **Windows 10/11:** Download `Qlen.exe` (~3.2 MB) and run it. No installer required.
- **macOS 13+:** Download `Qlen.dmg` and drag `Qlen.app` into `/Applications`.
- **Linux (Wayland & X11):** Download `Qlen.AppImage`, make it executable, and run it (Flatpak manifest included in `packaging/linux/`).

In-app updates verify `SHA256SUMS.txt` from GitHub Releases and swap atomically without manual restarts.

## What makes it different

- **True zero-copy GPU capture:** Keeps frames on the GPU from capture to hardware encoder (`WGC + NVENC / Quick Sync / AMF` on Windows, `ScreenCaptureKit + VideoToolbox` on macOS, `PipeWire + VA-API` on Linux).
- **In-RAM replay buffer + crash-safe fMP4:** Continuous replay without burning SSD lifespan, plus fragmented MP4 writing with automatic in-place repair if your PC crashes or loses power.
- **Per-app isolated audio + clean mic:** Splits Game/App, Voice chat, Mic, and Music into separate tracks so you can mute copyrighted music or loud teammates *after* recording. Includes optional pure-Rust `nnnoiseless` (RNNoise) mic cleanup.
- **10-second share loop:** Lossless stream-copy trim, 1-click Discord `10 MB` / `50 MB` auto-fit straight to your clipboard (`Ctrl+V`), 9:16 vertical crop, GIF/WebP loops, and YouTube upload with auto chapters from `Alt+M` markers.
- **10-bit HDR capture:** Records native HDR10 masters without washed-out colors, and only tone-maps to SDR when sharing to web/Discord.
- **Zero bloat policy:** No Electron, no background browser, no accounts, no cloud lock-in, no telemetry, no watermarks.

## Hotkeys

| Shortcut | Action |
| :--- | :--- |
| **`Alt+F9`** | Start / Stop recording |
| **`Alt+F10`** | Save instant replay clip from RAM |
| **`Alt+M`** | Drop timeline bookmark (auto-becomes YouTube chapter) |

## Build from source

Requires [Rust stable](https://rustup.rs/) (Windows 10/11, macOS 13+, or Linux).

```bash
git clone https://github.com/QubitMan-hub/Qlen.git
cd Qlen
cargo build --release
```

Run the live hardware probe or selftest:

```bash
cargo run --release --bin Qlen -- probe
cargo run --release --bin Qlen -- selftest
```

<p align="center">
  Like Qlen? Drop a &#9733; Star above, <a href="https://github.com/QubitMan-hub/Qlen/issues">open an issue</a>, or <a href="https://github.com/sponsors/QubitMan-hub"><b>&#9829; Sponsor on GitHub</b></a>
</p>

<p align="center"><sub>GNU General Public License v3.0 (<a href="LICENSE">LICENSE</a>). Built by <a href="https://github.com/QubitMan-hub">QubitMan</a> (creator of <a href="https://github.com/QubitMan-hub/ZergVOD">ZergVOD</a>).</sub></p>
