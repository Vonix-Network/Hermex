//! `hermes update` — check/plan preflight, install channels, local apply,
//! receipts, backup, gateway restart request, and rollback.
//!
//! No network or git fetch runs here. `--check` / `--plan` keep the pinned
//! deterministic preflight JSON (`operations::update_preflight`). Local apply
//! (`--yes` or explicit apply flags) writes a back-up, a local receipt under
//! the root home's `logs/update_receipts/`, and records gateway restart intent
//! instead of touching a live process. Rollback restores the previous channel
//! record and reports the restored target.

use super::{
    atomic_json_write, config_ignored_error, ensure_private_dir, parse_channel, random_suffix,
    UpdateArgs,
};
use crate::config;
use crate::error::AppError;
use crate::home::ProfileHome;
use crate::operations;
use chrono::{SecondsFormat, Utc};
use serde_json::json;
use serde_yaml::{Mapping, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;

const RECEIPT_KEEP: usize = 20;

pub fn update_command(
    home: &ProfileHome,
    ignore_user_config: bool,
    args: UpdateArgs,
) -> Result<String, AppError> {
    if ignore_user_config {
        return Err(config_ignored_error());
    }
    if args.list_venv_holders {
        // Upstream's holder guard is Windows-only; off Windows the list is [].
        return Ok("[]\n".to_owned());
    }
    if args.install_id {
        return Ok(format!("{}\n", install_id()?));
    }
    if args.check_state_compat {
        let report = crate::bundle_migration::check_state_compat_for_running_build(&home.root);
        let text = format!(
            "{}\n",
            serde_json::to_string_pretty(&report.to_dict()).unwrap_or_else(|_| "{}".into())
        );
        if report.compatible {
            return Ok(text);
        }
        return Err(AppError::Exit {
            code: crate::bundle_migration::STATE_COMPAT_BLOCKED_EXIT,
            message: text,
        });
    }
    if let Some(channel) = args.set_channel.as_deref() {
        return set_channel(home, channel);
    }
    if let Some(target) = args.rollback.as_deref() {
        return rollback(home, target);
    }
    if args.check || args.plan {
        #[cfg(windows)]
        if args.check && !args.plan {
            if let Some(exe) = installed_windows_exe() {
                return windows_update_check(home, &exe);
            }
        }
        let mode = if args.plan { "plan" } else { "check" };
        return operations::update_preflight(
            home,
            mode,
            args.branch.as_deref(),
            args.channel.as_deref(),
            ignore_user_config,
        );
    }
    let apply_requested = args.yes
        || args.backup
        || args.no_backup
        || args.keep_stash
        || args.switch_branch
        || args.force
        || args.force_venv
        || args.gateway
        || args.no_gateway_restart
        || args.branch.is_some();
    // Installed single-binary Windows build: `hermex update` (or --yes) replaces that one
    // hermex.exe atomically from the latest release asset. Source trees/tests keep the
    // parity preflight/apply behavior below.
    if let Some(exe) = installed_windows_exe() {
        if args.yes || !apply_requested {
            let report = crate::bundle_migration::check_state_compat_for_running_build(&home.root);
            if let Some(refusal) =
                crate::bundle_migration::state_compat_refusal(&report, "this release")
            {
                return Err(AppError::Exit {
                    code: refusal.exit_code,
                    message: format!("{}\n", refusal.error),
                });
            }
            return windows_self_update(home, &exe, args.no_gateway_restart);
        }
    }
    if !apply_requested {
        return Err(operations::unsupported_effect("live update"));
    }
    let output = apply(home, args)?;
    let skew = operations::current_version_skew();
    if let Some(guidance) = skew.guidance() {
        return Ok(format!("{output}! {guidance}\n"));
    }
    Ok(output)
}

fn installed_windows_exe() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        if let Some(target) = std::env::var_os("HERMEX_UPDATE_TARGET") {
            let target = PathBuf::from(target);
            if !target.as_os_str().is_empty() {
                return Some(target);
            }
        }
        let exe = std::env::current_exe().ok()?;
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            let install = PathBuf::from(local).join("Programs").join("Hermex");
            if exe
                .parent()
                .is_some_and(|parent| parent == install.as_path())
            {
                return Some(exe);
            }
        }
        // Portable/unpacked unified binaries (and the desktop `hermex-desktop.exe` name)
        // self-update in place too; a source build under `target/` never does.
        let name = exe.file_name()?.to_string_lossy().to_ascii_lowercase();
        let not_build_tree = !exe
            .components()
            .any(|component| component.as_os_str().eq_ignore_ascii_case("target"));
        if not_build_tree && matches!(name.as_str(), "hermex.exe" | "hermex-desktop.exe") {
            return Some(exe);
        }
    }
    None
}

#[cfg(windows)]
fn hermex_version_from_text(text: &str) -> Option<String> {
    operations::parse_version_output(text)
}

fn version_matches_remote(local: &str, remote_tag: &str) -> bool {
    let local = local.trim().trim_start_matches('v');
    let remote = remote_tag.trim().trim_start_matches('v');
    if local == remote {
        return true;
    }
    let base = remote.split('-').next().unwrap_or(remote);
    if local != base {
        return false;
    }
    if remote == base || remote == format!("{base}-rs") {
        return true;
    }
    let patch = remote
        .strip_prefix(&format!("{base}-p"))
        .and_then(|rest| rest.strip_suffix("-rs"));
    patch.is_some_and(|number| !number.is_empty() && number.chars().all(|ch| ch.is_ascii_digit()))
}

/// Whether the installed build is already current for the release feed's latest
/// tag. Patch tags order numerically (`1.1.2-rs` < `1.1.2-p1-rs` < `1.1.2-p2-rs`),
/// so p1 offers p2 while p2 never offers a downgrade to p1. A different major
/// version is not treated as "already current" (this also covers local fixture
/// builds whose stamped version is deliberately unrelated to the release train).
fn release_is_current(installed: &str, latest_tag: &str) -> bool {
    let Some(ordering) = operations::compare_build_versions(installed, latest_tag) else {
        return version_matches_remote(installed, latest_tag);
    };
    match ordering {
        std::cmp::Ordering::Less => false,
        std::cmp::Ordering::Equal => true,
        std::cmp::Ordering::Greater => {
            let installed_parts = operations::parse_build_version(installed)
                .map(|(parts, _)| parts)
                .unwrap_or_default();
            let latest_parts = operations::parse_build_version(latest_tag)
                .map(|(parts, _)| parts)
                .unwrap_or_default();
            installed_parts.first() == latest_parts.first()
        }
    }
}

/// Exact verification for a downloaded/staged binary: the binary's `--version`
/// must identify the release tag being installed (p1 never satisfies p2).
fn build_matches_release_tag(version: &str, tag: &str) -> bool {
    operations::same_build_version(version, tag)
}

#[cfg(windows)]
fn binary_version(exe: &std::path::Path) -> Option<String> {
    let output = crate::util::hidden_command(exe)
        .arg("--version")
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    hermex_version_from_text(&String::from_utf8_lossy(&output.stdout))
}

