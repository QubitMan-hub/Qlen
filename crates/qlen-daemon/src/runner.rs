use std::env;
use std::path::PathBuf;
use std::process::{Command, ExitCode};
use std::sync::Arc;

use parking_lot::Mutex;
use qlen_core::{
    check_github_release, cleanup_stale_old_binary, download_verify_and_apply_update,
    load_or_init_config, repair_fmp4_in_place, AppConfig, DEFAULT_GITHUB_REPO,
};
use qlen_export::{plan_export, ExportPlan, ExportPreset};
use qlen_hotkey::{plan_combat_tolerant_registrations, HotkeyAction, KeyCombo};
use tracing::{info, warn};

use crate::http::LoopbackHttpServer;
use crate::ipc::{
    default_ipc_discovery_path, generate_session_token, send_ipc_command, DaemonRuntime,
    IpcCommand, IpcServer,
};
use crate::selftest::{run_probe, run_selftest_core, run_selftest_live};

/// How the tray daemon launches the on-demand OS WebView UI window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiLaunchStrategy {
    /// Unified single-binary mode: spawns `std::env::current_exe()` with `--ui` or `--settings`.
    SelfExeFlag,
    /// Multi-binary developer mode: spawns sibling `qlen-ui-shell`.
    SiblingShellBinary,
}

pub fn default_data_paths() -> (PathBuf, PathBuf) {
    let base = env::var_os("USERPROFILE")
        .or_else(|| env::var_os("HOME"))
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir);
    let clips_dir = base.join("Videos").join("Qlen");
    let config_path = base.join(".config").join("qlen").join("config.json");
    (clips_dir, config_path)
}

