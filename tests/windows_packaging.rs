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
        "packaging/windows/hermex-tray.ps1",
        "packaging/windows/start-hermex.cmd",
        "packaging/windows/AppxManifest.xml",
        "packaging/windows/build-msix.ps1",
        "scripts/windows-build.sh",
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
    ] {
        assert!(
            repo_path(relative).is_file(),
            "missing Windows packaging file: {relative}"
        );
    }
}

#[test]
fn install_script_installs_both_exes_with_opt_in_tray_and_autostart() {
    let script = read_repo_file("packaging/windows/install.ps1");
    for needle in [
        "hermex-tray.ps1",
        "start-hermex.cmd",
        "conpty-helper.ps1",
        "README.md",
        "hermex.exe",
        "hermex-desktop.exe",
        "DesktopSource",
        "Programs\\Hermex",
        "HermexGateway",
        "Hermex.lnk",
        "Hermex Chat.lnk",
        "Hermex CLI.lnk",
        "Hermex Dashboard.lnk",
        "Hermex Tray.lnk",
        "uninstall.ps1",
        "ScheduledTask",
        "PATH",
        "Start Menu",
        "Startup",
        ".hermex",
        "[switch]$Autostart",
        "[switch]$Tray",
        "WebView2",
        "MicrosoftEdgeWebView2Setup.exe",
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
        "Could not restrict ACLs on ${ProfileDir}",
    ] {
        assert!(
            script.contains(needle),
            "install.ps1 must reference {needle:?}"
        );
    }
    assert!(
        script.contains("$launchShortcut.TargetPath = $DesktopTargetExe")
            && script.contains("$launchShortcut.Arguments = \"desktop\""),
        "install.ps1 default Start Menu shortcut must launch `hermex.exe desktop`"
    );
    assert!(
        script.contains("$chatShortcut.TargetPath = $TargetExe"),
        "install.ps1 must create a Hermex Chat shortcut that opens the chat console"
    );
    assert!(
        script.contains("$cliShortcut.TargetPath = $TargetExe"),
        "install.ps1 must retarget the Hermex CLI shortcut to Hermex Chat"
    );
    assert!(
        script.contains("$dashboardShortcut.TargetPath = $StartCmd"),
        "install.ps1 must keep the browser dashboard as its own shortcut"
    );
    assert!(
        script.contains("-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File"),
        "install.ps1 tray shortcut must launch hermex-tray.ps1 hidden"
    );
    assert!(
        script.contains("No background service, tray icon or autostart is installed by default"),
        "install.ps1 must document that tray/autostart are opt-in only"
    );
}

#[test]
fn tray_script_defines_notify_icon_and_menu_actions() {
    let script = read_repo_file("packaging/windows/hermex-tray.ps1");
    assert!(
        script.contains("#Requires -Version 5.1"),
        "tray script must declare Windows PowerShell 5.1"
    );
    for needle in [
        "hermex.exe",
        "Programs\\Hermex",
        ".hermex",
        "NotifyIcon",
        "ContextMenuStrip",
        "Open Dashboard",
        "Start Dashboard",
        "Stop Dashboard",
        "Edit Config",
        "Exit",
        "dashboard --port",
        "http://127.0.0.1:",
        "config.yaml",
        "System.Windows.Forms",
    ] {
        assert!(
            script.contains(needle),
            "hermex-tray.ps1 must contain {needle:?}"
        );
    }
    assert!(
        script.contains("exit 1"),
        "tray script must exit non-zero when WinForms is unavailable"
    );
}

#[test]
fn start_cmd_starts_hidden_gateway_and_opens_dashboard() {
    let script = read_repo_file("packaging/windows/start-hermex.cmd");
    for needle in [
        "hermex.exe",
        "Programs\\Hermex",
        "Start-Process",
        "-WindowStyle Hidden",
        "dashboard",
        "--port",
    ] {
        assert!(
            script.contains(needle),
            "start-hermex.cmd must contain {needle:?}"
        );
    }
}

