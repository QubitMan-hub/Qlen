//! Shared native OS WebView window shell (`tao` + `wry`) used by both the unified portable
//! `Qlen` binary (`--ui` / `--settings`).

use std::fs;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::process::ExitCode;
use std::sync::Arc;
use std::time::Duration;

use parking_lot::Mutex;
use qlen_core::{default_local_data_dir, load_or_init_config};
pub use qlen_daemon::http::assemble_embedded_html;
use qlen_daemon::http::LoopbackHttpServer;
use qlen_daemon::ipc::{default_ipc_discovery_path, generate_session_token, DaemonEndpointInfo};
use qlen_daemon::runner::{
    default_data_paths, focus_existing_ui_window, register_ui_window_hwnd, show_in_open_window,
    UiSingleInstanceGuard,
};
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
use tao::window::{Fullscreen, Icon, WindowBuilder};
use wry::{WebContext, WebViewBuilder};

#[cfg(target_os = "windows")]
pub mod setup;

/// Launches the on-demand native OS WebView window and terminates completely on close (`0 MB` UI RAM).
pub fn run_ui_window(initial_view: &str) -> ExitCode {
    let mut ui_guard = UiSingleInstanceGuard::try_acquire();
    if ui_guard.is_none() {
        let _ = focus_existing_ui_window();
        show_in_open_window(initial_view == "settings");
        return ExitCode::SUCCESS;
    }

    let mut standalone_http: Option<LoopbackHttpServer> = None;
    let (http_port, token) = match discover_running_daemon_http() {
        Some(pair) => pair,
        None => {
            let (default_clips, config_path) = default_data_paths();
            let cfg = load_or_init_config(&config_path)
                .map(|o| o.into_config())
                .unwrap_or_default();
            let tok = generate_session_token();
            match LoopbackHttpServer::start(
                tok.clone(),
                default_clips,
                config_path,
                Arc::new(Mutex::new(cfg)),
            ) {
                Ok(srv) => {
                    let port = srv.port;
                    standalone_http = Some(srv);
                    (port, tok)
                }
                Err(err) => {
                    show_fatal_error(
                        "Qlen failed to start",
                        &format!("Could not start local loopback server: {err}"),
                    );
                    return ExitCode::FAILURE;
                }
            }
        }
    };

    let app_url = format!("http://127.0.0.1:{http_port}/?token={token}&view={initial_view}");

    // Carries what the page asks of its window.
    let event_loop = EventLoopBuilder::<String>::with_user_event().build();
    let page = event_loop.create_proxy();
    let mut wb = WindowBuilder::new()
        .with_title("Qlen")
        .with_inner_size(LogicalSize::new(1180.0, 760.0))
        .with_min_inner_size(LogicalSize::new(780.0, 520.0))
        .with_visible(false); // Keep hidden until dark titlebar & #0B0C10 WebView are ready (zero flash).

    if let Some(icon) = build_window_icon() {
        wb = wb.with_window_icon(Some(icon));
    }

    let window = match wb.build(&event_loop) {
        Ok(w) => w,
        Err(err) => {
            show_fatal_error(
                "Qlen failed to open window",
                &format!("Could not create native application window: {err}"),
            );
            return ExitCode::FAILURE;
        }
    };

    apply_dark_titlebar(&window);
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        register_ui_window_hwnd(window.hwnd() as usize);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = register_ui_window_hwnd;
    }

    // Keep WebView2 user-data strictly inside `%LOCALAPPDATA%\Qlen\WebView2` so running portable
    // `Qlen.exe` from Desktop or Program Files never clutters folders or fails with Access Denied.
    let webview_data_dir = default_local_data_dir().join("WebView2");
    let _ = fs::create_dir_all(&webview_data_dir);
    let mut web_context = WebContext::new(Some(webview_data_dir));

    let builder = WebViewBuilder::with_web_context(&mut web_context)
        .with_background_color((11, 12, 16, 255)) // #0B0C10 Obsidian
        .with_devtools(cfg!(debug_assertions))
        .with_drag_drop_handler(|_| true) // Prevent accidental file-drop navigation hijack.
        .with_ipc_handler(move |message| {
            let _ = page.send_event(message.into_body());
        })
        .with_url(&app_url);
    #[cfg(not(target_os = "linux"))]
    let webview_res = builder.build(&window);
    // A plain window handle only works on X11, the GTK container also works on Wayland.
    #[cfg(target_os = "linux")]
    let webview_res = {
        use tao::platform::unix::WindowExtUnix;
        use wry::WebViewBuilderExtUnix;
        match window.default_vbox() {
            Some(container) => builder.build_gtk(container),
            None => builder.build(&window),
        }
    };

    let webview = match webview_res {
        Ok(wv) => wv,
        Err(err) => {
            let help = if cfg!(target_os = "windows") {
                "Qlen needs WebView2 from Microsoft. Open Qlen.exe again to install it."
            } else {
                "Qlen needs WebKit (package libwebkit2gtk-4.1). Install it and start Qlen again."
            };
            show_fatal_error("Qlen cannot open its window", &format!("{err}\n\n{help}"));
            return ExitCode::FAILURE;
        }
    };

    window.set_visible(true);

    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        if let Event::UserEvent(message) = &event {
            if message == "focus" {
                window.set_focus();
            } else if !cfg!(target_os = "macos") {
                // On its own, a WebView only fills its window. macOS does this part itself.
                let on = message == "fullscreen";
                window.set_fullscreen(on.then_some(Fullscreen::Borderless(None)));
            }
        }
        if let Event::WindowEvent {
            event: WindowEvent::Resized(_),
            ..
        } = &event
        {
            // On its own, the page of a minimized window goes on as if it were on screen.
            if cfg!(target_os = "windows") {
                let _ = webview.set_visible(!window.is_minimized());
            }
        }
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
        // The event loop ends the process itself, so nothing after this would run.
        if let Event::LoopDestroyed = event {
            ui_guard.take();
        }
    });
}

