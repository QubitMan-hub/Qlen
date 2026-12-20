use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use qlen_capture::{
    default_backend as default_capture_backend, CaptureError, CaptureSessionConfig, CaptureTarget,
    CapturedFrame,
};
use qlen_core::{
    inspect_mp4, repair_fmp4_in_place, sidecar_path_for_clip, write_fast_start_mp4,
    write_fast_start_mp4_to_path, BitstreamFormat, CaptureModeKind, ClipSidecar, EncodedPacket,
    EncodedPacketRing, Fmp4Writer, HdrMode, MarkerKind, MediaKind, VideoCodec, VideoTrackConfig,
};
use qlen_encode::{default_backend as default_encode_backend, VideoEncoderConfig};

pub fn run_probe() -> ExitCode {
    let cap = default_capture_backend();
    let enc = default_encode_backend();

    println!("OS: {} ({})", std::env::consts::OS, std::env::consts::ARCH);
    println!("Capture backend: {}", cap.name());

    match cap.enumerate_monitors() {
        Ok(monitors) => {
            println!("Monitors ({}):", monitors.len());
            for m in monitors {
                println!(
                    "  - {} ({}) [{}x{} @ {} Hz, primary={}, hdr={}]",
                    m.name, m.id, m.width, m.height, m.refresh_hz, m.is_primary, m.is_hdr
                );
            }
        }
        Err(err) => println!("Monitors: unavailable ({err})"),
    }

    match cap.enumerate_windows() {
        Ok(windows) => {
            println!("Capturable windows ({}):", windows.len());
            for w in windows.iter().take(12) {
                println!(
                    "  - [{}] {} ({}x{}, pid={}, id={})",
                    w.process_name, w.title, w.width, w.height, w.pid, w.id
                );
            }
            if windows.len() > 12 {
                println!("  ... and {} more", windows.len() - 12);
            }
        }
        Err(err) => println!("Windows: unavailable ({err})"),
    }

    match enc.probe_capabilities() {
        Ok(caps) => {
            println!("Hardware Video Encoders ({}):", caps.len());
            for c in caps {
                println!(
                    "  - {:?}: {} (vendor={}, hw={}, zero_copy={}, hdr10={})",
                    c.codec,
                    c.display_name,
                    c.vendor,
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

pub fn run_selftest_core() -> ExitCode {
    let mut ring = EncodedPacketRing::new(120, 160);
    let idr: Vec<u8> = vec![
        0x00, 0x00, 0x00, 0x01, 0x67, 0x64, 0x00, 0x29, 0xAC, 0xD9, 0x00, 0x00, 0x00, 0x01, 0x68,
        0xEE, 0x3C, 0xB0, 0x00, 0x00, 0x00, 0x01, 0x65, 0x88, 0x84, 0x21, 0xA0,
    ];
    let p_frame: Vec<u8> = vec![0x00, 0x00, 0x00, 0x01, 0x41, 0x9A, 0x24, 0x6C];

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

pub fn run_selftest_live(args: &[String]) -> ExitCode {
    let mut duration_secs: u64 = 4;
    let mut codec = VideoCodec::H264;
    let mut out_path = env::temp_dir().join("qlen_m1_live_selftest.mp4");
    let mut window_id: Option<u64> = None;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--secs" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<u64>() {
                    duration_secs = v.clamp(2, 30);
                }
                i += 2;
            }
            "--codec" if i + 1 < args.len() => {
                codec = match args[i + 1].to_ascii_lowercase().as_str() {
                    "hevc" | "h265" => VideoCodec::Hevc,
                    "av1" => VideoCodec::Av1,
                    _ => VideoCodec::H264,
                };
                i += 2;
            }
            "--window" if i + 1 < args.len() => {
                if let Ok(id) = args[i + 1].parse::<u64>() {
                    window_id = Some(id);
                }
                i += 2;
            }
            "--out" if i + 1 < args.len() => {
                out_path = PathBuf::from(&args[i + 1]);
                i += 2;
            }
            _ => i += 1,
        }
    }

    // Measure pure-Rust headless idle RAM before loading D3D11/WGC/Media Foundation driver DLLs.
    let idle_metrics = ProcessMetrics::capture();
    let idle_ram_mb = idle_metrics.working_set_bytes as f64 / (1024.0 * 1024.0);

    let cap_backend = default_capture_backend();
    let enc_backend = default_encode_backend();

    let (target, capture_mode) = match window_id {
        Some(id) => (CaptureTarget::WindowId(id), CaptureModeKind::Window),
        None => (CaptureTarget::PrimaryMonitor, CaptureModeKind::Display),
    };

    let mut stream = match cap_backend.start(CaptureSessionConfig {
        target,
        fps: 60,
        capture_cursor: true,
        draw_border: false,
    }) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (capture start): {err}");
            return ExitCode::FAILURE;
        }
    };

    let (width, height) = stream.dimensions();
    let mut encoder = match enc_backend.create_encoder(VideoEncoderConfig {
        width,
        height,
        fps_num: 60,
        fps_den: 1,
        codec,
        bitrate_bps: 16_000_000,
        keyframe_interval_secs: 2,
        hdr_mode: HdrMode::ToneMapSdr,
    }) {
        Ok(e) => e,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (encoder init): {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut latest_frame: CapturedFrame = match stream.next_frame(2000) {
        Ok(f) => f,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (first frame): {err}");
            return ExitCode::FAILURE;
        }
    };

    // Warm up 1 frame so one-time GPU driver/MFT DLL initialization is excluded from steady-state CPU.
    latest_frame.pts_us = 0;
    let warmup_pkts = match encoder.encode(&latest_frame, true) {
        Ok(pkts) => pkts,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (warmup frame): {err}");
            return ExitCode::FAILURE;
        }
    };

    let mut ring = EncodedPacketRing::new(120, 160);
    for p in warmup_pkts {
        ring.push(p);
    }

    let metrics_start = ProcessMetrics::capture();
    let bench_start = Instant::now();
    let frame_period = Duration::from_nanos(16_666_667);
    let total_frames = duration_secs * 60;
    let mut new_wgc_frames = 1u64;

    for frame_idx in 1..total_frames {
        let target_time = bench_start + frame_period.saturating_mul(frame_idx as u32);
        let now = Instant::now();
        if target_time > now {
            let wait_ms = target_time.saturating_duration_since(now).as_millis() as u32;
            match stream.next_frame(wait_ms.max(1)) {
                Ok(f) => {
                    latest_frame = f;
                    new_wgc_frames += 1;
                }
                Err(CaptureError::Timeout) => {}
                Err(err) => {
                    eprintln!("LIVE SELFTEST FAILED (capture frame): {err}");
                    return ExitCode::FAILURE;
                }
            }
        } else if let Ok(f) = stream.next_frame(0) {
            latest_frame = f;
            new_wgc_frames += 1;
        }

        latest_frame.pts_us = (frame_idx as i64) * 16_667;
        let force_kf = frame_idx % 120 == 0;
        match encoder.encode(&latest_frame, force_kf) {
            Ok(pkts) => {
                for p in pkts {
                    ring.push(p);
                }
            }
            Err(err) => {
                eprintln!("LIVE SELFTEST FAILED (encode frame {frame_idx}): {err}");
                return ExitCode::FAILURE;
            }
        }
    }

    match encoder.flush() {
        Ok(tail) => {
            for p in tail {
                ring.push(p);
            }
        }
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (encoder flush): {err}");
            return ExitCode::FAILURE;
        }
    }

    let bench_elapsed = bench_start.elapsed();
    let metrics_end = ProcessMetrics::capture();
    let ring_stats = ring.stats();
    stream.stop();

    // 1. Measure Instant Replay save latency (<100 ms target) from RAM ring to Fast-Start MP4.
    let save_start = Instant::now();
    let snap = match ring.snapshot_replay(None) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (ring snapshot): {err}");
            return ExitCode::FAILURE;
        }
    };
    let track_cfg = encoder.track_config();
    let mux_report = match write_fast_start_mp4_to_path(&out_path, &track_cfg, &[], &snap.packets) {
        Ok(r) => r,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (MP4 mux): {err}");
            return ExitCode::FAILURE;
        }
    };
    let save_ms = save_start.elapsed().as_secs_f64() * 1000.0;

    // 2. Write versioned `.qlen.json` sidecar with a sample Alt+M marker (Stage 1 #2).
    let sidecar_path = sidecar_path_for_clip(&out_path);
    let now_unix_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let mut sidecar = ClipSidecar::new(
        out_path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("clip.mp4"),
        now_unix_ms,
        mux_report.duration_ms,
        track_cfg.width,
        track_cfg.height,
        60,
        1,
        codec,
        capture_mode,
        None,
    );
    sidecar.add_marker(
        mux_report.duration_ms / 2,
        MarkerKind::Manual,
        Some("Live selftest marker".into()),
    );
    if let Err(err) = sidecar.save_atomic(&sidecar_path) {
        eprintln!("LIVE SELFTEST FAILED (sidecar write): {err}");
        return ExitCode::FAILURE;
    }

    // 3. Also verify real encoded packets through crash-safe fMP4 + in-place repair (Stage 1 #1).
    let fmp4_path = env::temp_dir().join("qlen_m1_live_fmp4.mp4");
    let fmp4_ok = (|| -> Result<u64, String> {
        let mut fw =
            Fmp4Writer::create(&fmp4_path, track_cfg.clone()).map_err(|e| e.to_string())?;
        for pkt in &snap.packets {
            fw.push_packet(pkt.clone()).map_err(|e| e.to_string())?;
        }
        fw.flush_pending_gop().map_err(|e| e.to_string())?;
        drop(fw); // Simulate unfinalized crash exit!
        let rep = repair_fmp4_in_place(&fmp4_path).map_err(|e| e.to_string())?;
        Ok(rep.duration_ms)
    })();
    let fmp4_dur_ms = match fmp4_ok {
        Ok(d) => d,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (fMP4 crash-repair check): {err}");
            return ExitCode::FAILURE;
        }
    };

    let mp4_bytes = match std::fs::read(&out_path) {
        Ok(b) => b,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (read output): {err}");
            return ExitCode::FAILURE;
        }
    };
    let info = match inspect_mp4(&mp4_bytes) {
        Ok(i) => i,
        Err(err) => {
            eprintln!("LIVE SELFTEST FAILED (inspect_mp4): {err}");
            return ExitCode::FAILURE;
        }
    };

    let cpu_pct = metrics_end.cpu_percent_since(&metrics_start, bench_elapsed);
    let total_ram_mb = metrics_end.working_set_bytes as f64 / (1024.0 * 1024.0);
    let private_ram_mb = metrics_end.private_bytes as f64 / (1024.0 * 1024.0);
    let idle_private_mb = idle_metrics.private_bytes as f64 / (1024.0 * 1024.0);
    let ring_ram_mb = ring_stats.byte_len as f64 / (1024.0 * 1024.0);
    let disk_written_during_buffer = metrics_end
        .io_write_bytes
        .saturating_sub(metrics_start.io_write_bytes);

    println!("=== Qlen M1 Live Zero-Copy GPU Benchmark ===");
    println!(
        "Idle Process RAM : {:.2} MB working set / {:.2} MB private (before GPU init; target <10 MB)",
        idle_ram_mb, idle_private_mb
    );
    println!(
        "Encoder          : {} ({})",
        encoder.capability().display_name,
        encoder.capability().vendor
    );
    println!(
        "Resolution / FPS : {}x{} @ 60 fps ({} encoded samples, {} compositor presents)",
        width, height, mux_report.video_samples, new_wgc_frames
    );
    println!(
        "Keyframes        : {} (sample 1 IDR = {})",
        mux_report.video_keyframes,
        info.first_video_sync_sample == Some(1)
    );
    println!(
        "Fast-Start MP4   : {} (duration = {} ms, size = {:.2} MB)",
        info.fast_start,
        mux_report.duration_ms,
        mux_report.bytes_written as f64 / (1024.0 * 1024.0)
    );
    println!(
        "fMP4 CrashRepair : PASS (repaired in place, duration = {} ms)",
        fmp4_dur_ms
    );
    println!("Sidecar (.json)  : {}", sidecar_path.display());
    println!("Replay Save Time : {:.2} ms (target <100 ms)", save_ms);
    println!(
        "Process CPU      : {:.2}% total system CPU (target <1.5%)",
        cpu_pct
    );
    println!(
        "Process RAM      : {:.2} MB working set / {:.2} MB private ({:.2} MB RAM ring)",
        total_ram_mb, private_ram_mb, ring_ram_mb
    );
    println!(
        "Buffer Disk I/O  : {} bytes written while buffering (target 0 bytes)",
        disk_written_during_buffer
    );
    println!("Output Path      : {}", out_path.display());

    if !info.fast_start || info.first_video_sync_sample != Some(1) || mux_report.video_samples < 30
    {
        eprintln!("LIVE SELFTEST INVARIANT FAILED");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

#[derive(Debug, Clone, Copy, Default)]
struct ProcessMetrics {
    cpu_time_us: u64,
    working_set_bytes: u64,
    private_bytes: u64,
    io_write_bytes: u64,
    logical_cores: u64,
}

impl ProcessMetrics {
    fn capture() -> Self {
        let logical_cores = std::thread::available_parallelism()
            .map(|n| n.get() as u64)
            .unwrap_or(1);

        #[cfg(target_os = "windows")]
        {
            use std::mem::size_of;
            use windows::Win32::Foundation::FILETIME;
            use windows::Win32::System::ProcessStatus::{
                K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS, PROCESS_MEMORY_COUNTERS_EX,
            };
            use windows::Win32::System::Threading::{
                GetCurrentProcess, GetProcessIoCounters, GetProcessTimes, IO_COUNTERS,
            };

            let proc = unsafe { GetCurrentProcess() };
            let mut creation = FILETIME::default();
            let mut exit = FILETIME::default();
            let mut kernel = FILETIME::default();
            let mut user = FILETIME::default();
            let cpu_time_us = if unsafe {
                GetProcessTimes(proc, &mut creation, &mut exit, &mut kernel, &mut user).is_ok()
            } {
                let k = (u64::from(kernel.dwHighDateTime) << 32) | u64::from(kernel.dwLowDateTime);
                let u = (u64::from(user.dwHighDateTime) << 32) | u64::from(user.dwLowDateTime);
                (k + u) / 10
            } else {
                0
            };

            let mut pmc = PROCESS_MEMORY_COUNTERS_EX {
                cb: size_of::<PROCESS_MEMORY_COUNTERS_EX>() as u32,
                ..Default::default()
            };
            let (working_set_bytes, private_bytes) = if unsafe {
                K32GetProcessMemoryInfo(
                    proc,
                    (&mut pmc as *mut PROCESS_MEMORY_COUNTERS_EX).cast::<PROCESS_MEMORY_COUNTERS>(),
                    pmc.cb,
                )
                .as_bool()
            } {
                (pmc.WorkingSetSize as u64, pmc.PrivateUsage as u64)
            } else {
                (0, 0)
            };

            let mut io = IO_COUNTERS::default();
            let io_write_bytes = if unsafe { GetProcessIoCounters(proc, &mut io).is_ok() } {
                io.WriteTransferCount
            } else {
                0
            };

            Self {
                cpu_time_us,
                working_set_bytes,
                private_bytes,
                io_write_bytes,
                logical_cores,
            }
        }

        #[cfg(not(target_os = "windows"))]
        {
            Self {
                logical_cores,
                ..Self::default()
            }
        }
    }

    fn cpu_percent_since(&self, earlier: &Self, wall: Duration) -> f64 {
        let wall_us = wall.as_micros() as f64;
        if wall_us <= 0.0 || self.logical_cores == 0 {
            return 0.0;
        }
        let delta_cpu_us = self.cpu_time_us.saturating_sub(earlier.cpu_time_us) as f64;
        (delta_cpu_us / (wall_us * self.logical_cores as f64)) * 100.0
    }
}
