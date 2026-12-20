use std::env;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use qlen_core::{repair_fmp4_in_place, AppConfig};
use qlen_daemon::ipc::{default_ipc_discovery_path, DaemonRuntime, IpcServer};
use qlen_daemon::selftest::{run_probe, run_selftest_core, run_selftest_live};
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
        "serve" => cmd_serve(),
        "status" => cmd_status(),
        "probe" => run_probe(),
        "repair" => cmd_repair(&args[1..]),
        "selftest" => {
            if args.iter().any(|a| a == "--live") {
                run_selftest_live(&args[1..])
            } else {
                run_selftest_core()
            }
        }
        "--help" | "-h" | "help" => {
            println!("qlen-daemon {}", env!("CARGO_PKG_VERSION"));
            println!("Usage:");
            println!("  qlen-daemon serve");
            println!("  qlen-daemon status");
            println!("  qlen-daemon probe");
            println!("  qlen-daemon repair <file.mp4>");
            println!("  qlen-daemon selftest [--live] [--secs N] [--codec h264|hevc|av1] [--window HWND] [--out FILE]");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown subcommand: {other}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_serve() -> ExitCode {
    let cfg = AppConfig::default();
    let runtime = Arc::new(DaemonRuntime::new(cfg.clone()));

    // Startup crash recovery: repair any unfinalized fMP4 in output_dir in place (Stage 1 #1).
    if let Some(ref out_dir) = cfg.output_dir {
        let repaired = runtime.repair_unfinalized_in_dir(out_dir);
        if repaired > 0 {
            info!(repaired, "Startup crash-recovery completed");
        }
    }

    let disc_path = default_ipc_discovery_path();
    let server = match IpcServer::bind(disc_path.clone(), Arc::clone(&runtime)) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Failed to start loopback IPC server: {err}");
            return ExitCode::FAILURE;
        }
    };

    info!(
        port = server.endpoint.port,
        discovery = %disc_path.display(),
        "Qlen headless daemon listening on 127.0.0.1"
    );

    if let Err(err) = server.run_until_shutdown() {
        eprintln!("IPC server terminated with error: {err}");
        return ExitCode::FAILURE;
    }

    ExitCode::SUCCESS
}

fn cmd_status() -> ExitCode {
    let cfg = AppConfig::default();
    info!(
        os = std::env::consts::OS,
        arch = std::env::consts::ARCH,
        codec = cfg.video_codec.as_str(),
        instant_replay = cfg.instant_replay_enabled,
        "Qlen daemon ready"
    );
    ExitCode::SUCCESS
}

fn cmd_repair(args: &[String]) -> ExitCode {
    let Some(path_str) = args.first() else {
        eprintln!("Usage: qlen-daemon repair <file.mp4>");
        return ExitCode::FAILURE;
    };
    let path = PathBuf::from(path_str);
    match repair_fmp4_in_place(&path) {
        Ok(rep) => {
            println!(
                "Repaired {}: modified={}, fragments={}, truncated={} bytes, duration={} ms",
                path.display(),
                rep.was_modified,
                rep.valid_fragments,
                rep.truncated_bytes,
                rep.duration_ms
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Repair failed: {err}");
            ExitCode::FAILURE
        }
    }
}