/// Starts the headless native tray daemon (`0.00%` idle CPU, `<10 MB` private RAM, zero WebView
/// initialization inside the daemon process).
pub fn run_daemon_serve(ui_strategy: UiLaunchStrategy) -> ExitCode {
    if let Ok(exe) = env::current_exe() {
        cleanup_stale_old_binary(&exe);
    }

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
        use crate::hud::{win::FloatingHud, HudMode};
        use crate::icons::TrayVisualState;
        use crate::tray::{win::NativeTray, TrayAction};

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
                spawn_ui_on_demand(ui_strategy, matches!(action, TrayAction::OpenSettings));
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

    #[cfg(not(target_os = "windows"))]
    let _ = ui_strategy;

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
pub fn spawn_ui_on_demand(strategy: UiLaunchStrategy, open_settings: bool) {
    let Ok(exe) = env::current_exe() else {
        return;
    };

    let (target_exe, flag) = match strategy {
        UiLaunchStrategy::SelfExeFlag => (exe, if open_settings { "--settings" } else { "--ui" }),
        UiLaunchStrategy::SiblingShellBinary => {
            let bin_name = if cfg!(target_os = "windows") {
                "qlen-ui-shell.exe"
            } else {
                "qlen-ui-shell"
            };
            (
                exe.with_file_name(bin_name),
                if open_settings { "--settings" } else { "" },
            )
        }
    };

    let mut cmd = Command::new(&target_exe);
    if !flag.is_empty() {
        cmd.arg(flag);
    }
    if let Err(err) = cmd.spawn() {
        warn!(path = %target_exe.display(), error = %err, "Failed to spawn on-demand Qlen UI");
    }
}

pub fn run_daemon_status_summary() -> ExitCode {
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

/// Executes first-class Qlen CLI subcommands (`probe`, `status`, `record`, `clip`, `mark`,
/// `export`, `repair`, `selftest`, `update`, `shutdown`, `--version`, `help`).
pub fn run_cli_command(args: &[String]) -> ExitCode {
    let cmd = args.first().map(String::as_str).unwrap_or("help");

    match cmd {
        "probe" => run_probe(),
        "status" => run_ipc(IpcCommand::Status),
        "record" => {
            let sub = args.get(1).map(String::as_str).unwrap_or("start");
            match sub {
                "start" => {
                    let out_path = args.get(2).map(PathBuf::from);
                    run_ipc(IpcCommand::RecordStart { out_path })
                }
                "stop" => run_ipc(IpcCommand::RecordStop),
                other => {
                    eprintln!("Unknown record action: {other} (expected start|stop)");
                    ExitCode::FAILURE
                }
            }
        }
        "clip" => {
            let mut duration_secs = None;
            let mut out_path = None;
            let mut i = 1;
            while i < args.len() {
                match args[i].as_str() {
                    "--secs" if i + 1 < args.len() => {
                        duration_secs = args[i + 1].parse::<u32>().ok();
                        i += 2;
                    }
                    "--out" if i + 1 < args.len() => {
                        out_path = Some(PathBuf::from(&args[i + 1]));
                        i += 2;
                    }
                    _ => i += 1,
                }
            }
            run_ipc(IpcCommand::SaveClip {
                duration_secs,
                out_path,
            })
        }
        "mark" => {
            let label = if args.len() > 1 {
                Some(args[1..].join(" "))
            } else {
                None
            };
            run_ipc(IpcCommand::Mark { label })
        }
        "export" => cmd_export(&args[1..]),
        "repair" => cmd_repair(&args[1..]),
        "selftest" => {
            if args.iter().any(|a| a == "--live") {
                run_selftest_live(&args[1..])
            } else {
                run_selftest_core()
            }
        }
        "update" => cmd_update(&args[1..]),
        "shutdown" => run_ipc(IpcCommand::Shutdown),
        "--version" | "-V" | "version" => {
            println!("Qlen {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        "--help" | "-h" | "help" => {
            print_cli_help();
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown command: {other}. Run `Qlen help` for usage.");
            ExitCode::FAILURE
        }
    }
}

fn print_cli_help() {
    println!(
        "Qlen {} - Ultra-lightweight zero-copy screen & game recorder",
        env!("CARGO_PKG_VERSION")
    );
    println!("Usage:");
    println!("  Qlen                                     Start headless tray daemon (default)");
    println!("  Qlen --ui | --settings                   Open on-demand native UI window (exits to 0 MB on close)");
    println!("  Qlen probe                               List monitors, isolated windows, audio, and GPU encoders");
    println!("  Qlen status                              Query running Qlen daemon state over loopback IPC");
    println!("  Qlen record <start|stop> [out.mp4]       Start or stop continuous recording");
    println!(
        "  Qlen clip [--secs N] [--out clip.mp4]    Save instant replay clip from RAM ring buffer"
    );
    println!("  Qlen mark [label]                        Drop an Alt+M timeline marker");
    println!("  Qlen export <file.mp4> [--preset discord10|discord50|discord500|original|youtube] [--secs N] [--height H]");
    println!("  Qlen repair <file.mp4>                   Repair an unfinalized fMP4 in place");
    println!("  Qlen update [--check|--apply]            Check or apply SHA-256 verified GitHub Release update");
    println!("  Qlen selftest [--live] [--secs N]        Run core or live GPU zero-copy selftest");
}

fn run_ipc(command: IpcCommand) -> ExitCode {
    let disc = default_ipc_discovery_path();
    match send_ipc_command(&disc, command) {
        Ok(resp) => {
            if let Ok(pretty) = serde_json::to_string_pretty(&resp) {
                println!("{pretty}");
            }
            if resp.ok {
                ExitCode::SUCCESS
            } else {
                ExitCode::FAILURE
            }
        }
        Err(err) => {
            eprintln!("{err}");
            ExitCode::FAILURE
        }
    }
}

pub fn cmd_repair(args: &[String]) -> ExitCode {
    let Some(path_str) = args.first() else {
        eprintln!("Usage: Qlen repair <file.mp4>");
        return ExitCode::FAILURE;
    };
    let path = PathBuf::from(path_str);
    match repair_fmp4_in_place(&path) {
        Ok(rep) => {
            println!(
                "OK {}: modified={}, fragments={}, truncated_bytes={}, duration_ms={}",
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

fn cmd_update(args: &[String]) -> ExitCode {
    let apply = args.iter().any(|a| a == "--apply");
    if apply {
        let Ok(exe) = env::current_exe() else {
            eprintln!("Cannot determine current executable path");
            return ExitCode::FAILURE;
        };
        match download_verify_and_apply_update(
            DEFAULT_GITHUB_REPO,
            env!("CARGO_PKG_VERSION"),
            &exe,
            &[],
        ) {
            Ok(report) => {
                if let Ok(pretty) = serde_json::to_string_pretty(&report) {
                    println!("{pretty}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Update failed: {err}");
                ExitCode::FAILURE
            }
        }
    } else {
        match check_github_release(DEFAULT_GITHUB_REPO, env!("CARGO_PKG_VERSION")) {
            Ok(report) => {
                if let Ok(pretty) = serde_json::to_string_pretty(&report) {
                    println!("{pretty}");
                }
                ExitCode::SUCCESS
            }
            Err(err) => {
                eprintln!("Update check failed: {err}");
                ExitCode::FAILURE
            }
        }
    }
}

fn cmd_export(args: &[String]) -> ExitCode {
    let Some(file_str) = args.first() else {
        eprintln!("Usage: Qlen export <file.mp4> [--preset discord10|discord50|discord500|original|youtube] [--secs N] [--height H]");
        return ExitCode::FAILURE;
    };
    let path = PathBuf::from(file_str);
    let source_bytes = match std::fs::metadata(&path) {
        Ok(m) => m.len(),
        Err(err) => {
            eprintln!("Cannot read {}: {err}", path.display());
            return ExitCode::FAILURE;
        }
    };

    let mut preset = ExportPreset::Discord10Mb;
    let mut duration_secs = 30.0f64;
    let mut height = 1080u32;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--preset" if i + 1 < args.len() => {
                preset = match args[i + 1].to_ascii_lowercase().as_str() {
                    "discord50" => ExportPreset::Discord50Mb,
                    "discord500" => ExportPreset::Discord500Mb,
                    "original" => ExportPreset::Original,
                    "youtube" => ExportPreset::YouTube,
                    _ => ExportPreset::Discord10Mb,
                };
                i += 2;
            }
            "--secs" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<f64>() {
                    duration_secs = v;
                }
                i += 2;
            }
            "--height" if i + 1 < args.len() => {
                if let Ok(v) = args[i + 1].parse::<u32>() {
                    height = v;
                }
                i += 2;
            }
            _ => i += 1,
        }
    }

    match plan_export(preset, source_bytes, duration_secs, height) {
        Ok(ExportPlan::LosslessStreamCopy) => {
            println!("Export plan ({preset:?}): lossless stream copy (0 quality loss)");
            ExitCode::SUCCESS
        }
        Ok(ExportPlan::HardwareTranscode {
            video_bitrate_kbps,
            audio_bitrate_kbps,
            target_height,
        }) => {
            println!(
                "Export plan ({preset:?}): hardware transcode video={} kbps, audio={} kbps, target_height={:?}",
                video_bitrate_kbps, audio_bitrate_kbps, target_height
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("Export planning failed: {err}");
            ExitCode::FAILURE
        }
    }
}
