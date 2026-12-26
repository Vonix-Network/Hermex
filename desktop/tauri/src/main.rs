//! Hermex single-binary entry point.
//!
//! One `hermex.exe` carries both surfaces: bare `hermex` (or any CLI subcommand) runs the Rust
//! backend CLI (bare = chat), while `hermex desktop` / `hermex gui` (or a `hermes://` deep link)
//! launches the embedded Tauri desktop shell. The legacy filename `hermex-desktop.exe` stays a
//! desktop-first alias for harness compatibility; the shipped binary is `hermex.exe`.

#[cfg(windows)]
fn hide_console_for_desktop() {
    #[link(name = "user32")]
    extern "system" {
        fn GetConsoleWindow() -> *mut core::ffi::c_void;
        fn ShowWindow(hwnd: *mut core::ffi::c_void, cmd: i32) -> i32;
    }
    unsafe {
        let hwnd = GetConsoleWindow();
        if !hwnd.is_null() {
            ShowWindow(hwnd, 0);
        }
    }
}

fn main() {
    hermes_agent_rs::brand::bridge_env_aliases();
    let mut args: Vec<std::ffi::OsString> = std::env::args_os().collect();
    let first = args.get(1).and_then(|value| value.to_str()).unwrap_or("");
    let exe_name = args
        .first()
        .and_then(|value| std::path::Path::new(value).file_name())
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let legacy_desktop_exe = exe_name == "hermex-desktop.exe";
    let deep_link = first.starts_with("hermes://")
        || first.starts_with("hermes-dev://")
        || first.starts_with("hermex://");
    let desktop_requested = first == "desktop"
        || first == "--desktop"
        || first == "gui"
        || deep_link
        || (args.len() <= 1 && legacy_desktop_exe);
    if desktop_requested {
        if first == "desktop" || first == "--desktop" || first == "gui" {
            args.drain(1..2);
        }
        #[cfg(windows)]
        hide_console_for_desktop();
        hermex_desktop_lib::run();
        return;
    }
    // CLI mode (bare `hermex` defaults to chat in the CLI parser): same executable, no helper exe.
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