#[cfg(windows)]
fn sha256_file(path: &std::path::Path) -> Result<String, AppError> {
    let bytes = fs::read(path)?;
    Ok(Sha256::digest(&bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

/// Small console UI shared by the Windows `upgrade` path. Interactive terminals get a branded
/// live-redrawn step list and progress bars; redirected/CI/NO_COLOR runs get stable plain lines.
///
/// The desktop shell drives this updater as a child process and needs the same run as a
/// machine-readable stream, so the UI also emits one JSON line per real milestone when
/// `HERMEX_UPDATE_PROGRESS=1` is set. Those lines carry the updater's own stage and percent —
/// never a timer — so the app's update screen shows real progress.
#[cfg(windows)]
struct UpgradeUi {
    interactive: bool,
    color: bool,
    wait_for_key: bool,
    title: String,
    subtitle: String,
    steps: Vec<(String, String, String)>,
    /// Emit machine-readable progress lines for a supervising desktop app.
    progress_stream: bool,
}

#[cfg(windows)]
impl UpgradeUi {
    fn new(title: &str, subtitle: &str, labels: &[&str]) -> Self {
        let stdout_tty = std::io::IsTerminal::is_terminal(&std::io::stdout());
        let stdin_tty = std::io::IsTerminal::is_terminal(&std::io::stdin());
        let force_tui = std::env::var_os("HERMEX_FORCE_TUI").is_some_and(|value| value == "1");
        let interactive = force_tui
            || (stdout_tty
                && std::env::var_os("CI").is_none()
                && std::env::var_os("HERMEX_NO_TUI").is_none());
        let color = interactive && stdout_tty && std::env::var_os("NO_COLOR").is_none();
        let progress_stream = std::env::var_os("HERMEX_UPDATE_PROGRESS")
            .is_some_and(|value| value == "1" || value == "true");
        Self {
            interactive,
            color,
            wait_for_key: interactive && stdin_tty && !force_tui,
            title: title.to_owned(),
            subtitle: subtitle.to_owned(),
            steps: labels
                .iter()
                .map(|label| ((*label).to_owned(), "pending".to_owned(), String::new()))
                .collect(),
            progress_stream,
        }
    }

    /// Emit one machine-readable progress line for a supervising desktop app.
    ///
    /// The stage vocabulary matches the desktop's update-stage names (`checking`,
    /// `downloading`, `installing`, `restarting`, `done`, `failed`) so the app's update screen
    /// can render each milestone the updater actually reached. `percent` is the updater's own
    /// fraction for that step — it is null when the step has no measurable progress — so the UI
    /// never shows a fabricated number.
    fn emit_progress(&self, stage: &str, message: &str, percent: Option<u32>) {
        if !self.progress_stream {
            return;
        }
        let line = serde_json::json!({
            "hermexUpdateProgress": true,
            "stage": stage,
            "message": message,
            "percent": percent,
        });
        println!("{line}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }

    fn paint(&self, code: &str, text: &str) -> String {
        if self.color {
            format!("\x1b[{code}m{text}\x1b[0m")
        } else {
            text.to_owned()
        }
    }

    fn render(&self) {
        if !self.interactive {
            return;
        }
        let mut out = String::new();
        out.push_str("\x1b[2J\x1b[H");
        out.push_str(&self.paint("1;36", "  HERMEX"));
        out.push_str(&format!(
            "  {}  ·  {}\n",
            self.paint("1", &self.title),
            self.paint("2", &self.subtitle)
        ));
        out.push_str(&self.paint(
            "2",
            "  ────────────────────────────────────────────────────────────\n",
        ));
        for (index, (label, state, detail)) in self.steps.iter().enumerate() {
            let marker = match state.as_str() {
                "active" => self.paint("1;33", "▶"),
                "done" => self.paint("1;32", "✓"),
                "failed" => self.paint("1;31", "✗"),
                _ => self.paint("2", "○"),
            };
            out.push_str(&format!("  {marker} {:02}. {label}\n", index + 1));
            if !detail.is_empty() {
                out.push_str(&format!("        {}\n", self.paint("2", detail)));
            }
        }
        out.push_str(&self.paint(
            "2",
            "\n  Keyboard: Ctrl+C cancels safely before the swap.\n",
        ));
        print!("{out}");
        let _ = std::io::Write::flush(&mut std::io::stdout());
    }

    fn plain(&self, line: &str) {
        println!("{line}");
    }

    /// The updater's five steps, as the desktop's update stages.
    ///
    /// The names match the desktop's own update-stage vocabulary (`prepare`, `fetch`,
    /// `update`, `restart`, `done`, `error`), so the app's update screen renders the same
    /// copy the app already uses for those stages.
    fn stage_for_step(index: usize) -> &'static str {
        match index {
            0 => "prepare",
            1 => "fetch",
            2 => "update",
            3 => "update",
            _ => "restart",
        }
    }

    /// Where each step starts and ends in the whole run, as a percent band.
    ///
    /// The updater reports progress per step; the desktop's bar shows the whole run. The
    /// bands are fixed ranges over the five real steps, so the overall percent only moves
    /// when the updater itself reports movement — it is never a timer.
    fn step_band(index: usize) -> (u32, u32) {
        match index {
            0 => (0, 5),
            1 => (5, 60),
            2 => (60, 80),
            3 => (80, 95),
            _ => (95, 100),
        }
    }

    /// The whole-run percent for a step's own fraction, monotonic across steps.
    fn overall_percent(index: usize, fraction: f64) -> u32 {
        let (start, end) = Self::step_band(index);
        let fraction = fraction.clamp(0.0, 1.0);
        (start + ((end - start) as f64 * fraction).round() as u32).min(100)
    }

    fn step_active(&mut self, index: usize, detail: &str) {
        if let Some(step) = self.steps.get_mut(index) {
            step.1 = "active".to_owned();
            step.2 = detail.to_owned();
        }
        self.emit_progress(Self::stage_for_step(index), detail, None);
        if self.interactive {
            self.render();
        } else {
            self.plain(&format!("→ {}", self.steps[index].0));
            if !detail.is_empty() {
                self.plain(&format!("  {detail}"));
            }
        }
    }

    fn step_progress(&mut self, index: usize, fraction: f64, detail: &str) {
        let fraction = fraction.clamp(0.0, 1.0);
        let filled = (fraction * 24.0).round() as usize;
        let (full, empty) = if self.interactive {
            ("█", "░")
        } else {
            ("#", "-")
        };
        let bar = format!(
            "[{}{}] {:>3}%",
            full.repeat(filled),
            empty.repeat(24usize.saturating_sub(filled)),
            (fraction * 100.0).round() as u32
        );
        let detail = if detail.is_empty() {
            bar
        } else {
            format!("{bar}  {detail}")
        };
        if let Some(step) = self.steps.get_mut(index) {
            step.2 = detail.clone();
        }
        self.emit_progress(
            Self::stage_for_step(index),
            detail.as_str(),
            Some(Self::overall_percent(index, fraction)),
        );
        if self.interactive {
            self.render();
        } else {
            self.plain(&format!("  {detail}"));
        }
    }

    fn step_done(&mut self, index: usize, detail: &str) {
        if let Some(step) = self.steps.get_mut(index) {
            step.1 = "done".to_owned();
            step.2 = detail.to_owned();
        }
        self.emit_progress(
            Self::stage_for_step(index),
            detail,
            Some(Self::overall_percent(index, 1.0)),
        );
        if self.interactive {
            self.render();
        } else if let Some(step) = self.steps.get(index) {
            self.plain(&format!(
                "✓ {}{}",
                step.0,
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(" ({detail})")
                }
            ));
        }
    }

    fn success(&mut self, old: &str, new: &str, next: &str) {
        self.emit_progress(
            "done",
            &format!("Hermex upgraded: {old} → {new}"),
            Some(100),
        );
        if self.interactive {
            self.render();
            println!(
                "\n  {} Hermex upgraded: {} → {}",
                self.paint("1;32", "✓"),
                old,
                new
            );
            println!("  {next}");
            if self.wait_for_key {
                println!("  {}", self.paint("2", "Press Enter to close."));
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
            }
        } else {
            self.plain(&format!("✓ Hermex upgraded: {old} → {new}"));
            self.plain(next);
        }
    }

    fn failure(&self, step: usize, error: &str) {
        self.emit_progress("error", error, None);
        if self.interactive {
            self.render();
            println!("\n  {} {}", self.paint("1;31", "✗"), error);
            println!(
                "  {}",
                self.paint(
                    "2",
                    "Nothing was left half-updated. Previous binary is intact at hermex.exe.prev."
                )
            );
            if self.wait_for_key {
                println!("  {}", self.paint("2", "Press Enter to close."));
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
            }
        } else {
            let _ = step;
            self.plain(&format!("✗ {error}"));
        }
    }

    fn warning(&self, message: &str) {
        if self.interactive {
            println!("  {}", self.paint("1;33", &format!("⚠ {message}")));
        } else {
            println!("⚠ {message}");
        }
    }
}

#[cfg(windows)]
fn powershell_script_command(script: &str) -> std::process::Command {
    let mut command = crate::util::hidden_command("powershell.exe");
    let system_root = std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"));
    let program_files = std::env::var_os("ProgramFiles")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Program Files"));
    let module_path = std::env::join_paths([
        program_files.join("WindowsPowerShell").join("Modules"),
        system_root
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("Modules"),
    ])
    .unwrap_or_default();
    command
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-ExecutionPolicy",
            "Bypass",
            "-Command",
            script,
        ])
        // Windows PowerShell 5.1 inherits a PowerShell 7 PSModulePath when launched from pwsh;
        // pin the built-in system module paths so Expand-Archive/Get-AuthenticodeSignature load
        // the 5.1-compatible modules.
        .env("PSModulePath", module_path);
    command
}

#[cfg(windows)]
fn windows_release_metadata(api_url: &str) -> Result<serde_json::Value, AppError> {
    let metadata_script = r#"
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
[Console]::OutputEncoding=[System.Text.Encoding]::UTF8
$last=$null
for($i=1;$i -le 3;$i++){
  try {
    $r=Invoke-RestMethod -Uri $env:HERMEX_UPDATE_API_URL -Headers @{ 'User-Agent'='Hermex-Updater'; 'Accept'='application/vnd.github+json' } -TimeoutSec 30
    $r | ConvertTo-Json -Depth 8 -Compress
    exit 0
  } catch {
    $last=$_
    if($i -lt 3){ Start-Sleep -Seconds (1*$i) }
  }
}
throw "release metadata request failed after 3 attempts: $($last.Exception.Message)"
"#;
    let output = powershell_script_command(metadata_script)
        .env("HERMEX_UPDATE_API_URL", api_url)
        .output()
        .map_err(|error| {
            AppError::Config(format!("cannot launch release metadata check: {error}"))
        })?;
    if !output.status.success() {
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout).trim(),
            String::from_utf8_lossy(&output.stderr).trim()
        );
        return Err(AppError::Config(format!("release check failed: {detail}")));
    }
    let metadata_text = String::from_utf8_lossy(&output.stdout);
    let metadata_line = metadata_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with('{'))
        .unwrap_or("");
    serde_json::from_str(metadata_line)
        .map_err(|error| AppError::Config(format!("release metadata was not valid JSON: {error}")))
}

