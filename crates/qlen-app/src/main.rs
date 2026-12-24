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
use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use qlen_core::cleanup_stale_old_binary;
use qlen_daemon::runner::{run_cli_command, run_daemon_serve, wait_for_pid_exit};
use qlen_ui_shell::{assemble_embedded_html, assert_ui_invariants, run_ui_window};
use tracing_subscriber::filter::LevelFilter;

fn main() -> ExitCode {
    enable_per_monitor_v2_dpi();
    let mut args: Vec<String> = env::args().skip(1).collect();

    // Handle `--wait-pid <old_pid>` passed by atomic self-update before cleaning `.old` or binding hotkeys.
    let after_update = args.iter().any(|a| a == "--wait-pid");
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
            #[cfg(target_os = "windows")]
            if !after_update && !qlen_ui_shell::setup::run() {
                return ExitCode::SUCCESS;
            }
            #[cfg(not(target_os = "windows"))]
            let _ = after_update;
            run_daemon_serve(true)
        }
        // Background tray launch (Windows autostart / explicit headless daemon): zero window spawned.
        Some("--background") | Some("serve") => {
            init_logging();
            run_daemon_serve(false)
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

struct TeeLogWriter {
    file: Option<Arc<Mutex<File>>>,
}

impl Write for TeeLogWriter {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let _ = io::stderr().write_all(buf);
        if let Some(f) = &self.file {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.write_all(buf);
            }
        }
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        let _ = io::stderr().flush();
        if let Some(f) = &self.file {
            if let Ok(mut guard) = f.lock() {
                let _ = guard.flush();
            }
        }
        Ok(())
    }
}

fn open_rotating_log_file() -> Option<Arc<Mutex<File>>> {
    let log_dir: PathBuf = {
        #[cfg(target_os = "windows")]
        {
            env::var_os("LOCALAPPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir)
                .join("Qlen")
        }
        #[cfg(target_os = "macos")]
        {
            env::var_os("HOME")
                .map(PathBuf::from)
                .unwrap_or_else(env::temp_dir)
                .join("Library")
                .join("Logs")
                .join("Qlen")
        }
        #[cfg(all(unix, not(target_os = "macos")))]
        {
            env::var_os("XDG_STATE_HOME")
                .map(PathBuf::from)
                .or_else(|| {
                    env::var_os("HOME").map(|h| PathBuf::from(h).join(".local").join("state"))
                })
                .unwrap_or_else(env::temp_dir)
                .join("qlen")
        }
    };
    fs::create_dir_all(&log_dir).ok()?;
    let log_path = log_dir.join("qlen.log");
    const MAX_LOG_BYTES: u64 = 2 * 1024 * 1024;
    if let Ok(meta) = fs::metadata(&log_path) {
        if meta.len() > MAX_LOG_BYTES {
            let rotated = log_dir.join("qlen.log.1");
            let _ = fs::remove_file(&rotated);
            let _ = fs::rename(&log_path, &rotated);
        }
    }
    let file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&log_path)
        .ok()?;
    Some(Arc::new(Mutex::new(file)))
}

fn init_logging() {
    // RUST_LOG=debug shows more.
    let level = env::var("RUST_LOG").ok().and_then(|v| v.parse().ok());
    let log_file = open_rotating_log_file();
    let _ = tracing_subscriber::fmt()
        .with_max_level(level.unwrap_or(LevelFilter::INFO))
        .with_target(false)
        .with_ansi(false)
        .compact()
        .with_writer(move || TeeLogWriter {
            file: log_file.clone(),
        })
        .try_init();
}

/// Ensures the daemon and CLI process run PerMonitorV2 DPI-aware on Windows 10/11
/// so multi-monitor 125-200% scaling never virtualizes monitor bounds or HUD placement.
fn enable_per_monitor_v2_dpi() {
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
            fn GetProcAddress(h_module: *mut c_void, lp_proc_name: *const u8) -> *mut c_void;
        }
        unsafe {
            let user32: Vec<u16> = "user32.dll\0".encode_utf16().collect();
            let hmod = GetModuleHandleW(user32.as_ptr());
            if !hmod.is_null() {
                let proc_ptr =
                    GetProcAddress(hmod, c"SetProcessDpiAwarenessContext".as_ptr().cast());
                if !proc_ptr.is_null() {
                    type SetDpiFn = unsafe extern "system" fn(*mut c_void) -> i32;
                    let func: SetDpiFn = std::mem::transmute(proc_ptr);
                    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 = (DPI_AWARENESS_CONTEXT)-4
                    let _ = func((-4isize) as *mut c_void);
                }
            }
        }
    }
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
