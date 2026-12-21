use std::env;
use std::process::ExitCode;

use qlen_daemon::runner::{
    cmd_repair, run_daemon_serve, run_daemon_status_summary, UiLaunchStrategy,
};
use qlen_daemon::selftest::{run_probe, run_selftest_core, run_selftest_live};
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
        "serve" => run_daemon_serve(UiLaunchStrategy::SiblingShellBinary, false),
        "status" => run_daemon_status_summary(),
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
            println!("  qlen-daemon selftest [--live] [--secs N] [--codec h264|hevc|av1] [--window HWND] [--no-audio] [--out FILE]");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown subcommand: {other}");
            ExitCode::FAILURE
        }
    }
}
