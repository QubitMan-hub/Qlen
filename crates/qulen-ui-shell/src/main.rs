use std::process::ExitCode;

/// On-demand native OS WebView window shell.
///
/// Spawned by `qulen-daemon` strictly when the user opens the Library/Player/Settings window,
/// and terminated completely on window close so the daemon stays at 0.00% CPU and <10 MB RAM.
/// Full `wry` + `tao` integration with embedded `ui/` assets lands in Milestone 3.
fn main() -> ExitCode {
    println!(
        "qulen-ui-shell {} (on-demand WebView shell ready for Milestone 3)",
        env!("CARGO_PKG_VERSION")
    );
    ExitCode::SUCCESS
}
