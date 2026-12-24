<p align="center">
  <img src="assets/brand/banner.svg" alt="Qlen: zero-copy screen and game recorder" width="880">
</p>

<p align="center">
  <a href="https://github.com/QubitMan-hub/Qlen/releases/latest/download/Qlen.exe"><img src="assets/brand/download.svg" alt="Download Qlen for Windows 10/11" height="72"></a><br>
  <sub><b>Latest: <a href="https://github.com/QubitMan-hub/Qlen/releases/latest">v0.2.7</a></b> &middot; Windows 10/11 (x64) &middot; ~3.8 MB single .exe &middot; <a href="https://github.com/QubitMan-hub/Qlen/releases">macOS (.dmg) &amp; Linux (.AppImage) previews</a></sub><br>
  <sub><a href="https://github.com/QubitMan-hub/Qlen/actions/workflows/ci.yml">CI on Windows, macOS and Linux</a> &middot; <a href="LICENSE">GPL-3.0</a> &middot; Dropping a &#9733; Star on the repo helps a ton!</sub>
</p>

Got tired of screen recorders turning my PC into a space heater, chewing through my SSD, or forcing an account login just to save a 30-second clip, so I built **Qlen**. With Instant Replay off it sits in your tray at **0% CPU** and **~3 MB private RAM**. With replay armed it uses about **3% CPU** (4 to 5% while a real game runs), writes nothing to your SSD, and **Alt+F10** pulls the last 2 minutes straight out of RAM.

## Highlights

- **3.8 MB single executable, zero bloat:** Pure Rust. No Electron, no background browser, no forced accounts, no ads, no watermarks, no telemetry. Close the viewer window and UI RAM drops straight back to **0 MB**.
- **True zero-copy GPU capture:** Keeps frames on your GPU from capture straight into hardware encoding (NVENC, Intel Quick Sync, AMD AMF on Windows) at about **3% CPU** for 1080p60 with audio. Even when a game maxes out your GPU, 60 fps recordings come out without gaps.
- **Sharp and true to your screen:** Bitrate follows your resolution, frame rate and codec, spends data on motion instead of still screens, and colors match exact BT.709 or BT.2020 values and are tagged in every file.
- **In-RAM replay buffer + crash-safe recording:** Keeps your rolling replay buffer in RAM (**0 bytes** of SSD wear while gaming) and writes long recordings as fragmented MP4 with automatic in-place repair if your PC crashes or loses power.
- **Clean, separated audio:** Captures system/game audio and mic on synced 48 kHz AAC tracks with Bluetooth A2DP protection, XLR auto-centering, adaptive noise gate, and optional pure-Rust `nnnoiseless` (RNNoise) mic cleanup.
- **Share in seconds:** Instant lossless trim (no re-encode, zero quality loss), 1-click Discord `10 MB` / `50 MB` auto-fit copied straight to your clipboard (`Ctrl+V`; a 15-second 1080p60 clip takes about 5 seconds), 9:16 vertical crop, GIF loops, and YouTube upload with auto `0:00` chapters from **`Alt+M`** bookmarks.
- **10-bit HDR ready:** Captures clean HDR10 or GPU tone-maps to Rec.709 SDR so clips never look washed out.

## Quick setup

1. Grab [Qlen.exe](https://github.com/QubitMan-hub/Qlen/releases/latest/download/Qlen.exe) and double-click it. The first start asks once whether you want Qlen on your Desktop, and offers to install anything your PC is missing *(most PCs miss nothing. If Windows SmartScreen pops up, click **More info > Run anyway**)*.
2. Pick your monitor or window, check your mic in **Settings**, and leave it armed in your tray.
3. Press **`Alt+F9`** to record, **`Alt+F10`** to clip the last 2 minutes from RAM, and **`Alt+M`** to drop a bookmark.

## Measured footprint (Windows 11, 1080p60, 4-core i5-1135G7 laptop)

| Metric | Qlen |
| :--- | :--- |
| **In the tray, replay off** | `0.00%` CPU, `~2 MB` private RAM |
| **Replay armed, on the desktop** | `2 to 3%` CPU with 3 audio tracks, `~1.3%` without audio (HEVC `~3.3%`, 120 fps `~4%`) |
| **Replay armed, in a real game** | `4 to 5%` CPU, measured over a one-hour session |
| **RAM while replay is armed** | `~170 MB` for graphics driver and encoder, plus the clip itself: up to `~300 MB` for 2 minutes of fast motion, far less on a calm screen |
| **UI window when closed** | `0 MB` RAM (on-demand OS WebView exits cleanly) |
| **SSD writes while replay-armed** | `0 bytes` (RAM ring buffer) |
| **Instant Replay save time** | `~30 ms` for 10 seconds, `~0.5 s` for a full 2 minutes of fast gameplay (300 MB) |
| **Discord 10 MB export** | `~5 s` for a 15-second clip |
| **Binary size** | `~3.8 MB` single `Qlen.exe` |

## Platforms

- **Windows 10/11 (x64):** Tested on real hardware. This is the main release. The first start offers to install what is missing: WebView2 on some older PCs, and the Media Feature Pack on Windows N. Both are free and come from Microsoft.
- **Linux (x86_64 and ARM64), preview:** Records X11 and Wayland screens with VA-API or NVENC, in SDR. Tested on Ubuntu 24.04 inside WSL2 with an Intel GPU, not on a native Linux desktop yet.
  - Needs `libwebkit2gtk-4.1`, PipeWire, FFmpeg 5 to 8, and the VA-API or NVIDIA driver of your graphics card. Playing clips in Qlen needs `gstreamer1.0-libav`, copying them needs `xclip` or `wl-clipboard`.
  - Wayland desktops ask once which screen to share. If yours has no global shortcuts, bind `Qlen record` and `Qlen clip` to keys in its keyboard settings.
- **macOS 13+, preview:** Uses ScreenCaptureKit and VideoToolbox. Builds and passes CI, but has not been tested on a real Mac yet.

<details>
<summary><b>Build from source</b> (Rust stable)</summary>

```bash
git clone https://github.com/QubitMan-hub/Qlen.git
cd Qlen
cargo build --release --bin Qlen
```

Run the live hardware probe or core selftest:

```bash
cargo run --release --bin Qlen -- probe
cargo run --release --bin Qlen -- selftest
```

Pull requests are welcome. Please run these first, CI checks the same on Windows, macOS and Linux:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace --all-targets
```

</details>

<p align="center">
  Like Qlen? Drop a &#9733; Star above, <a href="https://github.com/QubitMan-hub/Qlen/issues">open an issue</a>, or <a href="https://github.com/sponsors/QubitMan-hub"><b>&#9829; Sponsor on GitHub</b></a>
</p>

<p align="center"><sub>GNU General Public License v3.0 (<a href="LICENSE">LICENSE</a>). Built by <a href="https://github.com/QubitMan-hub">QubitMan</a> (creator of <a href="https://github.com/QubitMan-hub/ZergVOD">ZergVOD</a>) &middot; <a href="docs/DESIGN.md">Design System</a></sub></p>
