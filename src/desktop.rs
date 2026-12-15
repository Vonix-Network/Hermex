//! Desktop launcher (`hermes desktop` / `hermes gui`) and pure desktop-shell
//! helpers ported from the pinned oracle's Electron main process:
//! `apps/desktop/electron/window-state.ts` and `deep-link-protocol.ts`.
//!
//! Thin parity: the build/launch orchestration and environment bridge are
//! ported; the Electron renderer itself remains the upstream app when its
//! source tree is present.

use crate::cli::DesktopArgs;
use crate::error::AppError;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::Command;

pub const MIN_WIDTH: f64 = 400.0;
pub const MIN_HEIGHT: f64 = 620.0;
pub const MIN_VISIBLE: f64 = 48.0;
pub const RECOVERED_WINDOW_RATIO: f64 = 0.8;
pub const LEGACY_EXACT_MATCH_TOLERANCE: f64 = 2.0;

#[derive(Clone, Debug, PartialEq)]
pub struct WindowState {
    pub width: f64,
    pub height: f64,
    pub x: Option<f64>,
    pub y: Option<f64>,
    pub is_maximized: bool,
    pub bounds_captured_fullscreen: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Rectangle {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WorkArea {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub work_area: WorkArea,
    pub bounds: Option<WorkArea>,
}

fn finite_number(value: &Value) -> Option<f64> {
    value.as_f64().filter(|number| number.is_finite())
}

/// `sanitizeWindowState`: `None` unless both `width` and `height` are finite.
pub fn sanitize_window_state(raw: &Value) -> Option<WindowState> {
    let width = finite_number(raw.get("width").unwrap_or(&Value::Null))?;
    let height = finite_number(raw.get("height").unwrap_or(&Value::Null))?;
    let state = WindowState {
        width: width.max(MIN_WIDTH).round(),
        height: height.max(MIN_HEIGHT).round(),
        x: None,
        y: None,
        is_maximized: raw.get("isMaximized").and_then(Value::as_bool) == Some(true),
        bounds_captured_fullscreen: raw.get("boundsCapturedFullScreen").and_then(Value::as_bool)
            == Some(true),
    };
    let x = finite_number(raw.get("x").unwrap_or(&Value::Null));
    let y = finite_number(raw.get("y").unwrap_or(&Value::Null));
    match (x, y) {
        (Some(x), Some(y)) => Some(WindowState {
            x: Some(x.round()),
            y: Some(y.round()),
            ..state
        }),
        _ => Some(state),
    }
}

impl From<WorkArea> for Rectangle {
    fn from(area: WorkArea) -> Self {
        Self {
            x: area.x,
            y: area.y,
            width: area.width,
            height: area.height,
        }
    }
}

fn overlap(bounds: Rectangle, other: impl Into<Rectangle>) -> (f64, f64) {
    let other = other.into();
    let x = (bounds.x + bounds.width).min(other.x + other.width) - bounds.x.max(other.x);
    let y = (bounds.y + bounds.height).min(other.y + other.height) - bounds.y.max(other.y);
    (x, y)
}

pub fn matching_work_area(
    bounds: Rectangle,
    displays: &[DisplayInfo],
    min_visible: f64,
) -> Option<WorkArea> {
    let mut best: Option<(f64, WorkArea)> = None;
    for display in displays {
        let work = display.work_area;
        let (x, y) = overlap(bounds, work);
        if x < min_visible || y < min_visible {
            continue;
        }
        let area = x * y;
        if best.as_ref().is_none_or(|(best_area, _)| area > *best_area) {
            best = Some((area, work));
        }
    }
    best.map(|(_, work)| work)
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum WindowSizeMode {
    Normal,
    Onboarding,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct WindowSizeSpec {
    pub share_width: f64,
    pub share_height: f64,
    pub min_width: f64,
    pub min_height: f64,
    pub max_width: f64,
    pub max_height: f64,
}

pub const WINDOW_SIZES: [(WindowSizeMode, WindowSizeSpec); 2] = [
    (
        WindowSizeMode::Normal,
        WindowSizeSpec {
            share_width: 0.88,
            share_height: 0.88,
            min_width: 1280.0,
            min_height: 820.0,
            max_width: 1760.0,
            max_height: 1100.0,
        },
    ),
    (
        WindowSizeMode::Onboarding,
        WindowSizeSpec {
            share_width: 0.5,
            share_height: 0.85,
            min_width: 760.0,
            min_height: 760.0,
            max_width: 960.0,
            max_height: 1000.0,
        },
    ),
];

pub fn window_size(mode: WindowSizeMode, work_area: WorkArea) -> (f64, f64) {
    let spec = WINDOW_SIZES
        .iter()
        .find(|(candidate, _)| *candidate == mode)
        .map(|(_, spec)| *spec)
        .unwrap_or(WINDOW_SIZES[0].1);
    let width = (work_area.width * spec.share_width)
        .round()
        .clamp(spec.min_width, spec.max_width)
        .min(work_area.width);
    let height = (work_area.height * spec.share_height)
        .round()
        .clamp(spec.min_height, spec.max_height)
        .min(work_area.height);
    (width, height)
}

fn exact_match(state: &WindowState, candidate: WorkArea) -> bool {
    let tolerance = LEGACY_EXACT_MATCH_TOLERANCE;
    (state.x.unwrap_or_default() - candidate.x).abs() <= tolerance
        && (state.y.unwrap_or_default() - candidate.y).abs() <= tolerance
        && (state.width - candidate.width).abs() <= tolerance
        && (state.height - candidate.height).abs() <= tolerance
}

pub fn stale_fullscreen_work_area(
    state: &WindowState,
    displays: &[DisplayInfo],
) -> Option<WorkArea> {
    if state.is_maximized {
        return None;
    }
    let (x, y) = (state.x?, state.y?);
    if state.bounds_captured_fullscreen {
        return displays
            .iter()
            .find(|display| {
                let area = display.work_area;
                let (dx, dy) = overlap(
                    Rectangle {
                        x,
                        y,
                        width: state.width,
                        height: state.height,
                    },
                    area,
                );
                dx > 0.0 && dy > 0.0
            })
            .map(|display| display.work_area);
    }
    for display in displays {
        for candidate in [Some(display.work_area), display.bounds] {
            if let Some(candidate) = candidate {
                if exact_match(state, candidate) {
                    return Some(display.work_area);
                }
            }
        }
    }
    None
}

pub fn compute_window_options(
    state: &WindowState,
    displays: &[DisplayInfo],
    platform: &str,
) -> Value {
    let mut width = state.width;
    let mut height = state.height;
    let cap_width = displays
        .iter()
        .map(|display| display.work_area.width)
        .fold(0.0, f64::max);
    let cap_height = displays
        .iter()
        .map(|display| display.work_area.height)
        .fold(0.0, f64::max);
    if cap_width > 0.0 && cap_height > 0.0 {
        width = width.clamp(MIN_WIDTH, cap_width);
        height = height.clamp(MIN_HEIGHT, cap_height);
    }
    if platform == "win32" {
        if let Some(work) = stale_fullscreen_work_area(state, displays) {
            width = (work.width * RECOVERED_WINDOW_RATIO)
                .round()
                .clamp(MIN_WIDTH, work.width);
            height = (work.height * RECOVERED_WINDOW_RATIO)
                .round()
                .clamp(MIN_HEIGHT, work.height);
            return json!({"width": width, "height": height});
        }
    }
    let mut x = None;
    let mut y = None;
    if let (Some(state_x), Some(state_y)) = (state.x, state.y) {
        if let Some(work) = matching_work_area(
            Rectangle {
                x: state_x,
                y: state_y,
                width,
                height,
            },
            displays,
            MIN_VISIBLE,
        ) {
            width = width.clamp(MIN_WIDTH, work.width);
            height = height.clamp(MIN_HEIGHT, work.height);
            x = Some((state_x).clamp(work.x, work.x + work.width - width));
            y = Some((state_y).clamp(work.y, work.y + work.height - height));
        }
    }
    let mut options = json!({"width": width, "height": height});
    if let Some(x) = x {
        options["x"] = json!(x);
    }
    if let Some(y) = y {
        options["y"] = json!(y);
    }
    options
}

pub const GEOMETRY_EVENTS: [&str; 2] = ["move", "resize"];

/// Trailing-edge debounce with an explicit `flush`, matching the oracle's
/// `debounce(fn, delayMs)` helper.
pub struct Debouncer<F: FnMut()> {
    delay: std::time::Duration,
    callback: F,
    pending: bool,
    last_call: Option<std::time::Instant>,
}

impl<F: FnMut()> Debouncer<F> {
    pub fn new(delay: std::time::Duration, callback: F) -> Self {
        Self {
            delay,
            callback,
            pending: false,
            last_call: None,
        }
    }

    pub fn trigger(&mut self, now: std::time::Instant) {
        self.pending = true;
        self.last_call = Some(now);
    }

    pub fn tick(&mut self, now: std::time::Instant) {
        if self.pending
            && self
                .last_call
                .is_some_and(|last| now.duration_since(last) >= self.delay)
        {
            self.pending = false;
            (self.callback)();
        }
    }

    pub fn flush(&mut self) {
        if self.pending {
            self.pending = false;
            (self.callback)();
        }
    }
}

/// Minimal RFC-3986 URL scheme/authority parser for the `hermes://launch`
/// deep link. Checked on the raw URL before path decoding, matching the
/// oracle's note that a malformed tail cannot stop the launch.
fn parse_url_parts(raw: &str) -> Option<(String, String)> {
    let trimmed = raw.trim();
    let (scheme, rest) = trimmed.split_once("://")?;
    if scheme.is_empty()
        || !scheme
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
        return None;
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let hostname = host.split(':').next().unwrap_or_default();
    Some((scheme.to_ascii_lowercase(), hostname.to_ascii_lowercase()))
}

pub fn handle_launch_deep_link<F: FnOnce()>(
    url: &str,
    schemes: &[String],
    window_ready: bool,
    activate: F,
) -> bool {
    let Some((scheme, hostname)) = parse_url_parts(url) else {
        return false;
    };
    if !schemes.iter().any(|allowed| allowed == &scheme) || hostname != "launch" {
        return false;
    }
    if window_ready {
        activate();
    }
    true
}

/// The first `<scheme>://` URL in a launch's argv, if any.
pub fn extract_deep_link(argv: &[String], schemes: &[String]) -> Option<String> {
    argv.iter()
        .find(|arg| {
            schemes
                .iter()
                .any(|scheme| arg.starts_with(&format!("{scheme}://")))
        })
        .cloned()
}

/// `registerDeepLinkProtocol`: returns the registered `(protocol, args)` list;
/// empty when `HERMES_DESKTOP_SKIP_PROTOCOL_REGISTRATION=1`.
pub fn deep_link_registration_args(
    schemes: &[String],
    default_app: bool,
    argv: &[String],
    resolve: impl Fn(&str) -> String,
) -> Vec<(String, Vec<String>)> {
    if std::env::var("HERMES_DESKTOP_SKIP_PROTOCOL_REGISTRATION").as_deref() == Ok("1") {
        return Vec::new();
    }
    let args = if default_app && argv.len() >= 2 {
        vec![resolve(&argv[1])]
    } else {
        Vec::new()
    };
    schemes
        .iter()
        .map(|scheme| (scheme.clone(), args.clone()))
        .collect()
}

fn project_root() -> PathBuf {
    if let Some(root) = std::env::var_os("HERMES_ROOT").filter(|value| !value.is_empty()) {
        return PathBuf::from(root);
    }
    if let Some(root) =
        std::env::var_os("HERMES_DESKTOP_HERMES_ROOT").filter(|value| !value.is_empty())
    {
        return PathBuf::from(root);
    }
    if let Ok(cwd) = std::env::current_dir() {
        for ancestor in cwd.ancestors().take(6) {
            if ancestor.join("apps/desktop/package.json").is_file() {
                return ancestor.to_path_buf();
            }
        }
        return cwd;
    }
    PathBuf::from(".")
}

/// `_desktop_launch_env` + `_desktop_launch_options`: bridge `desktop.*`
/// config and launcher flags to the env vars Electron reads. Explicit
/// environment variables win over config.
pub fn desktop_launch_env(
    args: &DesktopArgs,
    config: &Value,
    base: &[(String, String)],
) -> Vec<(String, String)> {
    let mut env: Vec<(String, String)> = base.to_vec();
    let set = |env: &mut Vec<(String, String)>, key: &str, value: String| {
        if let Some(existing) = env.iter_mut().find(|(name, _)| name == key) {
            existing.1 = value;
        } else {
            env.push((key.to_owned(), value));
        }
    };
    let has = |env: &[(String, String)], key: &str| env.iter().any(|(name, _)| name == key);
    if args.fake_boot {
        set(&mut env, "HERMES_DESKTOP_BOOT_FAKE", "1".to_owned());
    }
    if args.ignore_existing {
        set(&mut env, "HERMES_DESKTOP_IGNORE_EXISTING", "1".to_owned());
    }
    if let Some(root) = &args.hermes_root {
        let resolved = expand_home(root);
        let resolved = std::fs::canonicalize(&resolved).unwrap_or(resolved);
        set(
            &mut env,
            "HERMES_DESKTOP_HERMES_ROOT",
            resolved.to_string_lossy().into_owned(),
        );
    }
    let cwd = match &args.cwd {
        Some(cwd) => {
            let expanded = expand_home(cwd);
            std::fs::canonicalize(&expanded).unwrap_or(expanded)
        }
        None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
    };
    set(
        &mut env,
        "HERMES_DESKTOP_CWD",
        cwd.to_string_lossy().into_owned(),
    );
    let desktop_cfg = config.get("desktop");
    let disable_gpu = desktop_cfg
        .and_then(|value| value.get("disable_gpu"))
        .map(|value| match value {
            Value::Bool(true) => "1",
            Value::Bool(false) => "0",
            Value::String(text) => match text.trim().to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => "1",
                "0" | "false" | "no" | "off" => "0",
                _ => "auto",
            },
            _ => "auto",
        })
        .unwrap_or("auto");
    if disable_gpu != "auto" && !has(&env, "HERMES_DESKTOP_DISABLE_GPU") {
        set(
            &mut env,
            "HERMES_DESKTOP_DISABLE_GPU",
            disable_gpu.to_owned(),
        );
    }
    let ozone = desktop_cfg
        .and_then(|value| value.get("ozone_platform_hint"))
        .and_then(Value::as_str)
        .map(|text| text.trim().to_ascii_lowercase())
        .filter(|text| matches!(text.as_str(), "x11" | "wayland"))
        .unwrap_or_else(|| "auto".to_owned());
    if ozone != "auto" && !has(&env, "ELECTRON_OZONE_PLATFORM_HINT") {
        set(&mut env, "ELECTRON_OZONE_PLATFORM_HINT", ozone);
    }
    let renderer_accessibility =
        match desktop_cfg.and_then(|value| value.get("renderer_accessibility")) {
            Some(Value::Bool(value)) => *value,
            Some(Value::Number(number)) => number.as_f64().unwrap_or(1.0) != 0.0,
            Some(Value::String(text)) => !matches!(
                text.trim().to_ascii_lowercase().as_str(),
                "0" | "false" | "no" | "off"
            ),
            _ => true,
        };
    if !renderer_accessibility && !has(&env, "HERMES_DESKTOP_RENDERER_ACCESSIBILITY") {
        set(
            &mut env,
            "HERMES_DESKTOP_RENDERER_ACCESSIBILITY",
            "0".to_owned(),
        );
    }
    env
}

fn expand_home(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        if let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(raw)
}

fn electron_flags(config: &Value) -> Vec<String> {
    match config
        .get("desktop")
        .and_then(|desktop| desktop.get("electron_flags"))
    {
        Some(Value::String(text)) => text.split_whitespace().map(str::to_owned).collect(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(Value::as_str)
            .map(str::trim)
            .filter(|item| !item.is_empty())
            .map(str::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

fn packaged_executable(desktop_dir: &Path) -> Option<PathBuf> {
    let release = desktop_dir.join("release");
    let candidates = [
        release.join("linux-unpacked").join("hermes"),
        release.join("linux-unpacked").join("Hermes"),
        release.join("linux-arm64-unpacked").join("hermes"),
        release.join("linux-arm64-unpacked").join("Hermes"),
        release.join("win-unpacked").join("Hermes.exe"),
        release.join("win-ia32-unpacked").join("Hermes.exe"),
        release.join("win-arm64-unpacked").join("Hermes.exe"),
    ];
    let mut existing: Vec<PathBuf> = candidates
        .into_iter()
        .filter(|path| path.exists())
        .collect();
    existing.sort_by_key(|path| {
        std::fs::metadata(path)
            .and_then(|metadata| metadata.modified())
            .ok()
    });
    existing.pop()
}

fn run_build(desktop_dir: &Path, source_mode: bool) -> Result<(), AppError> {
    let mut command = Command::new("pnpm");
    if source_mode {
        command.args(["run", "build"]);
    } else {
        command.args(["run", "pack"]);
    }
    let status = command
        .current_dir(desktop_dir)
        .status()
        .map_err(|error| AppError::OracleFailure(format!("✗ Desktop GUI build failed: {error}")))?;
    if !status.success() {
        return Err(AppError::OracleFailure(format!(
            "✗ Desktop GUI build failed: pnpm exited with {}",
            status.code().unwrap_or(1)
        )));
    }
    Ok(())
}

pub fn desktop_command(
    home: &crate::home::ProfileHome,
    args: &DesktopArgs,
) -> Result<String, AppError> {
    let root = project_root();
    let desktop_dir = root.join("apps").join("desktop");
    if !desktop_dir.join("package.json").exists() {
        return Err(AppError::OracleFailure(format!(
            "Desktop GUI source not found at: {}\n",
            desktop_dir.display()
        )));
    }
    let config: Value = crate::config::load(home, false)
        .ok()
        .and_then(|yaml| serde_json::to_value(yaml).ok())
        .unwrap_or_else(|| json!({}));
    let base: Vec<(String, String)> = std::env::vars().collect();
    let env = desktop_launch_env(args, &config, &base);

    let source_mode = args.source;
    if args.skip_build {
        if source_mode {
            if !desktop_dir.join("dist").join("index.html").exists() {
                return Err(AppError::OracleFailure(format!(
                    "✗ --skip-build --source was passed but no desktop dist found at: {}\n  Pre-build first:  cd apps/desktop && pnpm run build\n  Or drop --skip-build to install dependencies and build automatically.",
                    desktop_dir.join("dist").display()
                )));
            }
        } else if packaged_executable(&desktop_dir).is_none() {
            return Err(AppError::OracleFailure(format!(
                "✗ --skip-build was passed but no packaged desktop app was found at: {}\n  Pre-build first:  cd apps/desktop && pnpm run pack\n  Or drop --skip-build to package automatically.",
                desktop_dir.join("release").display()
            )));
        }
    }
    if !args.skip_build {
        run_build(&desktop_dir, source_mode)?;
    }
    if args.build_only {
        if source_mode {
            if !desktop_dir.join("dist").join("index.html").exists() {
                return Err(AppError::OracleFailure(format!(
                    "✗ --build-only --source produced no dist at: {}\n",
                    desktop_dir.join("dist").display()
                )));
            }
            return Ok(format!(
                "✓ Desktop source build ready at {} (not launching; --build-only)\n",
                desktop_dir.join("dist").display()
            ));
        }
        let Some(app) = packaged_executable(&desktop_dir) else {
            return Err(AppError::OracleFailure(
                "✗ --build-only produced no launchable app at: apps/desktop/release\n  Expected an unpacked Electron app for the current OS.\n".to_owned(),
            ));
        };
        return Ok(format!(
            "✓ Desktop packaged app ready: {} (not launching; --build-only)\n",
            app.display()
        ));
    }
    let mut command = if source_mode {
        let electron = desktop_dir.join("node_modules").join("electron");
        let path_file = electron.join("path.txt");
        let binary = std::fs::read_to_string(&path_file)
            .map(|text| text.trim().trim_start_matches('\u{feff}').to_owned())
            .ok()
            .map(|binary| electron.join("dist").join(binary))
            .filter(|path| path.is_file());
        match binary {
            Some(binary) => {
                let mut command = Command::new(binary);
                command.arg(".");
                command
            }
            None => {
                return Err(AppError::OracleFailure(format!(
                    "✗ Prepared Electron runtime is missing: {}\n  From the project root, run: node scripts/build/electron-runtime.mjs --source .\n",
                    path_file.display()
                )));
            }
        }
    } else {
        let Some(app) = packaged_executable(&desktop_dir) else {
            return Err(AppError::OracleFailure(
                "✗ Desktop package build completed but no launchable app was found at: apps/desktop/release\n  Expected an unpacked Electron app for the current OS.\n".to_owned(),
            ));
        };
        let mut command = Command::new(app);
        command.args(electron_flags(&config));
        command
    };
    if args.local {
        command.arg("--local");
    }
    if args.close_preview {
        command.arg("--close-preview");
    }
    for (key, value) in &env {
        command.env(key, value);
    }
    let status = command
        .current_dir(&desktop_dir)
        .status()
        .map_err(|error| AppError::OracleFailure(format!("✗ Desktop launch failed: {error}")))?;
    if status.success() {
        Ok(String::new())
    } else {
        Err(AppError::OracleFailure(format!(
            "✗ Desktop exited with {}",
            status.code().unwrap_or(1)
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn displays() -> Vec<DisplayInfo> {
        vec![DisplayInfo {
            work_area: WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1040.0,
            },
            bounds: Some(WorkArea {
                x: 0.0,
                y: 0.0,
                width: 1920.0,
                height: 1080.0,
            }),
        }]
    }

    #[test]
    fn sanitize_rounds_and_clamps() {
        let state = sanitize_window_state(&json!({
            "width": 100.2, "height": 629.6, "x": 10.4, "y": 20.6, "isMaximized": true
        }))
        .unwrap();
        assert_eq!(state.width, 400.0);
        assert_eq!(state.height, 630.0);
        assert_eq!(state.x, Some(10.0));
        assert_eq!(state.y, Some(21.0));
        assert!(state.is_maximized);
        let missing = sanitize_window_state(&json!({"width": 900, "height": 700, "x": 5})).unwrap();
        assert_eq!(missing.x, None);
        assert_eq!(missing.y, None);
        assert!(sanitize_window_state(&json!({"width": "x", "height": 700})).is_none());
    }

    #[test]
    fn window_size_matches_specs() {
        let work = displays()[0].work_area;
        assert_eq!(window_size(WindowSizeMode::Normal, work), (1690.0, 915.0));
        assert_eq!(
            window_size(WindowSizeMode::Onboarding, work),
            (960.0, 884.0)
        );
    }

    #[test]
    fn offscreen_window_drops_position() {
        let state = sanitize_window_state(&json!({
            "width": 1200, "height": 800, "x": 5000, "y": 5000
        }))
        .unwrap();
        let options = compute_window_options(&state, &displays(), "linux");
        assert_eq!(options["width"], json!(1200.0));
        assert_eq!(options["height"], json!(800.0));
        assert!(options.get("x").is_none());
    }

    #[test]
    fn legacy_fullscreen_recovers_with_ratio_on_win32() {
        let state = sanitize_window_state(&json!({
            "width": 1920, "height": 1040, "x": 0, "y": 0, "isMaximized": false
        }))
        .unwrap();
        let options = compute_window_options(&state, &displays(), "win32");
        assert_eq!(options["width"], json!(1536.0));
        assert_eq!(options["height"], json!(832.0));
        assert!(options.get("x").is_none());
    }

    #[test]
    fn deep_link_matches_scheme_and_launch_host() {
        let schemes = vec!["hermes".to_owned()];
        let mut activated = 0;
        assert!(handle_launch_deep_link(
            "hermes://launch",
            &schemes,
            true,
            || activated += 1
        ));
        assert_eq!(activated, 1);
        assert!(!handle_launch_deep_link(
            "other://launch",
            &schemes,
            true,
            || activated += 1
        ));
        assert!(!handle_launch_deep_link(
            "hermes://open/launch",
            &schemes,
            true,
            || activated += 1
        ));
        let argv = vec![
            "hermes".to_owned(),
            "--flag".to_owned(),
            "hermes://launch?profile=x".to_owned(),
        ];
        assert_eq!(
            extract_deep_link(&argv, &schemes).as_deref(),
            Some("hermes://launch?profile=x")
        );
    }

    #[test]
    fn debouncer_trailing_edge_and_flush() {
        let count = std::cell::Cell::new(0);
        let mut debouncer = Debouncer::new(std::time::Duration::from_millis(50), || {
            count.set(count.get() + 1)
        });
        let start = std::time::Instant::now();
        debouncer.trigger(start);
        debouncer.tick(start + std::time::Duration::from_millis(10));
        assert_eq!(count.get(), 0);
        debouncer.tick(start + std::time::Duration::from_millis(60));
        assert_eq!(count.get(), 1);
        debouncer.trigger(start + std::time::Duration::from_millis(70));
        debouncer.flush();
        assert_eq!(count.get(), 2);
    }
}