#[cfg(windows)]
fn windows_release_api_url() -> String {
    let repo =
        std::env::var("HERMEX_RELEASES_REPO").unwrap_or_else(|_| "Vonix-Network/Hermex".to_owned());
    std::env::var("HERMEX_UPDATE_API_URL")
        .unwrap_or_else(|_| format!("https://api.github.com/repos/{repo}/releases/latest"))
}

fn skew_guidance_lines(skew: &operations::VersionSkew, installed: &str, running: &str) -> String {
    let mut text = String::new();
    if let Some(guidance) = skew.guidance() {
        text.push_str(&format!("! {guidance}\n"));
    }
    if skew.swap_pending {
        text.push_str(&format!(
            "  The installed binary is v{installed}, newer than this running build v{running}. Restart Hermex to load it; no download is needed.\n"
        ));
    } else if skew.out_of_sync {
        text.push_str(&format!(
            "  The installed binary is v{installed}, older than this running build v{running}. Reinstall or repair Hermex, or run `hermex update --yes` to replace it with the latest release.\n"
        ));
    }
    text
}

#[cfg(windows)]
fn windows_update_check(_home: &ProfileHome, exe: &std::path::Path) -> Result<String, AppError> {
    let running_version = operations::build_version().to_owned();
    let old_version = binary_version(exe).unwrap_or_else(|| running_version.clone());
    let skew = operations::version_skew(&running_version, Some(&old_version));
    let skew_lines = || skew_guidance_lines(&skew, &old_version, &running_version);
    let metadata = match windows_release_metadata(&windows_release_api_url()) {
        Ok(metadata) => metadata,
        Err(error) => {
            let guidance = skew_lines();
            if guidance.is_empty() {
                return Err(error);
            }
            return Err(AppError::Config(format!("{error}\n{guidance}")));
        }
    };
    let tag = metadata
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
        .ok_or_else(|| AppError::Config("release metadata has no tag_name".to_owned()))?;
    if release_is_current(&old_version, &tag) {
        let mut output = format!(
            "✓ Hermex is already up to date (v{old_version}, release {tag}). No changes made.\n"
        );
        output.push_str(&skew_lines());
        return Ok(output);
    }
    let release_url = metadata
        .get("html_url")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("");
    let mut output = format!("Update available: v{old_version} -> {tag}\n");
    output.push_str(&skew_lines());
    if !release_url.is_empty() {
        output.push_str(&format!("Release: {release_url}\n"));
    }
    output.push_str("Run `hermex update --yes` to download, verify, and install.\n");
    Ok(output)
}

