use std::env;
use std::process::ExitCode;
use std::time::Instant;

use bytes::Bytes;
use qulen_capture::default_backend as default_capture_backend;
use qulen_core::{
    inspect_mp4, write_fast_start_mp4, AppConfig, BitstreamFormat, EncodedPacket,
    EncodedPacketRing, MediaKind, VideoTrackConfig,
};
use qulen_encode::default_backend as default_encode_backend;
use tracing::info;
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    let args: Vec<String> = env::args().skip(1).collect();
    let cmd = args.first().map(String::as_str).unwrap_or("status");

    match cmd {
        "status" => cmd_status(),
        "probe" => cmd_probe(),
        "selftest" => cmd_selftest(),
        "--help" | "-h" | "help" => {
            println!("qulen-daemon {}", env!("CARGO_PKG_VERSION"));
            println!("Usage: qulen-daemon <status|probe|selftest>");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown subcommand: {other}");
            eprintln!("Usage: qulen-daemon <status|probe|selftest>");
            ExitCode::FAILURE
        }
    }
}

fn cmd_status() -> ExitCode {
    let cfg = AppConfig::default();
    info!(
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        codec = cfg.video_codec.as_str(),
        instant_replay = cfg.instant_replay_enabled,
        "Qulen daemon ready"
    );
    ExitCode::SUCCESS
}

fn cmd_probe() -> ExitCode {
    let cap = default_capture_backend();
    let enc = default_encode_backend();

    println!("OS: {} ({})", std::env::consts::OS, std::env::consts::ARCH);
    println!("Capture backend: {}", cap.name());

    match cap.enumerate_monitors() {
        Ok(monitors) => {
            println!("Monitors ({}):", monitors.len());
            for m in monitors {
                println!(
                    "  - {} [{}x{} @ {} Hz, primary={}, hdr={}]",
                    m.name, m.width, m.height, m.refresh_hz, m.is_primary, m.is_hdr
                );
            }
        }
        Err(err) => println!("Monitors: unavailable ({err})"),
    }

    match enc.probe_capabilities() {
        Ok(caps) => {
            println!("Encoders ({}):", caps.len());
            for c in caps {
                println!(
                    "  - {:?}: {} (hw={}, zero_copy={}, hdr10={})",
                    c.codec,
                    c.display_name,
                    c.hardware_accelerated,
                    c.zero_copy_gpu,
                    c.supports_hdr10
                );
            }
        }
        Err(err) => println!("Encoders: unavailable ({err})"),
    }

    ExitCode::SUCCESS
}

fn cmd_selftest() -> ExitCode {
    // Platform-agnostic core pipeline verification (ring buffer + fast-start MP4 mux latency).
    let mut ring = EncodedPacketRing::new(120, 160);
    let idr: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01, 0x68,
        0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
    ];
    let p_frame: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];

    // Simulate 10 seconds of 60 fps encoded packets (~600 frames).
    for i in 0..600i64 {
        let is_kf = i % 120 == 0;
        let pts_us = i * 16_667;
        ring.push(EncodedPacket {
            track_id: 0,
            media: MediaKind::Video,
            pts_us,
            dts_us: pts_us,
            duration_us: 16_667,
            is_keyframe: is_kf,
            format: BitstreamFormat::AnnexB,
            data: Bytes::from(if is_kf { idr.clone() } else { p_frame.clone() }),
        });
    }

    let t0 = Instant::now();
    let snap = match ring.snapshot_replay(Some(5)) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("selftest failed on snapshot: {err}");
            return ExitCode::FAILURE;
        }
    };
    let vcfg = VideoTrackConfig::new_h264(1920, 1080, 60, 1);
    let mut out = Vec::new();
    let report = match write_fast_start_mp4(&mut out, &vcfg, &[], &snap.packets) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("selftest failed on mux: {err}");
            return ExitCode::FAILURE;
        }
    };
    let elapsed_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let info = match inspect_mp4(&out) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("selftest failed on inspect: {err}");
            return ExitCode::FAILURE;
        }
    };

    if !info.fast_start || info.first_video_sync_sample != Some(1) {
        eprintln!("selftest invariant violation: {info:?}");
        return ExitCode::FAILURE;
    }

    println!(
        "PASS core selftest: {} samples ({} KFs), {} ms duration, {} bytes muxed in {:.2} ms (fast_start=true, sample1=IDR)",
        report.video_samples, report.video_keyframes, report.duration_ms, report.bytes_written, elapsed_ms
    );
    ExitCode::SUCCESS
}
