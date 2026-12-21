#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Unified single-download `Qlen` portable binary:
//!
//! - Default (no args or `serve`): runs the ultra-lightweight headless tray daemon (`0.00%` CPU,
//!   `<10 MB` idle private RAM) without ever initializing WebView2/WebKit in the daemon process.
//! - `--ui` / `--settings`: spawns the on-demand native OS WebView (`tao` + `wry`) connected to
//!   the daemon's authenticated `127.0.0.1` loopback HTTP server and terminates completely on
//!   window close (`0 MB` UI RAM when closed).
//! - Any CLI subcommand (`probe`, `status`, `record`, `clip`, `mark`, `export`, `repair`,
//!   `selftest`, `update`, `shutdown`, `--smoke`, `--version`, `help`): runs directly with parent
//!   console attachment on Windows.

use std::env;
use std::fs;
use std::process::ExitCode;
use std::sync::Arc;

use parking_lot::Mutex;
use qlen_core::{cleanup_stale_old_binary, load_or_init_config};
use qlen_daemon::http::LoopbackHttpServer;
use qlen_daemon::ipc::{default_ipc_discovery_path, generate_session_token, DaemonEndpointInfo};
use qlen_daemon::runner::{
    default_data_paths, run_cli_command, run_daemon_serve, UiLaunchStrategy,
};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::WindowBuilder;
use tracing_subscriber::EnvFilter;
use wry::WebViewBuilder;

const INDEX_HTML: &str = include_str!("../../../ui/index.html");
const TOKENS_CSS: &str = include_str!("../../../ui/tokens.css");
const APP_CSS: &str = include_str!("../../../ui/app.css");
const APP_JS: &str = include_str!("../../../ui/app.js");

fn main() -> ExitCode {
    if let Ok(exe) = env::current_exe() {
        cleanup_stale_old_binary(&exe);
    }

    let args: Vec<String> = env::args().skip(1).collect();
    let first = args.first().map(String::as_str);

    match first {
        // Default double-click / tray daemon mode: NEVER initializes WebView2/WebKit!
        None | Some("serve") => {
            init_logging();
            run_daemon_serve(UiLaunchStrategy::SelfExeFlag)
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

/// Builds the self-contained zero-CDN HTML document with `ui/tokens.css` and `127.0.0.1` auth bootstrap.
pub fn assemble_embedded_html(base_url: &str, token: &str, initial_view: &str) -> String {
    let bootstrap = format!(
        "window.__QLEN_API__ = {};",
        serde_json::json!({
            "baseUrl": base_url,
            "token": token,
            "initialView": initial_view,
        })
    );
    INDEX_HTML
        .replace("/*__QLEN_TOKENS_CSS__*/", TOKENS_CSS)
        .replace("/*__QLEN_APP_CSS__*/", APP_CSS)
        .replace("/*__QLEN_BOOTSTRAP_JS__*/", &bootstrap)
        .replace("/*__QLEN_APP_JS__*/", APP_JS)
}

fn run_ui_window(initial_view: &str) -> ExitCode {
    let mut standalone_http: Option<LoopbackHttpServer> = None;
    let (http_port, token) = match discover_running_daemon_http() {
        Some(pair) => pair,
        None => {
            let (default_clips, config_path) = default_data_paths();
            let cfg = load_or_init_config(&config_path)
                .map(|o| o.into_config())
                .unwrap_or_default();
            let clips_dir = cfg.output_dir.clone().unwrap_or(default_clips);
            let tok = generate_session_token();
            match LoopbackHttpServer::start(
                tok.clone(),
                clips_dir,
                config_path,
                Arc::new(Mutex::new(cfg)),
            ) {
                Ok(srv) => {
                    let port = srv.port;
                    standalone_http = Some(srv);
                    (port, tok)
                }
                Err(err) => {
                    eprintln!("Failed to start standalone loopback HTTP server: {err}");
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    let base_url = format!("http://127.0.0.1:{http_port}");
    let html = assemble_embedded_html(&base_url, &token, initial_view);

    let event_loop = EventLoop::new();
    let window = match WindowBuilder::new()
        .with_title("Qlen")
        .with_inner_size(LogicalSize::new(1180.0, 760.0))
        .with_min_inner_size(LogicalSize::new(780.0, 520.0))
        .build(&event_loop)
    {
        Ok(w) => w,
        Err(err) => {
            eprintln!("Failed to create native window: {err}");
            return ExitCode::FAILURE;
        }
    };

    let webview_res = WebViewBuilder::new()
        .with_background_color((11, 12, 16, 255)) // #0B0C10 Obsidian — zero white flash on open!
        .with_html(html)
        .build(&window);

    let _webview = match webview_res {
        Ok(wv) => wv,
        Err(err) => {
            eprintln!("Failed to initialize OS WebView: {err}");
            return ExitCode::FAILURE;
        }
    };

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            if let Some(mut srv) = standalone_http.take() {
                srv.stop();
            }
            // Terminate UI process completely on close -> 0 MB UI RAM when closed!
            *control_flow = ControlFlow::Exit;
        }
    });
}

fn discover_running_daemon_http() -> Option<(u16, String)> {
    let raw = fs::read_to_string(default_ipc_discovery_path()).ok()?;
    let info: DaemonEndpointInfo = serde_json::from_str(&raw).ok()?;
    if info.http_port > 0 && !info.token.is_empty() {
        Some((info.http_port, info.token))
    } else {
        None
    }
}

fn assert_ui_invariants(html: &str) {
    assert!(html.contains("--qlen-bg-canvas: #0B0C10"));
    assert!(html.contains("--qlen-accent: #FF3B30"));
    assert!(
        !html.contains("https://") && !html.contains("http://cdn"),
        "UI shell must be 100% self-contained with zero external CDN scripts"
    );
    assert!(
        !html.contains('\u{2014}'),
        "UI copy must contain zero em-dashes"
    );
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
