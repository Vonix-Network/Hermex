//! Hermex desktop shell entry point.
//!
//! Single-executable model: the Rust backend library (`hermes-agent-rs`) is linked into this
//! binary. With no arguments (or `desktop`/`--desktop`) it launches the Tauri desktop window;
//! with CLI arguments it dispatches to the same backend CLI.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    hermes_agent_rs::brand::bridge_env_aliases();
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let first = args.get(1).and_then(|value| value.to_str()).unwrap_or("");
    let deep_link = first.starts_with("hermes://")
        || first.starts_with("hermes-dev://")
        || first.starts_with("hermex://");
    if args.len() <= 1 || first == "desktop" || first == "--desktop" || deep_link {
        if args.len() > 1 && (first == "desktop" || first == "--desktop") {
            args.drain(1..2);
        }
        hermex_desktop_lib::run();
        return;
    }
    // CLI mode: reuse the Hermex Rust backend CLI in the same executable.
    let parsed = hermes_agent_rs::cli::parse(args);
    match parsed {
        Ok(command) => match hermes_agent_rs::cli::execute(command) {
            Ok(output) => print!("{output}"),
            Err(error) => {
                eprintln!("{error}");
                std::process::exit(1);
            }
        },
        Err(error) => {
            let code = error.exit_code();
            let _ = error.print();
            std::process::exit(code);
        }
    }
}