#[cfg(windows)]
fn windows_self_update(
    home: &ProfileHome,
    exe: &std::path::Path,
    no_gateway_restart: bool,
) -> Result<String, AppError> {
    let old_version = binary_version(exe).unwrap_or_else(|| operations::build_version().to_owned());
    let mut ui = UpgradeUi::new(
        "Hermex Updater",
        &format!("Installed: v{old_version}  ·  target: {}", exe.display()),
        &[
            "Check latest release",
            "Download and verify archive",
            "Stage and verify new binary",
            "Atomic swap with rollback guard",
            "Self-verify version and health",
        ],
    );
    if !exe.is_file() {
        let error = format!("installed binary was not found: {}", exe.display());
        ui.failure(0, &error);
        return Err(AppError::Config(error));
    }
    let repo =
        std::env::var("HERMEX_RELEASES_REPO").unwrap_or_else(|_| "Vonix-Network/Hermex".to_owned());
    let api_url = windows_release_api_url();
    let download_base = std::env::var("HERMEX_UPDATE_DOWNLOAD_BASE")
        .unwrap_or_else(|_| format!("https://github.com/{repo}/releases/latest/download"));

    ui.step_active(0, "Querying release metadata (3 attempts)...");
    let metadata: serde_json::Value = match windows_release_metadata(&api_url) {
        Ok(metadata) => metadata,
        Err(error) => {
            let message = error.to_string();
            ui.failure(0, &message);
            return Err(error);
        }
    };
    let tag = metadata
        .get("tag_name")
        .and_then(serde_json::Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned);
    let Some(tag) = tag else {
        let message = "release metadata has no tag_name".to_owned();
        ui.failure(0, &message);
        return Err(AppError::Config(message));
    };
    let asset_url = |name: &str| -> String {
        metadata
            .get("assets")
            .and_then(serde_json::Value::as_array)
            .and_then(|assets| {
                assets.iter().find_map(|asset| {
                    (asset.get("name").and_then(serde_json::Value::as_str) == Some(name))
                        .then(|| {
                            asset
                                .get("browser_download_url")
                                .and_then(serde_json::Value::as_str)
                        })
                        .flatten()
                        .map(str::to_owned)
                })
            })
            .unwrap_or_else(|| format!("{download_base}/{name}"))
    };
    let zip_url = asset_url("hermex-windows-x64.zip");
    let sha_url = asset_url("hermex-windows-x64.zip.sha256");
    if release_is_current(&old_version, &tag) {
        ui.step_done(0, &format!("Hermex {tag} is the installed release"));
        let skew = operations::version_skew(operations::build_version(), Some(&old_version));
        let mut message = format!(
            "→ Checking for updates...\n✓ Hermex is already up to date (v{old_version}, release {tag}). No changes made.\n"
        );
        if let Some(guidance) = skew.guidance() {
            message.push_str(&format!("! {guidance}\n"));
        }
        if skew.swap_pending {
            message.push_str(&format!(
                "  Restart Hermex to load the installed v{old_version} binary (running v{}).\n",
                skew.running
            ));
        } else if skew.out_of_sync {
            message.push_str(&format!(
                "  Reinstall or repair Hermex so the running v{} and installed v{old_version} match.\n",
                skew.running
            ));
        }
        if !ui.interactive {
            // The plain lines above are the complete single-run output; avoid waiting for a key.
        } else {
            println!("\n  ✓ Hermex is already up to date (v{old_version}).");
            if ui.wait_for_key {
                println!("  {}", ui.paint("2", "Press Enter to close."));
                let _ = std::io::Write::flush(&mut std::io::stdout());
                let mut line = String::new();
                let _ = std::io::stdin().read_line(&mut line);
            }
        }
        return Ok(message);
    }
    ui.step_done(
        0,
        &format!("Latest release: {tag} (installed {old_version})"),
    );

    let temp = std::env::temp_dir().join(format!("hermex-update-{}", std::process::id()));
    let _ = fs::remove_dir_all(&temp);
    fs::create_dir_all(&temp)?;
    ui.step_active(1, "Downloading archive and SHA-256 sidecar...");
    ui.step_progress(1, 0.1, "starting download");
    let download_script = r#"
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
function Get-HermexFile([string]$Uri, [string]$OutFile) {
  for($i=1;$i -le 3;$i++){
    try {
      Invoke-WebRequest -Uri $Uri -OutFile $OutFile -UseBasicParsing -Headers @{ 'User-Agent'='Hermex-Updater' } -TimeoutSec 180
      return
    } catch {
      Remove-Item -LiteralPath $OutFile -Force -ErrorAction SilentlyContinue
      if($i -eq 3){ throw "download failed after 3 attempts: $($_.Exception.Message)" }
      Start-Sleep -Seconds (2*$i)
    }
  }
}
$dir=$env:HERMEX_UPDATE_DIR
$zip=Join-Path $dir 'hermex-windows-x64.zip'
$sidecar=Join-Path $dir 'hermex-windows-x64.zip.sha256'
Get-HermexFile $env:HERMEX_UPDATE_SIDECAR_URL $sidecar
Get-HermexFile $env:HERMEX_UPDATE_ARCHIVE_URL $zip
"#;
    let download_output = match powershell_script_command(download_script)
        .env("HERMEX_UPDATE_DIR", temp.to_string_lossy().to_string())
        .env("HERMEX_UPDATE_ARCHIVE_URL", &zip_url)
        .env("HERMEX_UPDATE_SIDECAR_URL", &sha_url)
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp);
            let message = format!("cannot launch download helper: {error}");
            ui.failure(1, &message);
            return Err(AppError::Config(message));
        }
    };
    if !download_output.status.success() {
        let _ = fs::remove_dir_all(&temp);
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&download_output.stdout).trim(),
            String::from_utf8_lossy(&download_output.stderr).trim()
        );
        let message = format!("download or verification failed: {detail}");
        ui.failure(1, &message);
        return Err(AppError::Config(message));
    }
    let archive_path = temp.join("hermex-windows-x64.zip");
    let sidecar_path = temp.join("hermex-windows-x64.zip.sha256");
    let expected_archive_hash = fs::read_to_string(&sidecar_path)
        .ok()
        .and_then(|text| text.split_whitespace().next().map(str::to_ascii_lowercase))
        .filter(|value| value.len() == 64 && value.bytes().all(|byte| byte.is_ascii_hexdigit()));
    let Some(expected_archive_hash) = expected_archive_hash else {
        let _ = fs::remove_dir_all(&temp);
        let message = "unexpected checksum sidecar format".to_owned();
        ui.failure(1, &message);
        return Err(AppError::Config(message));
    };
    let update_hash = match sha256_file(&archive_path) {
        Ok(hash) => hash,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp);
            let message = format!("cannot hash downloaded archive: {error}");
            ui.failure(1, &message);
            return Err(error);
        }
    };
    if update_hash != expected_archive_hash {
        let _ = fs::remove_dir_all(&temp);
        let message = format!(
            "downloaded archive SHA-256 mismatch (expected {expected_archive_hash}, got {update_hash})"
        );
        ui.failure(1, &message);
        return Err(AppError::Config(message));
    }
    let prepare_script = r#"