#[test]
fn uninstall_removes_both_exes_task_shortcuts_and_path_entry() {
    let script = read_repo_file("packaging/windows/uninstall.ps1");
    for needle in [
        "Unregister-ScheduledTask",
        "HermexGateway",
        "Hermex.lnk",
        "HermexTray.lnk",
        "Programs\\Hermex",
        "hermex.exe",
        "hermex-desktop.exe",
        ".hermex",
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
fn msix_manifest_matches_packaging_version_and_full_trust_entrypoints() {
    let manifest = read_repo_file("packaging/windows/AppxManifest.xml");
    for needle in [
        "Name=\"Vonix.Hermex\"",
        "Publisher=\"CN=Vonix\"",
        "rescap:Capability Name=\"runFullTrust\"",
        "Id=\"Hermex\"",
        "Executable=\"hermex.exe\"",
        "Id=\"HermexCLI\"",
        "Executable=\"hermex.exe\"",
        "EntryPoint=\"Windows.FullTrustApplication\"",
        "<DisplayName>Hermex</DisplayName>",
        "Square150x150Logo",
        "Square44x44Logo",
    ] {
        assert!(
            manifest.contains(needle),
            "AppxManifest.xml must contain {needle:?}"
        );
    }
    let raw_version = read_repo_file("packaging/VERSION");
    let numeric_version = raw_version.trim().replace("-p", ".");
    let mut parts: Vec<String> = numeric_version
        .split('.')
        .map(|part| part.to_string())
        .collect();
    while parts.len() < 4 {
        parts.push("0".to_string());
    }
    let expected = parts[..4].join(".");
    let expected_attr = format!("Version=\"{expected}\"");
    assert!(
        manifest.contains(&expected_attr),
        "AppxManifest.xml must contain {expected_attr:?} (from packaging/VERSION)"
    );
}

#[test]
fn build_msix_stages_assets_packs_with_makeappx_and_documents_add_appxpackage() {
    let script = read_repo_file("packaging/windows/build-msix.ps1");
    for needle in [
        "AppxManifest.xml",
        "MakeAppx",
        "System.Drawing",
        "Square150x150Logo.png",
        "Square44x44Logo.png",
        "Hermex.msix",
        "signtool",
        "CertPath",
        "DesktopSource",
        "hermex-desktop.exe",
        "conpty-helper.ps1",
        "MicrosoftEdgeWebView2Setup.exe",
        "skills",
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
    ] {
        assert!(
            script.contains(needle),
            "build-msix.ps1 must contain {needle:?}"
        );
    }
    let readme = read_repo_file("packaging/windows/README.md");
    for needle in [
        "Add-AppxPackage",
        "build-msix.ps1",
        "AppxManifest.xml",
        "hermex.exe",
    ] {
        assert!(
            readme.contains(needle),
            "packaging/windows/README.md must contain {needle:?}"
        );
    }
}

#[test]
fn build_script_stages_windows_zip() {
    let script = read_repo_file("scripts/windows-build.sh");
    for needle in [
        "dist/windows",
        "hermex-windows-x64.zip",
        "zip -r",
        "Compress-Archive",
        "hermex-tray.ps1",
        "start-hermex.cmd",
        "LICENSE",
        "THIRD-PARTY-NOTICES.md",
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

#[test]
fn workflows_pin_oracle_and_name_release_artifacts_consistently() {
    let desktop = read_repo_file(".github/workflows/desktop.yml");
    for needle in [
        "git clone --depth 1 --branch v1.1.1",
        "tags: ['v*-rs']",
        "persist-credentials: false",
        "contents: read",
        "Wait for build-release gate on this commit",
        "releases/$release_id/assets",
        "embed-bridge.mjs",
        "id-token: write",
        "azure/artifact-signing-action@v2",
        "Sign unified hermex.exe",
        "Check Windows Authenticode signature (unified hermex.exe)",
        "Report Windows signing prerequisites",
        "vars.ARTIFACT_SIGNING_ENDPOINT != ''",
        "secrets.AZURE_SUBSCRIPTION_ID != ''",
        "files-folder: dist",
        "Copy-Item LICENSE, THIRD-PARTY-NOTICES.md",
    ] {
        assert!(
            desktop.contains(needle),
            "desktop.yml must contain {needle:?}"
        );
    }
    let release = read_repo_file(".github/workflows/release.yml");
    for needle in [
        "hermex-linux-x64",
        "artifact: hermex-windows-x64",
        "$artifact.zip.sha256",
        "hermex.exe",
        "cargo test --all-targets --locked",
        "draft: true",
        "persist-credentials: false",
        "Report Windows signing prerequisites",
        "azure/artifact-signing-action@v2",
        "vars.ARTIFACT_SIGNING_PROFILE != ''",
        "secrets.AZURE_TENANT_ID != ''",
        "cp LICENSE THIRD-PARTY-NOTICES.md README.md",
        "Copy-Item LICENSE, THIRD-PARTY-NOTICES.md",
    ] {
        assert!(
            release.contains(needle),
            "release.yml must contain {needle:?}"
        );
    }
    let manifest = read_repo_file("packaging/windows/AppxManifest.xml");
    for needle in ["Version=\"1.1.2.0\"", "Hermex"] {
        assert!(
            manifest.contains(needle),
            "AppxManifest.xml must contain {needle:?}"
        );
    }
    let tauri_conf = read_repo_file("desktop/tauri/tauri.conf.json");
    for needle in [
        "network.vonix.hermex",
        "\"version\": \"1.0.8\"",
        "\"decorations\": false",
    ] {
        assert!(
            tauri_conf.contains(needle),
            "tauri.conf.json must contain {needle:?}"
        );
    }
}

#[test]
fn desktop_perf_harness_and_doc_exist() {
    for relative in [
        "scripts/desktop-perf/measure-desktop.ps1",
        "scripts/desktop-perf/README.md",
        "docs/DESKTOP-PERF.md",
    ] {
        assert!(
            repo_path(relative).is_file(),
            "missing desktop perf file: {relative}"
        );
    }
    let script = read_repo_file("scripts/desktop-perf/measure-desktop.ps1");
    for needle in [
        "hermex-desktop",
        "Stopwatch",
        "WorkingSet64",
        "Compress",
        "SHA256",
        "OutJson",
    ] {
        assert!(
            script.contains(needle),
            "measure-desktop.ps1 must contain {needle:?}"
        );
    }
}