/// Discovers a live running Qlen daemon's loopback HTTP server and probes `127.0.0.1:http_port`
/// health with bounded retries (up to ~1.5s) so brief AV/CPU stalls on startup never split-brain
/// the UI into a duplicate standalone engine, while stale crash files still recover cleanly.
pub fn discover_running_daemon_http() -> Option<(u16, String)> {
    let raw = fs::read_to_string(default_ipc_discovery_path()).ok()?;
    let info: DaemonEndpointInfo = serde_json::from_str(&raw).ok()?;
    if info.http_port == 0 || info.token.is_empty() {
        return None;
    }
    let backoffs_ms = [0u64, 150, 350, 500];
    for delay_ms in backoffs_ms {
        if delay_ms > 0 {
            std::thread::sleep(Duration::from_millis(delay_ms));
        }
        if probe_http_health(info.http_port, &info.token) {
            return Some((info.http_port, info.token));
        }
    }
    None
}

fn probe_http_health(port: u16, token: &str) -> bool {
    let addr = SocketAddr::from(([127, 0, 0, 1], port));
    let Ok(mut stream) = TcpStream::connect_timeout(&addr, Duration::from_millis(350)) else {
        return false;
    };
    let _ = stream.set_read_timeout(Some(Duration::from_millis(450)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(350)));
    let req = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    if stream.write_all(req.as_bytes()).is_err() {
        return false;
    }
    let mut buf = [0u8; 32];
    match stream.read(&mut buf) {
        Ok(n) if n > 0 => std::str::from_utf8(&buf[..n])
            .map(|s| s.starts_with("HTTP/1.1 200"))
            .unwrap_or(false),
        _ => false,
    }
}

fn apply_dark_titlebar(window: &tao::window::Window) {
    #[cfg(target_os = "windows")]
    {
        use tao::platform::windows::WindowExtWindows;
        use windows::Win32::Foundation::HWND;
        use windows::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};

        let hwnd = HWND(window.hwnd() as *mut core::ffi::c_void);
        let dark: i32 = 1;
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                std::ptr::from_ref(&dark).cast(),
                std::mem::size_of_val(&dark) as u32,
            );
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = window;
    }
}

fn show_fatal_error(title: &str, message: &str) {
    eprintln!("{title}: {message}");
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::UI::WindowsAndMessaging::{MessageBoxW, MB_ICONERROR, MB_OK};
        let w_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        let w_msg: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe {
            let _ = MessageBoxW(
                None,
                PCWSTR(w_msg.as_ptr()),
                PCWSTR(w_title.as_ptr()),
                MB_OK | MB_ICONERROR,
            );
        }
    }
}

/// Renders a crisp 32x32 RGBA Split Aperture Q window icon with zero external image crates.
fn build_window_icon() -> Option<Icon> {
    const SIZE: usize = 32;
    let mut rgba = vec![0u8; SIZE * SIZE * 4];
    let cx = 15.5f32;
    let cy = 15.5f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let fx = x as f32;
            let fy = y as f32;
            let idx = (y * SIZE + x) * 4;

            // Rounded obsidian squircle background (#0B0C10)
            let bx = (fx - cx).abs() - 10.0;
            let by = (fy - cy).abs() - 10.0;
            let corner_dist = bx.max(0.0).hypot(by.max(0.0));
            if corner_dist > 5.5 {
                continue;
            }
            let mut r = 11u8;
            let mut g = 12u8;
            let mut b = 16u8;
            let a = 255u8;

            // Aperture Q ring (Snow #F4F4F5, radius 6.2..9.6, notched at bottom-right)
            let dx = fx - cx;
            let dy = fy - cy;
            let dist = dx.hypot(dy);
            let in_notch = dx > 2.2 && dy > 2.2 && (dx - dy).abs() < 3.4;
            if (6.1..=9.7).contains(&dist) && !in_notch {
                r = 244;
                g = 244;
                b = 245;
            }

            // Vermilion recording aperture tail (#FF3B30) extending diagonally bottom-right
            let along = (dx + dy) * std::f32::consts::FRAC_1_SQRT_2;
            let perp = (dx - dy).abs() * std::f32::consts::FRAC_1_SQRT_2;
            if (5.5..=14.2).contains(&along) && perp <= 1.9 {
                r = 255;
                g = 59;
                b = 48;
            }

            rgba[idx] = r;
            rgba[idx + 1] = g;
            rgba[idx + 2] = b;
            rgba[idx + 3] = a;
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).ok()
}

pub fn assert_ui_invariants(html: &str) {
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
    fn embedded_ui_bundle_honors_design_tokens_and_zero_ai_slop_rules() {
        let html = assemble_embedded_html("http://127.0.0.1:45678", "tok", "library");
        assert_ui_invariants(&html);
        for forbidden in ['←', '→', '★', '▾', '▸'] {
            assert!(
                !html.contains(forbidden),
                "UI must use authored SVG icons, never Unicode glyph {forbidden}"
            );
        }
        assert!(html.contains("::selection"));
        assert!(html.contains(":focus-visible"));
        assert!(html.contains("prefers-reduced-motion"));
        assert!(html.contains("tabular-nums"));
        assert!(build_window_icon().is_some());
    }
}
