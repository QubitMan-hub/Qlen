# Qlen

A next-generation, cross-platform (**Windows 10/11**, **macOS 13+**, **Linux Wayland & X11**) everyday screen and game recorder built to be **bloat-free, ultra-lightweight, zero-copy fast, minimal, and production-ready from day one**.

Successor to [ZergVOD](https://github.com/QubitMan-hub/ZergVOD) (an Albion Online ZvZ recorder), generalizing and re-architecting the engine to work for **any game, any window, or any monitor** across all three major desktop operating systems, while being **dramatically more efficient** (in-process native zero-copy GPU pipelines, no mandatory FFmpeg subprocess, <1% CPU while recording, <10 MB RAM while idle).

## Non-Negotiable Engineering Targets

| Metric | Target |
|---|---|
| **Idle in tray / menu bar** | **0.00% CPU**, **<10 MB RAM** |
| **Active 1080p60/1440p60 recording** | **<1.5% total CPU** (pure GPU zero-copy), **<40 MB app RAM** (+ bounded in-RAM replay ring) |
| **SSD wear while buffering** | **0 bytes written** (in-RAM circular encoded packet ring) |
| **Instant Replay save latency** | **<100 ms** (direct MP4 mux from encoded RAM ring) |
| **UI / Bloat policy** | **Zero Electron, zero accounts, zero telemetry, zero ads, zero background browser processes** |
| **Cross-platform support** | Windows 10/11 (x64/ARM64), macOS 13+ (Apple Silicon & Intel), Linux (Wayland PipeWire + X11/DRM-KMS) |

## Repository Roadmap & Docs

- [Market & User Pain-Point Research](docs/MARKET_RESEARCH.md): Findings across Reddit (`r/pcmasterrace`, `r/obs`, `r/linux_gaming`, `r/macgaming`, `r/macapps`, `r/opensource`) and Hacker News.
- [Architecture & ZergVOD Battle-Tested Lessons](docs/ARCHITECTURE_AND_LESSONS.md): Cross-platform zero-copy Rust design plus every real-world bug and hardware quirk learned across 41 releases of ZergVOD.
- [Competitive Adoptions & Staged Spec](docs/COMPETITIVE_ADOPTIONS.md): Staged engineering adoptions (crash-safe fMP4 + in-place repair, `.qlen.json` sidecar, hybrid RAM/disk replay ring, isolated capture, scriptable CLI).
- [Design System](docs/DESIGN.md): Minimal UI visual language, typography, color tokens, and icon kit.
- [Session Kickoff Prompt](docs/KICKOFF_PROMPT.md): Master kickoff specification used to bootstrap development.