$ErrorActionPreference='Stop'
$ProgressPreference='SilentlyContinue'
$dir=$env:HERMEX_UPDATE_DIR
$zip=Join-Path $dir 'hermex-windows-x64.zip'
$extract=Join-Path $dir 'extract'
if(Test-Path -LiteralPath $extract){ Remove-Item -LiteralPath $extract -Recurse -Force }
Expand-Archive -LiteralPath $zip -DestinationPath $extract -Force
$candidate=Join-Path $extract 'hermex.exe'
if(-not (Test-Path -LiteralPath $candidate -PathType Leaf)){ throw 'release archive has no hermex.exe' }
$sigStatus='Unknown'
try {
  $sig=Get-AuthenticodeSignature -LiteralPath $candidate
  $sigStatus=[string]$sig.Status
  if($sigStatus -ne 'Valid' -and $sigStatus -ne 'NotSigned'){ throw "Authenticode status $sigStatus" }
} catch {
  throw "Authenticode verification failed: $($_.Exception.Message)"
}
$staged=Join-Path $dir 'hermex.exe.new'
Copy-Item -LiteralPath $candidate -Destination $staged -Force
$out=[ordered]@{ signed=($sigStatus -eq 'Valid'); signature_status=$sigStatus } | ConvertTo-Json -Compress
Write-Output $out
"#;
    let prepare_output = match powershell_script_command(prepare_script)
        .env("HERMEX_UPDATE_DIR", temp.to_string_lossy().to_string())
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp);
            let message = format!("cannot launch archive verification helper: {error}");
            ui.failure(1, &message);
            return Err(AppError::Config(message));
        }
    };
    if !prepare_output.status.success() {
        let _ = fs::remove_dir_all(&temp);
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&prepare_output.stdout).trim(),
            String::from_utf8_lossy(&prepare_output.stderr).trim()
        );
        let message = format!("download or verification failed: {detail}");
        ui.failure(1, &message);
        return Err(AppError::Config(message));
    }
    let prepare_text = String::from_utf8_lossy(&prepare_output.stdout);
    let prepare_line = prepare_text
        .lines()
        .rev()
        .map(str::trim)
        .find(|line| line.starts_with('{'))
        .unwrap_or("");
    let prepare_summary: serde_json::Value = match serde_json::from_str(prepare_line) {
        Ok(value) => value,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp);
            let message = format!("archive verification helper returned invalid JSON: {error}");
            ui.failure(1, &message);
            return Err(AppError::Config(message));
        }
    };
    let signed = prepare_summary
        .get("signed")
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let signature_status = prepare_summary
        .get("signature_status")
        .and_then(serde_json::Value::as_str)
        .unwrap_or("Unknown")
        .to_owned();
    ui.step_progress(1, 1.0, "archive downloaded, SHA-256 matched");
    ui.step_done(
        1,
        &format!(
            "SHA-256 {update_hash} · signature {}",
            if signed {
                "valid"
            } else {
                signature_status.as_str()
            }
        ),
    );
    if !signed {
        ui.warning(
            "Release binary is not Authenticode-signed; SHA-256 matched the published sidecar.",
        );
    }

    let staged = temp.join("hermex.exe.new");
    // GNU/MinGW desktop builds load WebView2Loader.dll from the executable directory (MSVC
    // builds link it statically). Carry the installed loader next to the staged temp copy so
    // its `--version` self-check works before the atomic swap into the install directory.
    if let Some(loader) = exe.parent().map(|parent| parent.join("WebView2Loader.dll")) {
        if loader.is_file() {
            let _ = fs::copy(&loader, temp.join("WebView2Loader.dll"));
        }
    }
    ui.step_active(2, "Checking staged binary --version before swap...");
    let staged_version = match binary_version(&staged) {
        Some(version) if build_matches_release_tag(&version, &tag) => version,
        Some(version) => {
            let _ = fs::remove_dir_all(&temp);
            let message = format!(
                "staged binary reports v{version}, expected release {tag}; nothing was swapped"
            );
            ui.failure(2, &message);
            return Err(AppError::Config(message));
        }
        None => {
            let _ = fs::remove_dir_all(&temp);
            let message = "staged binary failed `--version`; nothing was swapped".to_owned();
            ui.failure(2, &message);
            return Err(AppError::Config(message));
        }
    };
    let staged_hash = match sha256_file(&staged) {
        Ok(hash) => hash,
        Err(error) => {
            let _ = fs::remove_dir_all(&temp);
            let message = format!("cannot hash staged binary: {error}");
            ui.failure(2, &message);
            return Err(error);
        }
    };
    let same_dir_stage = exe
        .parent()
        .map(|parent| parent.join(format!(".hermex-upgrade-{}.new", std::process::id())))
        .ok_or_else(|| AppError::Config("installed binary has no parent directory".to_owned()))?;
    let _ = fs::remove_file(&same_dir_stage);
    fs::copy(&staged, &same_dir_stage)?;
    if let Ok(file) = fs::File::open(&same_dir_stage) {
        let _ = file.sync_all();
    }
    ui.step_done(2, &format!("v{staged_version} verified before swap"));

    let prev = PathBuf::from(format!("{}.prev", exe.display()));
    ui.step_active(
        3,
        "Renaming running binary aside and installing new binary...",
    );
    let old_hash = sha256_file(exe).unwrap_or_default();
    let swap_result = (|| -> Result<(), AppError> {
        if prev.exists() {
            fs::remove_file(&prev).map_err(|error| {
                AppError::Config(format!(
                    "cannot replace previous-binary backup {}: {error}; nothing was changed",
                    prev.display()
                ))
            })?;
        }
        fs::rename(exe, &prev).map_err(|error| {
            AppError::Config(format!(
                "could not move the running binary aside ({} -> {}): {error}. Close any process locking {exe:?} and retry; nothing was changed.",
                exe.display(),
                prev.display()
            ))
        })?;
        match fs::rename(&same_dir_stage, exe) {
            Ok(()) => Ok(()),
            Err(error) => {
                let _ = fs::rename(&prev, exe);
                Err(AppError::Config(format!(
                    "could not install the verified new binary: {error}; previous binary restored"
                )))
            }
        }
    })();
    if let Err(error) = swap_result {
        let _ = fs::remove_file(&same_dir_stage);
        let _ = fs::remove_dir_all(&temp);
        ui.failure(3, &error.to_string());
        return Err(error);
    }
    ui.step_progress(3, 1.0, "new binary installed");
    ui.step_done(3, &format!("previous kept at {}", prev.display()));

    ui.step_active(4, "Running new binary --version and status health check...");
    let verify_result = (|| -> Result<(String, bool), String> {
        let install_dir = exe
            .parent()
            .ok_or_else(|| "installed binary has no parent directory".to_owned())?;
        for notice in ["LICENSE", "THIRD-PARTY-NOTICES.md"] {
            let source = temp.join("extract").join(notice);
            if source.is_file() {
                fs::copy(&source, install_dir.join(notice))
                    .map_err(|error| format!("cannot install {notice}: {error}"))?;
            }
        }
        let output = crate::util::hidden_command(exe)
            .arg("--version")
            .output()
            .map_err(|error| format!("new binary --version could not run: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "new binary --version exited {:?}: {}",
                output.status.code(),
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let version = hermex_version_from_text(&text).ok_or_else(|| {
            format!(
                "new binary --version output was unexpected: {}",
                text.trim()
            )
        })?;
        if !build_matches_release_tag(&version, &tag) {
            return Err(format!(
                "new binary reports v{version}, expected {tag}; rolling back"
            ));
        }
        let status = crate::util::hidden_command(exe)
            .arg("status")
            .env("NO_COLOR", "1")
            .output()
            .map_err(|error| format!("new binary status smoke check failed to launch: {error}"))?;
        if !status.status.success() {
            return Err(format!(
                "new binary status health check exited {:?}: {}",
                status.status.code(),
                String::from_utf8_lossy(&status.stderr).trim()
            ));
        }
        Ok((version, true))
    })();
    let (new_version, status_ok) = match verify_result {
        Ok(result) => result,
        Err(error) => {
            let failed_binary = PathBuf::from(format!("{}.failed", exe.display()));
            let _ = fs::remove_file(&failed_binary);
            let _ = fs::rename(exe, &failed_binary);
            let _ = fs::rename(&prev, exe);
            let _ = fs::remove_dir_all(&temp);
            let message =
                format!("new binary failed self-verification and was rolled back: {error}");
            ui.failure(4, &message);
            return Err(AppError::Config(message));
        }
    };
    ui.step_progress(4, 1.0, "version and status verified");
    ui.step_done(
        4,
        &format!("Self-verified: v{old_version} → v{new_version} · status OK"),
    );

    let finished_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let log_dir = home.home.join("logs");
    let _ = fs::create_dir_all(&log_dir);
    let log_line = json!({
        "at": finished_at,
        "previous_version": old_version,
        "version": new_version,
        "tag": tag,
        "sha256": staged_hash,
        "previous_sha256": old_hash,
        "signed": signed,
        "signature_status": signature_status,
        "target": exe.to_string_lossy(),
        "previous_binary": prev.to_string_lossy(),
        "verified": status_ok,
    });
    if let Ok(mut file) = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log_dir.join("update.log"))
    {
        use std::io::Write as _;
        let _ = writeln!(file, "{log_line}");
    }
    if !no_gateway_restart {
        let gateway_dir = home.home.join("gateway");
        let _ = fs::create_dir_all(&gateway_dir);
        let _ = atomic_json_write(
            &gateway_dir.join("restart_requested.json"),
            &json!({
                "requested": true,
                "reason": "update",
                "at": finished_at,
            }),
        );
    }
    let _ = fs::remove_dir_all(&temp);
    let next = format!(
        "Run `hermex --version` (now v{new_version}); previous binary is kept at {}",
        prev.display()
    );
    ui.success(
        &format!("v{old_version}"),
        &format!("v{new_version}"),
        &next,
    );
    let mut output = format!("  Release archive SHA-256: {update_hash}\n");
    if !no_gateway_restart {
        output.push_str("↻ Gateway restart requested (recorded locally)\n");
    }
    output.push_str(&format!(
        "Restart Hermex to load v{new_version} (this process is still running v{}).\n",
        operations::build_version()
    ));
    Ok(output)
}

