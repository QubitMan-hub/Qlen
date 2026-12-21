use std::env;
use std::process::ExitCode;

use qlen_daemon::runner::run_cli_command;

/// First-class scriptable CLI (`qlen`) communicating with `qlen-daemon` over authenticated
/// `127.0.0.1` loopback IPC (Stage 1 #5).
fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    run_cli_command(&args)
}
