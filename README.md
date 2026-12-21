# Qlen

A lightweight, cross-platform screen and game recorder built in Rust for **Windows 10/11**, **macOS 13+**, and **Linux (Wayland & X11)**.

Qlen uses native OS zero-copy GPU capture and hardware encoding in-process, with an in-RAM replay buffer so it stays out of your way while you play or work.

## Core Goals

| Metric | Target |
| :--- | :--- |
| **Idle in tray / menu bar** | `0%` CPU, `< 10 MB` RAM |
| **Active 1080p60 / 1440p60 recording** | `< 1.5%` CPU (GPU zero-copy) |
| **SSD wear while replay-buffering** | `0 bytes` written (in-RAM ring buffer) |
| **Instant Replay save latency** | `< 100 ms` (direct MP4 mux from RAM) |
| **Bloat policy** | Zero Electron, zero accounts, zero telemetry, zero ads, zero watermarks |
| **Platforms** | Windows 10/11 (x64/ARM64), macOS 13+ (Apple Silicon & Intel), Linux (PipeWire + X11) |

## Status

Qlen is currently in active early development (pre-`v0.1.0`).

- [Design System](docs/DESIGN.md): Visual language, color tokens, typography, and icon kit.

## License

Copyright (C) 2026 QubitMan-hub.

Qlen is licensed under the **GNU General Public License v3.0 (`GPL-3.0-only`)**. See [LICENSE](LICENSE) for full terms. You are free to study and build the source for personal use; any distributed modified version or derivative work must also be licensed under GPL-3.0 with full source code disclosure. Closed-source forks or proprietary redistribution are not permitted.
