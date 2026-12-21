#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::env;
use std::process::ExitCode;

use qlen_ui_shell::{assemble_embedded_html, assert_ui_invariants, run_ui_window};

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let initial_view = if args.iter().any(|a| a == "--settings") {
        "settings"
    } else {
        "library"
    };

    if args.iter().any(|a| a == "--smoke") {
        let html = assemble_embedded_html("http://127.0.0.1:0", "smoke", initial_view);
        assert_ui_invariants(&html);
        println!(
            "PASS qlen-ui-shell bundle smoke ({} bytes self-contained, zero CDN, tokens.css wired)",
            html.len()
        );
        return ExitCode::SUCCESS;
    }

    run_ui_window(initial_view)
}
