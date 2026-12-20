use std::env;
use std::path::PathBuf;
use std::process::ExitCode;

use qlen_core::repair_fmp4_in_place;
use qlen_daemon::ipc::{default_ipc_discovery_path, send_ipc_command, IpcCommand};
use qlen_daemon::selftest::{run_probe, run_selftest_core, run_selftest_live};
use qlen_export::{plan_export, ExportPlan, ExportPreset};

/// First-class scriptable CLI (`qlen`) communicating with `qlen-daemon` over authenticated
/// `127.0.0.1` loopback IPC (Stage 1 #5).
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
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
        "shutdown" => run_ipc(IpcCommand::Shutdown),
        "--help" | "-h" | "help" => {
            println!(
                "qlen {} - Lightweight zero-copy screen & game recorder CLI",
                env!("CARGO_PKG_VERSION")
            );
            println!("Commands:");
            println!("  qlen probe                               List monitors, isolated windows, and hardware encoders");
            println!("  qlen status                              Query running qlen-daemon state over IPC");
            println!(
                "  qlen record <start|stop> [out.mp4]       Start or stop continuous recording"
            );
            println!("  qlen clip [--secs N] [--out clip.mp4]    Save instant replay clip from ring buffer");
            println!("  qlen mark [label]                        Drop an Alt+M timeline marker");
            println!("  qlen export <file.mp4> [--preset discord10|discord50|discord500|original|youtube] [--secs N] [--height H]");
            println!(
                "  qlen repair <file.mp4>                   Repair an unfinalized fMP4 in place"
            );
            println!("  qlen selftest [--live] [--secs N]        Run core or live GPU zero-copy selftest");
            ExitCode::SUCCESS
        }
        other => {
            eprintln!("Unknown command: {other}. Run `qlen help` for usage.");
            ExitCode::FAILURE
        }
    }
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

fn cmd_repair(args: &[String]) -> ExitCode {
    let Some(path_str) = args.first() else {
        eprintln!("Usage: qlen repair <file.mp4>");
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

fn cmd_export(args: &[String]) -> ExitCode {
    let Some(file_str) = args.first() else {
        eprintln!("Usage: qlen export <file.mp4> [--preset discord10|discord50|discord500|original|youtube] [--secs N] [--height H]");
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
