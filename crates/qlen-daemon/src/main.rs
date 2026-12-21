use std::env;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;

use parking_lot::Mutex;
use qlen_core::{load_or_init_config, repair_fmp4_in_place, AppConfig};
use qlen_daemon::http::LoopbackHttpServer;
use qlen_daemon::ipc::{
    default_ipc_discovery_path, generate_session_token, DaemonRuntime, IpcServer,
};
use qlen_daemon::selftest::{run_probe, run_selftest_core, run_selftest_live};
use qlen_hotkey::{plan_combat_tolerant_registrations, HotkeyAction, KeyCombo};
use tracing::{info, warn};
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
            println!("  qlen-daemon selftest [--live] [--secs N] [--codec h264|hevc|av1] [--window HWND] [--no-audio] [--out FILE]");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown subcommand: {other}");
            ExitCode::FAILURE
        }
    }
}

fn default_data_paths() -> (PathBuf, PathBuf) {
    let base = env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let clips_dir = base.join("Videos").join("Qlen");
    let config_path = base.join(".config").join("qlen").join("config.json");
    (clips_dir, config_path)
}

fn cmd_serve() -> ExitCode {
    let (default_clips_dir, config_path) = default_data_paths();
    let cfg = load_or_init_config(&config_path)
        .map(|o| o.into_config())
        .unwrap_or_default();
    let clips_dir = cfg.output_dir.clone().unwrap_or(default_clips_dir);
    let runtime = Arc::new(DaemonRuntime::new(cfg.clone()));

    // Startup crash recovery: repair any unfinalized fMP4 in clips_dir in place (Stage 1 #1).
    let repaired = runtime.repair_unfinalized_in_dir(&clips_dir);
    if repaired > 0 {
        info!(repaired, "Startup crash-recovery completed");
    }

    // Build cross-platform combat-modifier-tolerant hotkey registration plan (Lesson #18).
    let mut bindings = Vec::new();
    if let Ok(c) = KeyCombo::parse(&cfg.hotkeys.save_replay) {
        bindings.push((HotkeyAction::SaveReplay, c));
    }
    if let Ok(c) = KeyCombo::parse(&cfg.hotkeys.toggle_record) {
        bindings.push((HotkeyAction::ToggleRecord, c));
    }
    if let Ok(c) = KeyCombo::parse(&cfg.hotkeys.add_bookmark) {
        bindings.push((HotkeyAction::AddBookmark, c));
    }
    let hotkey_plan =
        plan_combat_tolerant_registrations(&bindings, cfg.hotkeys.combat_modifier_tolerance);
    info!(
        registrations = hotkey_plan.len(),
        "Prepared global hotkey plan"
    );

    let shared_token = generate_session_token();
    let shared_cfg = Arc::new(Mutex::new(cfg.clone()));
    let _http_server = match LoopbackHttpServer::start(
        shared_token.clone(),
        clips_dir.clone(),
        config_path,
        shared_cfg,
    ) {
        Ok(h) => h,
        Err(err) => {
            eprintln!("Failed to start loopback HTTP server: {err}");
            return ExitCode::FAILURE;
        }
    };

    let disc_path = default_ipc_discovery_path();
    let server = match IpcServer::bind_with_http(
        disc_path.clone(),
        Arc::clone(&runtime),
        _http_server.port,
        Some(shared_token),
    ) {
        Ok(s) => s,
        Err(err) => {
            eprintln!("Failed to start loopback IPC server: {err}");
            return ExitCode::FAILURE;
        }
    };

    #[cfg(target_os = "windows")]
    let (_tray, _hud, _hotkeys) = {
        use qlen_daemon::hud::{win::FloatingHud, HudMode};
        use qlen_daemon::icons::TrayVisualState;
        use qlen_daemon::ipc::IpcCommand;
        use qlen_daemon::tray::{win::NativeTray, TrayAction};

        let hud = Arc::new(FloatingHud::start());
        if cfg.show_hud_pill && cfg.instant_replay_enabled {
            hud.set_mode(HudMode::Armed);
        }

        let initial_visual = if cfg.instant_replay_enabled {
            TrayVisualState::Armed
        } else {
            TrayVisualState::Idle
        };
        let initial_label = if cfg.instant_replay_enabled {
            format!("Qlen  ·  Replay Armed ({}s)", cfg.replay_duration_secs)
        } else {
            "Qlen  ·  Idle".to_string()
        };

        let rt_tray = Arc::clone(&runtime);
        let hud_tray = Arc::clone(&hud);
        let tray = NativeTray::start(initial_visual, initial_label, move |action| match action {
            TrayAction::SaveReplay => {
                let _ = rt_tray.handle_command(IpcCommand::SaveClip {
                    duration_secs: None,
                    out_path: None,
                });
                hud_tray.set_mode(HudMode::SavedToast {
                    message: "Saved clip".into(),
                });
            }
            TrayAction::ToggleRecord => {
                let resp = rt_tray.handle_command(IpcCommand::RecordStart { out_path: None });
                if resp.ok {
                    hud_tray.set_mode(HudMode::Recording { elapsed_secs: 0 });
                } else {
                    let _ = rt_tray.handle_command(IpcCommand::RecordStop);
                    hud_tray.set_mode(HudMode::Armed);
                }
            }
            TrayAction::DropBookmark => {
                let _ = rt_tray.handle_command(IpcCommand::Mark { label: None });
            }
            TrayAction::OpenLibrary | TrayAction::OpenSettings => {
                spawn_ui_shell_on_demand(matches!(action, TrayAction::OpenSettings));
            }
            TrayAction::Quit => {
                let _ = rt_tray.handle_command(IpcCommand::Shutdown);
            }
        });

        let rt_hk = Arc::clone(&runtime);
        let hud_hk = Arc::clone(&hud);
        let hotkeys =
            qlen_hotkey::win::WinHotkeyService::start(hotkey_plan, move |action| match action {
                HotkeyAction::SaveReplay => {
                    let _ = rt_hk.handle_command(IpcCommand::SaveClip {
                        duration_secs: None,
                        out_path: None,
                    });
                    hud_hk.set_mode(HudMode::SavedToast {
                        message: "Saved clip".into(),
                    });
                }
                HotkeyAction::ToggleRecord => {
                    let resp = rt_hk.handle_command(IpcCommand::RecordStart { out_path: None });
                    if resp.ok {
                        hud_hk.set_mode(HudMode::Recording { elapsed_secs: 0 });
                    } else {
                        let _ = rt_hk.handle_command(IpcCommand::RecordStop);
                        hud_hk.set_mode(HudMode::Armed);
                    }
                }
                HotkeyAction::AddBookmark => {
                    let _ = rt_hk.handle_command(IpcCommand::Mark { label: None });
                }
            })
            .ok();

        (tray, hud, hotkeys)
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

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn spawn_ui_shell_on_demand(open_settings: bool) {
    let Ok(exe) = env::current_exe() else {
        return;
    };
    let bin_name = if cfg!(target_os = "windows") {
        "qlen-ui-shell.exe"
    } else {
        "qlen-ui-shell"
    };
    let ui_exe = exe.with_file_name(bin_name);
    let mut cmd = Command::new(&ui_exe);
    if open_settings {
        cmd.arg("--settings");
    }
    if let Err(err) = cmd.spawn() {
        warn!(path = %ui_exe.display(), error = %err, "Failed to spawn on-demand qlen-ui-shell");
    }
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