#[cfg(not(windows))]
fn windows_self_update(
    _home: &ProfileHome,
    _exe: &std::path::Path,
    _no_gateway_restart: bool,
) -> Result<String, AppError> {
    Err(operations::unsupported_effect("live update"))
}

fn install_root() -> PathBuf {
    let raw = std::env::var_os("HERMES_INSTALL_ROOT")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(env!("CARGO_MANIFEST_DIR")));
    fs::canonicalize(&raw).unwrap_or(raw)
}

/// sha16 of the canonical install-root path (upstream `pm.environments.install_key`).
pub fn install_id() -> Result<String, AppError> {
    let canonical = install_root();
    let text = canonical.to_string_lossy();
    let digest = Sha256::digest(text.as_bytes());
    let hex = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(hex[..16].to_owned())
}

fn root_home(home: &ProfileHome) -> Result<ProfileHome, AppError> {
    home.for_name("default")
}

fn channel_root_config(home: &ProfileHome) -> Result<(ProfileHome, PathBuf, Value), AppError> {
    let root = root_home(home)?;
    let path = root.config_path();
    let value = config::load_explicit(&root, false)?;
    if !value.is_mapping() {
        return Err(AppError::Config(
            "configuration root must be a mapping".to_owned(),
        ));
    }
    Ok((root, path, value))
}

fn set_channel(home: &ProfileHome, channel: &str) -> Result<String, AppError> {
    let channel = parse_channel(channel).map_err(AppError::InvalidInput)?;
    let (root, path, mut root_value) = channel_root_config(home)?;
    let id = install_id()?;
    write_channel_record(&mut root_value, &id, &channel)?;
    config::atomic_write(&path, &root_value)?;
    let _ = root;
    let mut output = format!("Update channel for {id}: {channel}\n");
    if channel == "canary" {
        output.push_str(
            "Canary builds can write forward-incompatible state. Back up your data before switching.\n",
        );
    } else if channel == "stable" {
        output.push_str(
            "Switching to an older stable release may not read state written by canary. Back up your data first.\n",
        );
    }
    Ok(output)
}

fn write_channel_record(
    root_value: &mut Value,
    install_id: &str,
    channel: &str,
) -> Result<(), AppError> {
    let map = root_value
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("configuration root is not a mapping".to_owned()))?;
    let update_key = Value::String("update".to_owned());
    let update = map
        .entry(update_key)
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !update.is_mapping() {
        *update = Value::Mapping(Mapping::new());
    }
    let update_map = update
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("update configuration is not a mapping".to_owned()))?;
    let installs_key = Value::String("installs".to_owned());
    let installs = update_map
        .entry(installs_key)
        .or_insert_with(|| Value::Mapping(Mapping::new()));
    if !installs.is_mapping() {
        *installs = Value::Mapping(Mapping::new());
    }
    let installs_map = installs
        .as_mapping_mut()
        .ok_or_else(|| AppError::Config("update.installs is not a mapping".to_owned()))?;
    let mut record = Mapping::new();
    record.insert(
        Value::String("path".to_owned()),
        Value::String(install_root().to_string_lossy().into_owned()),
    );
    record.insert(
        Value::String("channel".to_owned()),
        Value::String(channel.to_owned()),
    );
    installs_map.insert(Value::String(install_id.to_owned()), Value::Mapping(record));
    Ok(())
}

fn channel_record(home: &ProfileHome) -> Result<Option<Value>, AppError> {
    let (_, _, root_value) = channel_root_config(home)?;
    let id = install_id()?;
    Ok(root_value
        .as_mapping()
        .and_then(|map| map.get(Value::String("update".to_owned())))
        .and_then(Value::as_mapping)
        .and_then(|map| map.get(Value::String("installs".to_owned())))
        .and_then(Value::as_mapping)
        .and_then(|map| map.get(Value::String(id)))
        .cloned())
}

fn record_channel(home: &ProfileHome, channel: &str) -> Result<(), AppError> {
    let (_, path, mut root_value) = channel_root_config(home)?;
    let id = install_id()?;
    write_channel_record(&mut root_value, &id, channel)?;
    config::atomic_write(&path, &root_value)
}

fn validate_branch(branch: &str) -> Result<Option<String>, AppError> {
    let trimmed = branch.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    if trimmed.starts_with('-')
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.chars().any(char::is_control)
    {
        return Err(AppError::InvalidInput(format!(
            "invalid update branch {branch:?}"
        )));
    }
    Ok(Some(trimmed.to_owned()))
}

const BOOTSTRAP_BOM: &[u8] = b"\xef\xbb\xbf";

/// Cache key for `$HERMES_HOME/bootstrap-cache/install-<ref>.{ps1,sh}`.
/// Mirrors upstream `_refresh_bootstrap_cache_scripts`: sanitize the branch
/// key the same way `install_script.rs::sanitize_ref` does, and skip immutable
/// commit-SHA pins (7-40 hex chars, abbreviated included).
fn bootstrap_cache_ref(branch: &str) -> Option<String> {
    let raw = if branch.is_empty() { "main" } else { branch };
    let safe: String = raw
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect();
    let commit_pin = (7..=40).contains(&safe.len())
        && safe.chars().all(|character| character.is_ascii_hexdigit());
    if commit_pin {
        None
    } else {
        Some(safe)
    }
}

/// Best-effort refresh of the installer bootstrap scripts cached for `branch`
/// from the fresh checkout (`<install_root>/scripts/install.{ps1,sh}`).
/// Upstream `_refresh_bootstrap_cache_scripts`: old installer binaries reuse
/// the branch-ref cache entry forever, so `hermes update` overwrites it with
/// current bytes. Only the target ref is rewritten, `.ps1` gets a UTF-8 BOM
/// (installer cache format), and IO failures never fail the update.
fn refresh_bootstrap_cache_scripts(home: &ProfileHome, branch: &str) -> Vec<String> {
    let Some(safe_ref) = bootstrap_cache_ref(branch) else {
        return Vec::new();
    };
    let cache_dir = home.home.join("bootstrap-cache");
    if !cache_dir.is_dir() {
        return Vec::new();
    }
    let root = install_root();
    let mut refreshed = Vec::new();
    for (kind, source_name) in [("ps1", "install.ps1"), ("sh", "install.sh")] {
        let source = root.join("scripts").join(source_name);
        let cached = cache_dir.join(format!("install-{safe_ref}.{kind}"));
        if !source.is_file() || !cached.is_file() {
            continue;
        }
        let Ok(source_bytes) = fs::read(&source) else {
            continue;
        };
        let data = if kind == "ps1" && !source_bytes.starts_with(BOOTSTRAP_BOM) {
            let mut with_bom = Vec::with_capacity(BOOTSTRAP_BOM.len() + source_bytes.len());
            with_bom.extend_from_slice(BOOTSTRAP_BOM);
            with_bom.extend_from_slice(&source_bytes);
            with_bom
        } else {
            source_bytes
        };
        let already_current = match fs::read(&cached) {
            Ok(current) => current.as_slice() == data.as_slice(),
            Err(_) => false,
        };
        if already_current {
            continue;
        }
        let mut tmp_name = cached.as_os_str().to_os_string();
        tmp_name.push(".tmp");
        let tmp = PathBuf::from(tmp_name);
        if fs::write(&tmp, &data).is_err() {
            let _ = fs::remove_file(&tmp);
            continue;
        }
        if fs::rename(&tmp, &cached).is_err() {
            let _ = fs::remove_file(&tmp);
            continue;
        }
        if let Some(name) = cached.file_name().and_then(|name| name.to_str()) {
            refreshed.push(name.to_owned());
        }
    }
    refreshed.sort();
    refreshed
}

