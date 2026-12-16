//! Static contract for the Windows packaging scripts (no Windows host required).

use std::fs;
use std::path::PathBuf;

fn repo_path(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(relative)
}

fn read_repo_file(relative: &str) -> String {
    let path = repo_path(relative);
    fs::read_to_string(&path).unwrap_or_else(|error| panic!("read {}: {error}", path.display()))
}

#[test]
fn packaging_files_exist() {
    for relative in [
        "packaging/windows/README.md",
        "packaging/windows/install.ps1",
        "packaging/windows/uninstall.ps1",
        "packaging/windows/hermes-tray.ps1",
        "packaging/windows/start-hermes.cmd",
        "scripts/windows-build.sh",
    ] {
        assert!(
            repo_path(relative).is_file(),
            "missing Windows packaging file: {relative}"
        );
    }
}

#[test]
fn install_script_installs_launcher_tray_shortcuts_and_autostart() {
    let script = read_repo_file("packaging/windows/install.ps1");
    for needle in [
        "hermes-tray.ps1",
        "start-hermes.cmd",
        "uninstall.ps1",
        "ScheduledTask",
        "HermesGateway",
        "PATH",
        "Start Menu",
        "Startup",
        ".hermes",
    ] {
        assert!(
            script.contains(needle),
            "install.ps1 must reference {needle:?}"
        );
    }
    assert!(
        script.contains("-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File"),
        "install.ps1 tray shortcut must launch hermes-tray.ps1 hidden"
    );
}

#[test]
fn tray_script_defines_notify_icon_and_menu_actions() {
    let script = read_repo_file("packaging/windows/hermes-tray.ps1");
    assert!(
        script.contains("#Requires -Version 5.1"),
        "tray script must declare Windows PowerShell 5.1"
    );
    for needle in [
        "NotifyIcon",
        "ContextMenuStrip",
        "Open Dashboard",
        "Start Gateway",
        "Stop Gateway",
        "Edit Config",
        "Exit",
        "gateway run",
        "http://127.0.0.1:",
        "config.yaml",
        "System.Windows.Forms",
    ] {
        assert!(
            script.contains(needle),
            "hermes-tray.ps1 must contain {needle:?}"
        );
    }
    assert!(
        script.contains("exit 1"),
        "tray script must exit non-zero when WinForms is unavailable"
    );
}

#[test]
fn start_cmd_starts_hidden_gateway_and_opens_dashboard() {
    let script = read_repo_file("packaging/windows/start-hermes.cmd");
    for needle in [
        "hermes-agent-rs.exe",
        "Start-Process",
        "-WindowStyle Hidden",
        "gateway",
        "http://127.0.0.1:",
    ] {
        assert!(
            script.contains(needle),
            "start-hermes.cmd must contain {needle:?}"
        );
    }
}

#[test]
fn uninstall_removes_task_shortcuts_and_path_entry() {
    let script = read_repo_file("packaging/windows/uninstall.ps1");
    for needle in [
        "Unregister-ScheduledTask",
        "HermesGateway",
        "Hermes.lnk",
        "HermesTray.lnk",
        "Start Menu",
        "Path",
        "Purge",
    ] {
        assert!(
            script.contains(needle),
            "uninstall.ps1 must contain {needle:?}"
        );
    }
}

#[test]
fn build_script_stages_windows_zip() {
    let script = read_repo_file("scripts/windows-build.sh");
    for needle in [
        "dist/windows",
        "hermes-agent-rs-windows-x64.zip",
        "zip -r",
        "Compress-Archive",
        "hermes-tray.ps1",
        "start-hermes.cmd",
    ] {
        assert!(
            script.contains(needle),
            "windows-build.sh must contain {needle:?}"
        );
    }
    assert!(
        script.contains("mkdir -p -- \"$STAGE_DIR\""),
        "build script must create the staging directory when dist/ is absent"
    );
}
