#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Unified single-download `Qlen` portable binary:
//!
//! - Default (no args): starts the headless tray daemon (`0.000%` idle CPU, `<10 MB` private RAM,
//!   zero WebView2 initialization inside the daemon process) and opens the clean UI window so
//!   double-clicking `Qlen.exe` gives immediate visual confirmation. If Qlen is already running,
//!   focuses/opens the UI window without spawning a duplicate daemon.
//! - `--background` / `serve`: starts the tray daemon quietly without opening a window (used by
//!   Windows Launch-at-Startup).
//! - `--ui` / `--settings`: opens the on-demand native OS WebView (`tao` + `wry`) connected to
//!   the daemon's authenticated `127.0.0.1` loopback HTTP server and terminates completely on
//!   window close (`0 MB` UI RAM when closed).
//! - Any CLI subcommand (`probe`, `status`, `record`, `clip`, `mark`, `export`, `repair`,
//!   `selftest`, `update`, `shutdown`, `--smoke`, `--version`, `help`): runs directly with parent
//!   console attachment on Windows.

use std::env;
use std::process::ExitCode;

use qlen_core::cleanup_stale_old_binary;
use qlen_daemon::runner::{run_cli_command, run_daemon_serve, wait_for_pid_exit, UiLaunchStrategy};
use qlen_ui_shell::{assemble_embedded_html, assert_ui_invariants, run_ui_window};
use tracing_subscriber::EnvFilter;

fn main() -> ExitCode {
    let mut args: Vec<String> = env::args().skip(1).collect();

    // Handle `--wait-pid <old_pid>` passed by atomic self-update before cleaning `.old` or binding hotkeys.
    if let Some(pos) = args.iter().position(|a| a == "--wait-pid") {
        if let Some(pid_str) = args.get(pos + 1) {
            if let Ok(old_pid) = pid_str.parse::<u32>() {
                wait_for_pid_exit(old_pid);
            }
            args.drain(pos..=pos + 1);
        } else {
            args.remove(pos);
        }
    }

    if let Ok(exe) = env::current_exe() {
        cleanup_stale_old_binary(&exe);
    }

    let first = args.first().map(String::as_str);

    match first {
        // Default interactive launch: start single-instance daemon + open clean UI window immediately.
        None => {
            init_logging();
            run_daemon_serve(UiLaunchStrategy::SelfExeFlag, true)
        }
        // Background tray launch (Windows autostart / explicit headless daemon): zero window spawned.
        Some("--background") | Some("serve") => {
            init_logging();
            run_daemon_serve(UiLaunchStrategy::SelfExeFlag, false)
        }
        // On-demand native OS WebView window (spawned by tray menu, exits to 0 MB on close).
        Some("--ui") => run_ui_window("library"),
        Some("--settings") => run_ui_window("settings"),
        // Headless CI smoke verification for the embedded UI bundle.
        Some("--smoke") => {
            attach_parent_console();
            let html = assemble_embedded_html("http://127.0.0.1:0", "smoke", "library");
            assert_ui_invariants(&html);
            println!(
                "PASS Qlen unified bundle smoke ({} bytes self-contained, zero CDN, tokens.css wired)",
                html.len()
            );
            ExitCode::SUCCESS
        }
        // First-class CLI subcommands (`probe`, `status`, `record`, `clip`, `mark`, `export`,
        // `repair`, `update`, `selftest`, `shutdown`, `--version`, `help`).
        Some(_) => {
            attach_parent_console();
            init_logging();
            run_cli_command(&args)
        }
    }
}

fn init_logging() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .try_init();
}

/// On Windows release builds (`windows_subsystem = "windows"`), attaches to the parent terminal
/// console when invoked with CLI arguments so stdout/stderr print cleanly in PowerShell/CMD
/// while double-clicking `Qlen.exe` produces zero black console flash.
fn attach_parent_console() {
    #[cfg(all(target_os = "windows", not(debug_assertions)))]
    {
        #[link(name = "kernel32")]
        extern "system" {
            fn AttachConsole(dw_process_id: u32) -> i32;
        }
        const ATTACH_PARENT_PROCESS: u32 = 0xFFFF_FFFF;
        unsafe {
            let _ = AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unified_binary_embeds_design_tokens_and_updater_controls() {
        let html = assemble_embedded_html("http://127.0.0.1:45678", "tok", "settings");
        assert_ui_invariants(&html);
        assert!(html.contains("check-update-btn"));
        assert!(html.contains("apply-update-btn"));
        assert!(html.contains("/api/update/check"));
        assert!(html.contains("/api/update/apply"));
    }
}