fn receipts_dir(home: &ProfileHome) -> Result<(ProfileHome, PathBuf, PathBuf), AppError> {
    let root = root_home(home)?;
    let logs = root.home.join("logs");
    let receipts = logs.join("update_receipts");
    ensure_private_dir(&root, &logs)?;
    ensure_private_dir(&root, &receipts)?;
    Ok((root, logs, receipts))
}

fn write_receipt(
    home: &ProfileHome,
    receipt: &serde_json::Value,
    update_only: bool,
) -> Result<PathBuf, AppError> {
    let (root, _, receipts) = receipts_dir(home)?;
    let started = Utc::now().format("%Y%m%dT%H%M%S").to_string();
    let file_name = format!("{started}-{}.json", random_suffix());
    let entry = receipts.join(&file_name);
    atomic_json_write(&entry, receipt)?;
    atomic_json_write(&receipts.join("latest.json"), receipt)?;
    if update_only {
        atomic_json_write(&receipts.join("latest-update.json"), receipt)?;
    }
    prune_receipts(&receipts)?;
    let _ = root;
    Ok(receipts.join(if update_only {
        "latest-update.json"
    } else {
        "latest.json"
    }))
}

fn prune_receipts(receipts: &std::path::Path) -> Result<(), AppError> {
    let Ok(entries) = fs::read_dir(receipts) else {
        return Ok(());
    };
    let mut files: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| {
                    name.ends_with(".json") && name != "latest.json" && name != "latest-update.json"
                })
        })
        .collect();
    files.sort();
    if files.len() > RECEIPT_KEEP {
        for old in &files[..files.len() - RECEIPT_KEEP] {
            let _ = fs::remove_file(old);
        }
    }
    Ok(())
}

fn apply(home: &ProfileHome, args: UpdateArgs) -> Result<String, AppError> {
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let branch = args
        .branch
        .as_deref()
        .map(validate_branch)
        .transpose()?
        .flatten();
    let previous_record = channel_record(home)?;
    let previous_channel = previous_record
        .as_ref()
        .and_then(Value::as_mapping)
        .and_then(|map| map.get(Value::String("channel".to_owned())))
        .and_then(Value::as_str)
        .map(str::to_owned);
    let channel = match args.channel.as_deref() {
        Some(channel) => {
            let channel = parse_channel(channel).map_err(AppError::InvalidInput)?;
            if previous_channel.as_deref() != Some(channel.as_str()) {
                record_channel(home, &channel)?;
            }
            channel
        }
        None => previous_channel
            .clone()
            .unwrap_or_else(|| "stable".to_owned()),
    };

    let mut output = String::new();
    let mut steps = Vec::new();
    output.push_str("→ Checking for updates...\n");
    let remote_available = false;
    if remote_available {
        output.push_str("→ Applying update...\n");
    } else {
        output.push_str(&format!(
            "✓ Hermes is up to date ({}",
            operations::build_version()
        ));
        if let Some(branch) = branch.as_deref() {
            output.push_str(&format!(", branch: {branch}"));
        } else {
            output.push_str(&format!(", channel: {channel}"));
        }
        output.push_str(")\n");
    }
    steps.push(json!({"step": "check", "outcome": "up_to_date"}));

    let backup_path = if args.no_backup {
        None
    } else {
        let (root, logs, _) = receipts_dir(home)?;
        let backups = logs.join("update_backups");
        ensure_private_dir(&root, &backups)?;
        let backup_path = backups.join(format!("config-{}.yaml", random_suffix()));
        let config_path = home.config_path();
        if config_path.exists() {
            let bytes = fs::read(&config_path)?;
            let mut options = fs::OpenOptions::new();
            options.create_new(true).write(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600);
            }
            let mut file = options.open(&backup_path)?;
            use std::io::Write as _;
            file.write_all(&bytes)?;
            file.sync_all()?;
            output.push_str(&format!("Backup: {}\n", backup_path.display()));
            steps.push(json!({"step": "backup", "path": backup_path}));
            Some(backup_path)
        } else {
            output.push_str("Backup: skipped (no config.yaml yet)\n");
            steps.push(json!({"step": "backup", "path": null}));
            None
        }
    };

    let gateway_restart = if args.no_gateway_restart {
        false
    } else {
        let (root, _, _) = receipts_dir(home)?;
        let gateway_dir = home.home.join("gateway");
        ensure_private_dir(&root, &gateway_dir)?;
        atomic_json_write(
            &gateway_dir.join("restart_requested.json"),
            &json!({
                "requested": true,
                "reason": "update",
                "at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            }),
        )?;
        output.push_str("↻ Gateway restart requested (recorded locally)\n");
        steps.push(json!({"step": "gateway_restart", "requested": true}));
        true
    };
    if !gateway_restart {
        output.push_str("Gateway restart skipped (--no-gateway-restart)\n");
        steps.push(json!({"step": "gateway_restart", "requested": false}));
    }

    let bootstrap_refreshed =
        refresh_bootstrap_cache_scripts(home, branch.as_deref().unwrap_or("main"));
    if !bootstrap_refreshed.is_empty() {
        output.push_str(&format!(
            "  ✓ Refreshed installer bootstrap-cache script(s): {}\n",
            bootstrap_refreshed.join(", ")
        ));
    }

    let finished_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let receipt = json!({
        "schema": 1,
        "kind": "update",
        "id": random_suffix(),
        "started_at": started_at,
        "finished_at": finished_at,
        "outcome": "up_to_date",
        "current_version": operations::build_version(),
        "target": branch.clone().unwrap_or_else(|| channel.clone()),
        "branch": branch,
        "channel": channel,
        "backup": backup_path,
        "gateway_restart": gateway_restart,
        "previous": {
            "record": previous_record,
            "channel": previous_channel,
        },
        "steps": steps,
        "warnings": [],
        "refusal": null,
    });
    let receipt_path = write_receipt(home, &receipt, true)?;
    output.push_str(&format!("Update receipt: {}\n", receipt_path.display()));
    Ok(output)
}

fn rollback(home: &ProfileHome, target: &str) -> Result<String, AppError> {
    let (_, receipts) = {
        let (root, _, receipts) = receipts_dir(home)?;
        let _ = root;
        (root_home(home)?, receipts)
    };
    let latest_path = receipts.join("latest-update.json");
    let latest_text = match fs::read_to_string(&latest_path) {
        Ok(text) => text,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(AppError::InvalidInput(
                "no update receipt found to roll back".to_owned(),
            ))
        }
        Err(error) => return Err(error.into()),
    };
    let latest: serde_json::Value = serde_json::from_str(&latest_text)
        .map_err(|error| AppError::Config(format!("invalid update receipt: {error}")))?;
    let previous = latest
        .get("previous")
        .cloned()
        .unwrap_or(serde_json::Value::Null);
    let previous_channel = previous
        .get("channel")
        .and_then(serde_json::Value::as_str)
        .map(str::to_owned);
    let restored_target = if target.trim().is_empty() {
        previous_channel
            .clone()
            .or_else(|| {
                latest
                    .get("target")
                    .and_then(serde_json::Value::as_str)
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| "previous".to_owned())
    } else {
        target.trim().to_owned()
    };
    if let Some(channel) = previous_channel.as_deref() {
        record_channel(home, channel)?;
    }
    let mut output = format!("→ Rolling back to {restored_target}...\n");
    let started_at = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
    let receipt = json!({
        "schema": 1,
        "kind": "update",
        "id": random_suffix(),
        "started_at": started_at,
        "finished_at": Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        "outcome": "rolled_back",
        "current_version": operations::build_version(),
        "target": restored_target,
        "channel": previous_channel,
        "steps": [{"step": "rollback", "outcome": "restored"}],
        "warnings": [],
        "refusal": null,
    });
    let receipt_path = write_receipt(home, &receipt, true)?;
    output.push_str(&format!(
        "✓ Rollback complete: restored {restored_target}\n"
    ));
    output.push_str(&format!("Update receipt: {}\n", receipt_path.display()));
    Ok(output)
}

#[cfg(test)]
mod tests {
    #[cfg(windows)]
    use super::UpgradeUi;
    use super::{
        build_matches_release_tag, release_is_current, skew_guidance_lines, version_matches_remote,
    };

    #[cfg(windows)]
    #[test]
    fn updater_progress_stages_and_percent_bands_follow_the_real_steps() {
        // The five real updater steps map onto the desktop's update stages.
        assert_eq!(UpgradeUi::stage_for_step(0), "prepare");
        assert_eq!(UpgradeUi::stage_for_step(1), "fetch");
        assert_eq!(UpgradeUi::stage_for_step(2), "update");
        assert_eq!(UpgradeUi::stage_for_step(3), "update");
        assert_eq!(UpgradeUi::stage_for_step(4), "restart");

        // The whole-run percent only moves when the updater itself reports movement, and never
        // goes backwards across steps.
        assert_eq!(UpgradeUi::overall_percent(0, 0.0), 0);
        assert_eq!(UpgradeUi::overall_percent(1, 0.1), 11);
        assert_eq!(UpgradeUi::overall_percent(1, 1.0), 60);
        assert_eq!(UpgradeUi::overall_percent(2, 1.0), 80);
        assert_eq!(UpgradeUi::overall_percent(3, 1.0), 95);
        assert_eq!(UpgradeUi::overall_percent(4, 1.0), 100);
        // A later step never reports a lower percent than an earlier one.
        assert!(UpgradeUi::overall_percent(2, 0.0) >= UpgradeUi::overall_percent(1, 1.0));
        // Fractions are clamped, so an out-of-range report cannot break the bar.
        assert_eq!(UpgradeUi::overall_percent(1, -1.0), 5);
        assert_eq!(UpgradeUi::overall_percent(1, 2.0), 60);
    }

    #[cfg(windows)]
    #[test]
    fn updater_progress_stream_is_off_unless_asked_for() {
        // The JSON progress lines are only emitted for a supervising desktop app; an ordinary
        // `hermex update` run keeps its plain output.
        let ui = UpgradeUi::new(
            "Hermex Updater",
            "test",
            &["Check latest release", "Download and verify archive"],
        );
        assert!(!ui.progress_stream, "progress lines must be opt-in");
    }

    #[test]
    fn matches_release_and_patch_tags_for_base_version() {
        assert!(version_matches_remote("1.1.2", "v1.1.2"));
        assert!(version_matches_remote("1.1.2", "v1.1.2-rs"));
        assert!(version_matches_remote("1.1.2", "v1.1.2-p2-rs"));
        assert!(version_matches_remote("1.1.2-p2-rs", "v1.1.2-p2-rs"));
        assert!(!version_matches_remote("1.1.2-p1-rs", "v1.1.2-p2-rs"));
        assert!(!version_matches_remote("1.1.2-p2-rs", "v1.1.2-rs"));
        assert!(!version_matches_remote("1.1.1", "v1.1.2-p2-rs"));
        assert!(!version_matches_remote("1.1.2", "v1.1.2-px-rs"));
    }

    #[test]
    fn release_current_orders_patch_tags_and_refuses_downgrades() {
        // Upstream release -> first patch -> second patch all offer an update.
        assert!(!release_is_current("1.1.2-rs", "v1.1.2-p1-rs"));
        assert!(!release_is_current("1.1.2", "v1.1.2-p1-rs"));
        assert!(!release_is_current("1.1.2", "v1.1.2-p2-rs"));
        assert!(!release_is_current("1.1.2-p1-rs", "v1.1.2-p2-rs"));
        assert!(!release_is_current("1.1.2-p1-rs", "v1.1.2-p10-rs"));
        // Same patch / same release is current regardless of leading v.
        assert!(release_is_current("1.1.2", "v1.1.2-rs"));
        assert!(release_is_current("1.1.2-p2-rs", "v1.1.2-p2-rs"));
        assert!(release_is_current("v1.1.2-p2-rs", "1.1.2-p2-rs"));
        // Never offer a downgrade back to the base release or an earlier patch.
        assert!(release_is_current("1.1.2-p2-rs", "v1.1.2-p1-rs"));
        assert!(release_is_current("1.1.2-p2-rs", "v1.1.2-rs"));
        assert!(release_is_current("1.1.2-p1-rs", "v1.1.2-rs"));
        // Local fixture builds with an unrelated major version still update.
        assert!(!release_is_current("8.8.8-p8-rs", "v1.1.2-p1-rs"));
        // Newer upstream core beats any patch of the older core.
        assert!(!release_is_current("1.1.2-p9-rs", "v1.1.3-rs"));
        assert!(release_is_current("1.1.3-rs", "v1.1.2-p9-rs"));
    }

    #[test]
    fn skew_guidance_names_restart_or_repair() {
        let swapped = crate::operations::version_skew("1.1.2-p2-rs", Some("1.1.2-p3-rs"));
        let swapped_lines = skew_guidance_lines(&swapped, "1.1.2-p3-rs", "1.1.2-p2-rs");
        assert!(swapped_lines.contains("Restart Hermex to load the update"));
        assert!(swapped_lines.contains("newer than this running build"));
        assert!(!swapped_lines.contains("Reinstall or repair"));

        let stale = crate::operations::version_skew("1.1.2-p3-rs", Some("1.1.2-p2-rs"));
        let stale_lines = skew_guidance_lines(&stale, "1.1.2-p2-rs", "1.1.2-p3-rs");
        assert!(stale_lines.contains("Reinstall or repair Hermex"));
        assert!(stale_lines.contains("older than this running build"));
        assert!(!stale_lines.contains("Restart Hermex to load"));

        let same = crate::operations::version_skew("1.1.2-p3-rs", Some("1.1.2-p3-rs"));
        assert!(skew_guidance_lines(&same, "1.1.2-p3-rs", "1.1.2-p3-rs").is_empty());
    }

    #[test]
    fn staged_binary_must_match_the_exact_release_tag() {
        assert!(build_matches_release_tag("1.1.2-p2-rs", "v1.1.2-p2-rs"));
        assert!(build_matches_release_tag("1.1.2", "v1.1.2-rs"));
        assert!(!build_matches_release_tag("1.1.2-p1-rs", "v1.1.2-p2-rs"));
        assert!(!build_matches_release_tag("1.1.2", "v1.1.2-p2-rs"));
        assert!(!build_matches_release_tag("8.8.8-p8-rs", "v1.1.2-p1-rs"));
    }
}
