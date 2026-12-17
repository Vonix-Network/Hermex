//! Desktop-bridge tools (`desktop_ui` toolset plus `computer_use`).
//!
//! Ported from the pinned oracle's callback/emitter handlers
//! (`tools/annotate_preview_tool.py`, `tools/close_terminal_tool.py`,
//! `tools/preview_tool.py` + `open_preview_tool.py` + `read_preview_tool.py`,
//! `tools/drive_preview_tool.py`, `tools/focus_pane_tool.py`,
//! `tools/read_terminal_tool.py`, `tools/read_window_tool.py`,
//! `tools/set_theme_tool.py`, `tools/tip_tool.py`, `tools/tour_tool.py`, and
//! `tools/computer_use/schema.py` + `tool.py` at oracle commit
//! `750c82d8c6ea29fe0d431cd71d4baef86692eb64`).
//!
//! Honest headless-CLI split:
//! - `set_theme` (applied values), `show_tip`, and `desktop_preview`
//!   open/close/file-read are class (c) state operations: they execute for
//!   real against a persisted state file under the profile home
//!   (`<HERMES_HOME>/desktop-bridge/state.json`) and say so in every result
//!   (`surface: "headless_cli_state"`, `applied_to_desktop_ui: false`).
//!   They never claim a desktop window showed anything.
//! - The remaining tools need a live desktop renderer or OS desktop (preview
//!   page interaction, tour highlighting, pane focus, the renderer's
//!   terminal/window buffers, the `terminal.close` sink, the cua-driver
//!   computer-use backend). They schema-validate, run the oracle's semantic
//!   argument checks, then probe for a desktop-host bridge socket. With no
//!   host reachable they fail closed with `unsupported_host`; they never
//!   synthesize mouse, keyboard, or UI success. A future desktop host can
//!   plug in at the probed socket without changing tool contracts (see
//!   [`DesktopBridgeConfig`]).

use super::{
    ObjectProperty, PropertySchema, RegistryError, Scope, ToolContext, ToolError, ToolErrorCode,
    ToolRegistry, ToolSchema,
};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Result marker for every payload produced by the local state seam.
const SURFACE: &str = "headless_cli_state";
/// Cap on the persisted state file; a larger (or non-object) file is refused.
const MAX_STATE_BYTES: usize = 64 * 1024;
/// Cap on one desktop-host response line.
const MAX_HOST_RESPONSE_BYTES: usize = 64 * 1024;
const STATE_FILE_NAME: &str = "state.json";
const HOST_SOCKET_ENV: &str = "HERMES_DESKTOP_BRIDGE_SOCKET";
const HERMEX_HOST_SOCKET_ENV: &str = "HERMEX_DESKTOP_BRIDGE_SOCKET";

const ANNOTATE_ACTIONS: &[&str] = &["add", "hold", "remove", "clear"];
const DRIVE_ACTIONS: &[&str] = &[
    "elements", "click", "hover", "type", "scroll", "press", "strobe", "back", "forward", "reload",
];
const DRIVE_NEEDS_TARGET: &[&str] = &["click", "hover", "type", "press"];
const PANES: &[&str] = &["chat", "files", "terminal", "review", "sessions"];
const TOUR_ACTIONS: &[&str] = &["targets", "show", "start", "next", "prev", "stop"];
const TOUR_SURFACES: &[&str] = &["app", "preview"];
const TOUR_PRESETS: &[&str] = &["quick", "full"];
const SIDES: &[&str] = &["top", "right", "bottom", "left"];
const ACCENT_SWATCHES: &[&str] = &[
    "mono", "green", "cyan", "nous", "violet", "pink", "red", "orange",
];
const THEME_MODES: &[&str] = &["light", "dark", "system"];
const THEME_PICKERS: &[&str] = &["accent", "layout"];
const COMPUTER_USE_ACTIONS: &[&str] = &[
    "capture",
    "click",
    "double_click",
    "right_click",
    "middle_click",
    "drag",
    "scroll",
    "type",
    "key",
    "set_value",
    "wait",
    "list_apps",
    "list_windows",
    "focus_app",
];
const COMPUTER_USE_MODIFIERS: &[&str] = &[
    "cmd", "shift", "option", "alt", "ctrl", "fn", "win", "windows", "super", "meta",
];

/// Where desktop-bridge state lives and which desktop-host socket is probed.
///
/// The production registry resolves this from the environment at
/// registration time: state under `$HERMES_HOME/desktop-bridge/` (falling
/// back to `$HOME/.hermes/desktop-bridge/`, then the OS temp dir), and the
/// host socket from `$HERMES_DESKTOP_BRIDGE_SOCKET` (falling back to
/// `<state_dir>/host.sock`). Tool arguments never influence either path.
#[derive(Clone, Debug)]
pub struct DesktopBridgeConfig {
    state_dir: PathBuf,
    host_socket: PathBuf,
}

impl DesktopBridgeConfig {
    /// Config with the default host-socket path inside `state_dir`.
    pub fn new(state_dir: impl Into<PathBuf>) -> Self {
        let state_dir = state_dir.into();
        let host_socket = state_dir.join("host.sock");
        Self {
            state_dir,
            host_socket,
        }
    }

    /// Override the probed desktop-host socket path.
    pub fn with_host_socket(mut self, socket: impl Into<PathBuf>) -> Self {
        self.host_socket = socket.into();
        self
    }

    /// Resolve from `HERMES_HOME` / `HERMES_DESKTOP_BRIDGE_SOCKET` / `HOME`.
    pub fn from_env() -> Self {
        let hermes_home = crate::home::profile_home_env()
            .map(PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .or_else(|| {
                        if cfg!(windows) {
                            std::env::var_os("USERPROFILE")
                        } else {
                            None
                        }
                    })
                    .filter(|value| !value.is_empty())
                    .map(|home| {
                        crate::home::default_profile_root(&PathBuf::from(home), cfg!(windows))
                    })
            })
            .unwrap_or_else(|| std::env::temp_dir().join("hermex-agent-rs"));
        let config = Self::new(hermes_home.join("desktop-bridge"));
        let socket = std::env::var_os(HERMEX_HOST_SOCKET_ENV)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                if cfg!(windows) {
                    None
                } else {
                    std::env::var_os(HOST_SOCKET_ENV).filter(|value| !value.is_empty())
                }
            });
        match socket {
            Some(socket) => config.with_host_socket(PathBuf::from(socket)),
            None => config,
        }
    }

    pub fn state_dir(&self) -> &Path {
        &self.state_dir
    }

    pub fn host_socket(&self) -> &Path {
        &self.host_socket
    }

    fn state_path(&self) -> PathBuf {
        self.state_dir.join(STATE_FILE_NAME)
    }
}

#[derive(Debug)]
struct SharedState {
    config: DesktopBridgeConfig,
    lock: Mutex<()>,
}

fn invalid(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::InvalidArguments, message)
}

/// Python `repr(str)` for the oracle's error wording (single-quoted, backslashes escaped).
fn py_repr(value: &str) -> String {
    let escaped = value
        .replace('\\', "\\\\")
        .replace('\'', "\\'")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
        .replace('\t', "\\t");
    format!("'{escaped}'")
}

fn str_arg<'a>(arguments: &'a Value, name: &str) -> Option<&'a str> {
    arguments.get(name).and_then(Value::as_str)
}

fn trimmed_arg<'a>(arguments: &'a Value, name: &str) -> Option<&'a str> {
    str_arg(arguments, name)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// Load the persisted bridge state. A missing file is an empty state; a
/// symlinked, oversized, or non-object file is refused, never followed.
fn load_state(config: &DesktopBridgeConfig) -> Result<Map<String, Value>, ToolError> {
    let path = config.state_path();
    let metadata = match std::fs::symlink_metadata(&path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => {
            return Err(ToolError::handler(format!(
                "could not stat desktop bridge state '{}': {error}",
                path.display()
            )));
        }
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ToolError::handler(format!(
            "desktop bridge state '{}' is not a regular file; refusing to follow it",
            path.display()
        )));
    }
    if metadata.len() > MAX_STATE_BYTES as u64 {
        return Err(ToolError::handler(format!(
            "desktop bridge state '{}' exceeds the {MAX_STATE_BYTES} byte limit",
            path.display()
        )));
    }
    let text = std::fs::read_to_string(&path).map_err(|error| {
        ToolError::handler(format!(
            "could not read desktop bridge state '{}': {error}",
            path.display()
        ))
    })?;
    if text.trim().is_empty() {
        return Ok(Map::new());
    }
    match serde_json::from_str::<Value>(&text) {
        Ok(Value::Object(map)) => Ok(map),
        _ => Err(ToolError::handler(
            "desktop bridge state is corrupt (expected a JSON object); refusing to overwrite it silently",
        )),
    }
}

/// Persist `state` via a sibling temp file and rename, so readers never see
/// a partial write. The file name is fixed; arguments cannot steer it.
fn save_state(config: &DesktopBridgeConfig, state: &Map<String, Value>) -> Result<(), ToolError> {
    std::fs::create_dir_all(&config.state_dir).map_err(|error| {
        ToolError::handler(format!(
            "could not create desktop bridge state directory '{}': {error}",
            config.state_dir.display()
        ))
    })?;
    let text = serde_json::to_string_pretty(&Value::Object(state.clone())).map_err(|error| {
        ToolError::handler(format!("could not serialize bridge state: {error}"))
    })?;
    if text.len() > MAX_STATE_BYTES {
        return Err(ToolError::handler(
            "desktop bridge state would exceed the size limit; not written",
        ));
    }
    let temp_path = config
        .state_dir
        .join(format!("{STATE_FILE_NAME}.tmp-{}", std::process::id()));
    let write_result = (|| -> std::io::Result<()> {
        std::fs::write(&temp_path, &text)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp_path, std::fs::Permissions::from_mode(0o600))?;
        }
        std::fs::rename(&temp_path, config.state_path())
    })();
    if let Err(error) = write_result {
        let _ = std::fs::remove_file(&temp_path);
        return Err(ToolError::handler(format!(
            "could not persist desktop bridge state '{}': {error}",
            config.state_path().display()
        )));
    }
    Ok(())
}

fn section<'a>(state: &'a mut Map<String, Value>, name: &str) -> &'a mut Map<String, Value> {
    let entry = state
        .entry(name.to_owned())
        .or_insert_with(|| Value::Object(Map::new()));
    if !entry.is_object() {
        *entry = Value::Object(Map::new());
    }
    entry.as_object_mut().expect("section normalized to object")
}

// ── Desktop-host probe and transport ────────────────────────────────────────

/// True when a socket actually exists at the probed path (Unix only). This is
/// the capability probe a future desktop host plugs into: it only advertises
/// reachability, it never fabricates a result.
#[cfg(unix)]
fn host_socket_reachable(path: &Path) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::metadata(path)
        .map(|metadata| metadata.file_type().is_socket())
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn host_socket_reachable(_path: &Path) -> bool {
    false
}

fn unsupported_host(tool: &str, bridge: &str, config: &DesktopBridgeConfig) -> ToolError {
    ToolError::new(
        ToolErrorCode::UnsupportedHost,
        format!(
            "{tool} requires a desktop host bridge ({bridge}); no desktop host is reachable \
             in this headless CLI runtime (probed socket '{}', set {HOST_SOCKET_ENV} to a \
             desktop-host bridge socket); the validated call was not applied to any desktop UI",
            config.host_socket.display()
        ),
    )
}

/// Send one validated call to the probed desktop host, or fail closed with
/// `unsupported_host`. Wire contract (one connection per call): a single
/// JSON line `{"tool":<name>,"arguments":<object>}`, answered by a single
/// JSON-object line. A response object carrying a string `"error"` becomes a
/// handler error; any other object is passed through verbatim.
fn host_call(
    config: &DesktopBridgeConfig,
    context: &ToolContext,
    tool: &str,
    bridge: &str,
    arguments: &Value,
) -> Result<Value, ToolError> {
    if !host_socket_reachable(&config.host_socket) {
        return Err(unsupported_host(tool, bridge, config));
    }
    call_host(config, context, tool, bridge, arguments)
}

#[cfg(unix)]
fn call_host(
    config: &DesktopBridgeConfig,
    context: &ToolContext,
    tool: &str,
    bridge: &str,
    arguments: &Value,
) -> Result<Value, ToolError> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::os::unix::net::UnixStream;

    let timeout = context
        .remaining()
        .min(std::time::Duration::from_secs(2))
        .max(std::time::Duration::from_millis(10));
    let transport =
        |message: String| ToolError::handler(format!("desktop host bridge ({bridge}): {message}"));
    let mut stream = UnixStream::connect(&config.host_socket).map_err(|error| {
        transport(format!(
            "could not connect to '{}': {error}",
            config.host_socket.display()
        ))
    })?;
    stream
        .set_read_timeout(Some(timeout))
        .and_then(|()| stream.set_write_timeout(Some(timeout)))
        .map_err(|error| transport(format!("could not bound bridge I/O: {error}")))?;
    let request = format!("{}\n", json!({"tool": tool, "arguments": arguments}));
    stream
        .write_all(request.as_bytes())
        .map_err(|error| transport(format!("could not send the validated call: {error}")))?;
    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    reader
        .by_ref()
        .take((MAX_HOST_RESPONSE_BYTES + 1) as u64)
        .read_line(&mut line)
        .map_err(|error| transport(format!("no answer within the deadline: {error}")))?;
    if line.len() > MAX_HOST_RESPONSE_BYTES {
        return Err(transport("response exceeds the size limit".to_owned()));
    }
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Err(transport("empty response".to_owned()));
    }
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(map)) => match map.get("error").and_then(Value::as_str) {
            Some(message) => Err(ToolError::handler(message.to_owned())),
            None => Ok(Value::Object(map)),
        },
        _ => Err(transport("response is not a JSON object".to_owned())),
    }
}

#[cfg(not(unix))]
fn call_host(
    config: &DesktopBridgeConfig,
    _context: &ToolContext,
    tool: &str,
    bridge: &str,
    _arguments: &Value,
) -> Result<Value, ToolError> {
    Err(unsupported_host(tool, bridge, config))
}

/// Shared tail for host-only tools: re-check cancellation, then probe/call.
fn require_host(
    shared: &SharedState,
    context: &ToolContext,
    tool: &str,
    bridge: &str,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    host_call(&shared.config, context, tool, bridge, arguments)
}

// ── `set_theme` ─────────────────────────────────────────────────────────────

fn valid_accent(accent: &str) -> bool {
    ACCENT_SWATCHES.contains(&accent)
        || accent == "theme"
        || (accent.len() == 7
            && accent.starts_with('#')
            && accent[1..].bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn set_theme_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let accent = trimmed_arg(arguments, "accent");
    let mode = trimmed_arg(arguments, "mode");
    let layout = trimmed_arg(arguments, "layout");
    let picker = str_arg(arguments, "picker");
    let has_values = accent.is_some() || mode.is_some() || layout.is_some();
    if let Some(picker) = picker {
        if !THEME_PICKERS.contains(&picker) {
            return Err(invalid(format!(
                "picker must be one of: {}.",
                THEME_PICKERS.join(", ")
            )));
        }
        if has_values {
            return Err(invalid(
                "picker shows a card for the user to choose; pass picker alone, without values.",
            ));
        }
        // The picker card is a live desktop-UI wait; headless it is host-only.
        return require_host(
            shared,
            context,
            "set_theme",
            "theme picker callback",
            arguments,
        );
    }
    if !has_values {
        return Err(invalid(
            "Pass at least one of accent, mode or layout, or picker to let the user choose.",
        ));
    }
    if let Some(mode) = mode {
        if !THEME_MODES.contains(&mode) {
            return Ok(json!({
                "success": false,
                "error": format!("Unknown mode {}.", py_repr(mode)),
                "available": THEME_MODES,
            }));
        }
    }
    if let Some(accent) = accent {
        if !valid_accent(accent) {
            let mut available: Vec<&str> = ACCENT_SWATCHES.to_vec();
            available.push("theme");
            return Ok(json!({
                "success": false,
                "error": format!(
                    "Unknown accent {}: use a swatch id, 'theme' or #rrggbb.",
                    py_repr(accent)
                ),
                "available": available,
            }));
        }
    }
    if let Some(layout) = layout {
        if layout.chars().count() > 128 {
            return Err(ToolError::new(
                ToolErrorCode::ArgumentRange,
                "argument 'layout' is outside the allowed string length",
            ));
        }
    }
    let mut applied = Map::new();
    if let Some(accent) = accent {
        applied.insert("accent".to_owned(), json!(accent));
    }
    if let Some(mode) = mode {
        applied.insert("mode".to_owned(), json!(mode));
    }
    if let Some(layout) = layout {
        applied.insert("layout".to_owned(), json!(layout));
    }
    let _guard = shared
        .lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = load_state(&shared.config)?;
    let theme = section(&mut state, "theme");
    for (key, value) in &applied {
        theme.insert(key.clone(), value.clone());
    }
    let merged = Value::Object(theme.clone());
    save_state(&shared.config, &state)?;
    context.check()?;
    Ok(json!({
        "success": true,
        "applied": applied,
        "theme": merged,
        "surface": SURFACE,
        "applied_to_desktop_ui": false,
        "persisted": true,
    }))
}

fn set_theme_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "accent",
            PropertySchema::plain_string(),
            "A swatch id (mono, green, cyan, nous, violet, pink, red, orange), 'theme' for the theme's own accent, or a hex colour '#rrggbb'.",
        )
        .property_documented(
            "mode",
            PropertySchema::plain_string_enum(THEME_MODES),
            "Light/dark mode.",
        )
        .property_documented(
            "layout",
            PropertySchema::plain_string(),
            "Layout preset id, or a saved layout id.",
        )
        .property_documented(
            "picker",
            PropertySchema::plain_string_enum(THEME_PICKERS),
            "Show that picker card and wait for the user. Pass it alone.",
        )
}

// ── `show_tip` ──────────────────────────────────────────────────────────────

fn show_tip_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let text = trimmed_arg(arguments, "text").unwrap_or_default();
    let selector = trimmed_arg(arguments, "selector").unwrap_or_default();
    if text.is_empty() {
        return Err(invalid(
            "tip needs text \u{2014} the one line the bubble says.",
        ));
    }
    if selector.is_empty() {
        return Err(invalid(
            "tip needs a selector to point at. Call tour(action='targets') to see what's on screen and prefer a target reporting stable: true.",
        ));
    }
    let side = trimmed_arg(arguments, "side");
    if let Some(side) = side {
        if !SIDES.contains(&side) {
            return Err(invalid(format!(
                "side must be one of: {}.",
                SIDES.join(", ")
            )));
        }
    }
    let title = trimmed_arg(arguments, "title").unwrap_or_default();
    let _guard = shared
        .lock
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut state = load_state(&shared.config)?;
    let tip = section(&mut state, "tip");
    tip.insert("text".to_owned(), json!(text));
    tip.insert("selector".to_owned(), json!(selector));
    if !title.is_empty() {
        tip.insert("title".to_owned(), json!(title));
    } else {
        tip.remove("title");
    }
    match side {
        Some(side) => {
            tip.insert("side".to_owned(), json!(side));
        }
        None => {
            tip.remove("side");
        }
    }
    save_state(&shared.config, &state)?;
    context.check()?;
    Ok(json!({
        "success": true,
        "selector": selector,
        "surface": SURFACE,
        "shown_in_desktop_ui": false,
        "persisted": true,
    }))
}

fn show_tip_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "text",
            PropertySchema::string(1, 4096),
            "The one-sentence bubble text.",
        )
        .property_documented(
            "selector",
            PropertySchema::string(1, 512),
            "Selector from gui_tour targets.",
        )
        .property_documented("title", PropertySchema::string(0, 256), "Optional heading.")
        .property_documented(
            "side",
            PropertySchema::plain_string_enum(SIDES),
            "Omit for 'top'; flips at screen edges.",
        )
        .require("text")
        .require("selector")
}

// ── `desktop_preview` ───────────────────────────────────────────────────────

/// Port of the oracle's `_normalize_target`.
fn normalize_target(raw: &str) -> String {
    let value = raw.trim().trim_matches('`').trim();
    if value.is_empty() || value.contains("://") {
        return value.to_owned();
    }
    if value.starts_with('/')
        || value.starts_with("./")
        || value.starts_with("../")
        || value.starts_with('~')
        || value.starts_with("file:")
    {
        return value.to_owned();
    }
    let lower = value.to_ascii_lowercase();
    for prefix in ["localhost", "127.0.0.1", "0.0.0.0", "[::1]"] {
        if lower == prefix
            || lower
                .strip_prefix(prefix)
                .is_some_and(|rest| rest.starts_with(':') || rest.starts_with('/'))
        {
            return format!("http://{value}");
        }
    }
    if is_bare_domain(value) {
        return format!("https://{value}");
    }
    value.to_owned()
}

fn is_bare_domain(value: &str) -> bool {
    let authority = value.split('/').next().unwrap_or_default();
    let host = authority.split(':').next().unwrap_or_default();
    let mut parts = host.split('.');
    let (Some(_head), Some(tld)) = (parts.next(), parts.next()) else {
        return false;
    };
    parts.next().is_none()
        && tld.len() >= 2
        && tld.bytes().all(|byte| byte.is_ascii_alphabetic())
        && host
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

/// Port of the oracle's local-path resolution, used only for the
/// existing-directory check (metadata only; the file is never read here).
fn local_fs_path(target: &str) -> Option<PathBuf> {
    let raw = target.trim();
    if raw.is_empty() {
        return None;
    }
    if raw.contains("://") {
        let (scheme, rest) = raw.split_once("://")?;
        if !scheme.eq_ignore_ascii_case("file") {
            return None;
        }
        let path = rest.split(['?', '#']).next().unwrap_or_default();
        let decoded = percent_decode(path);
        if let Some(stripped) = decoded.strip_prefix("localhost/") {
            return Some(PathBuf::from(format!("/{stripped}")));
        }
        return Some(PathBuf::from(decoded));
    }
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        match std::env::var_os("HOME") {
            Some(home) => PathBuf::from(home).join(rest),
            None => PathBuf::from(raw),
        }
    } else if raw == "~" {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(raw))
    } else {
        PathBuf::from(raw)
    };
    Some(expanded)
}

fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && bytes[index + 1].is_ascii_hexdigit()
            && bytes[index + 2].is_ascii_hexdigit()
        {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("00");
            out.push(u8::from_str_radix(hex, 16).unwrap_or(b'%'));
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn is_existing_directory(target: &str) -> bool {
    local_fs_path(target)
        .and_then(|path| std::fs::metadata(path).ok())
        .is_some_and(|metadata| metadata.is_dir())
}

fn target_kind(target: &str) -> &'static str {
    match target.split_once("://") {
        Some((scheme, _))
            if scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https") =>
        {
            "url"
        }
        Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => "file",
        Some(_) => "url",
        None => "file",
    }
}

fn missing_preview(message: impl Into<String>) -> ToolError {
    ToolError::new(ToolErrorCode::MissingState, message)
}

fn desktop_preview_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let action = str_arg(arguments, "action").unwrap_or_default();
    match action {
        "open" => {
            let raw = str_arg(arguments, "url").unwrap_or_default();
            if raw.trim().is_empty() {
                return Err(invalid(
                    "url is required \u{2014} a web URL (https://\u{2026}), a localhost dev server, or a file path to show in the preview pane.",
                ));
            }
            if raw.chars().count() > 2048 {
                return Err(ToolError::new(
                    ToolErrorCode::ArgumentRange,
                    "argument 'url' is outside the allowed string length",
                ));
            }
            let target = normalize_target(raw);
            if is_existing_directory(&target) {
                return Err(invalid(format!(
                    "directories are not previewable \u{2014} pass a file path or a URL. {target} is a directory."
                )));
            }
            let label = str_arg(arguments, "label").unwrap_or_default().trim();
            let kind = target_kind(&target);
            let _guard = shared
                .lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut state = load_state(&shared.config)?;
            let preview = section(&mut state, "preview");
            preview.insert("open".to_owned(), json!(true));
            preview.insert("target".to_owned(), json!(target));
            preview.insert("label".to_owned(), json!(label));
            preview.insert("kind".to_owned(), json!(kind));
            save_state(&shared.config, &state)?;
            context.check()?;
            Ok(json!({
                "success": true,
                "url": target,
                "label": label,
                "surface": SURFACE,
                "applied_to_desktop_ui": false,
                "persisted": true,
            }))
        }
        "close" => {
            let requested = trimmed_arg(arguments, "url").map(normalize_target);
            let _guard = shared
                .lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let mut state = load_state(&shared.config)?;
            let current = state.get("preview").and_then(|preview| {
                if preview
                    .get("open")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
                {
                    preview
                        .get("target")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                } else {
                    None
                }
            });
            let (closed, current) = match (requested, current) {
                (Some(url), Some(current)) if url != current => {
                    return Err(missing_preview(format!(
                        "no preview tab '{url}' is open in headless CLI state (currently open: '{current}')"
                    )));
                }
                (Some(url), Some(_)) => (url, true),
                (Some(url), None) => {
                    return Err(missing_preview(format!(
                        "no preview tab '{url}' is open in headless CLI state; nothing to close"
                    )));
                }
                (None, Some(current)) => (current, true),
                (None, None) => {
                    return Err(missing_preview(
                        "no preview is open in headless CLI state; nothing to close",
                    ));
                }
            };
            if current {
                state.insert("preview".to_owned(), json!({"open": false}));
                save_state(&shared.config, &state)?;
            }
            context.check()?;
            Ok(json!({
                "success": true,
                "closed": closed,
                "surface": SURFACE,
                "applied_to_desktop_ui": false,
                "persisted": true,
            }))
        }
        "read" => {
            let _guard = shared
                .lock
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let state = load_state(&shared.config)?;
            let preview = state.get("preview").filter(|preview| {
                preview
                    .get("open")
                    .and_then(Value::as_bool)
                    .unwrap_or(false)
            });
            let Some(preview) = preview else {
                return Err(missing_preview(
                    "no preview tab is open in headless CLI state (call desktop_preview action='open' first)",
                ));
            };
            let kind = preview
                .get("kind")
                .and_then(Value::as_str)
                .unwrap_or("file");
            if kind != "file" {
                drop(_guard);
                // Rendered page text lives only in the desktop renderer.
                return require_host(
                    shared,
                    context,
                    "desktop_preview",
                    "preview.read bridge (preview.read.request)",
                    arguments,
                );
            }
            let target = preview
                .get("target")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let label = preview
                .get("label")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned();
            let start = arguments.get("start").and_then(Value::as_i64).unwrap_or(0);
            context.check()?;
            Ok(json!({
                "kind": "file",
                "url": target,
                "title": if label.is_empty() { Value::Null } else { json!(label) },
                "start": start,
                "end": start,
                "total_chars": 0,
                "note": "file tab: identity only in this headless CLI state seam (oracle semantics); read the file's contents directly",
                "surface": SURFACE,
            }))
        }
        _ => Err(invalid("action must be one of: open, close, read.")),
    }
}

fn desktop_preview_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::plain_string_enum(&["open", "close", "read"]),
            "open: show the target. close: dismiss the whole pane, or one tab via url. read: what the pane currently shows.",
        )
        .property_documented(
            "url",
            PropertySchema::plain_string(),
            "open: the target. close: one tab (omit for the whole pane).",
        )
        .property_documented("label", PropertySchema::string(0, 256), "open: optional tab label.")
        .property_documented(
            "start",
            PropertySchema::integer(0, 1_000_000),
            "read: 0-indexed char offset.",
        )
        .property_documented(
            "count",
            PropertySchema::integer(0, 1_000_000),
            "read: chars to return (capped per read).",
        )
        .require("action")
}

// ── Host-only tools ─────────────────────────────────────────────────────────

fn needs_ref_or_selector(arguments: &Value, verb: &str) -> Result<(), ToolError> {
    if trimmed_arg(arguments, "ref").is_none() && trimmed_arg(arguments, "selector").is_none() {
        return Err(invalid(format!(
            "{verb} needs a ref from action='elements' (e.g. 'btn-sign-in') or a CSS selector."
        )));
    }
    Ok(())
}

fn annotate_preview_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let verb = str_arg(arguments, "action")
        .unwrap_or("add")
        .trim()
        .to_ascii_lowercase();
    if !ANNOTATE_ACTIONS.contains(&verb.as_str()) {
        return Err(invalid(format!(
            "action must be one of: {}.",
            ANNOTATE_ACTIONS.join(", ")
        )));
    }
    if matches!(verb.as_str(), "add" | "remove")
        && trimmed_arg(arguments, "ref").is_none()
        && trimmed_arg(arguments, "selector").is_none()
    {
        return Err(invalid(format!(
            "{verb} needs a ref from drive_preview action='elements' (e.g. 'btn-sign-in') or a CSS selector."
        )));
    }
    require_host(
        shared,
        context,
        "annotate_preview",
        "preview.act bridge (pin/hold/unpin)",
        arguments,
    )
}

fn annotate_preview_schema() -> ToolSchema {
    ToolSchema::new()
        .property_default(
            "action",
            PropertySchema::plain_string_enum(ANNOTATE_ACTIONS),
            "add: outline one element. hold: freeze the whole visible field. remove/clear: take marks down.",
            json!("add"),
        )
        .property_documented("ref", PropertySchema::plain_string(), "Ref from drive_preview elements.")
        .property_documented("selector", PropertySchema::plain_string(), "CSS selector fallback. Prefer ref.")
        .property_documented("label", PropertySchema::plain_string(), "Optional caption, e.g. 'cheapest'.")
}

fn drive_preview_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let verb = str_arg(arguments, "action")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !DRIVE_ACTIONS.contains(&verb.as_str()) {
        return Err(invalid(format!(
            "action must be one of: {}.",
            DRIVE_ACTIONS.join(", ")
        )));
    }
    if DRIVE_NEEDS_TARGET.contains(&verb.as_str()) {
        needs_ref_or_selector(arguments, &verb)?;
    }
    if verb == "type" && arguments.get("text").is_none() {
        return Err(invalid("type needs the text to enter."));
    }
    if verb == "press" && trimmed_arg(arguments, "key").is_none() {
        return Err(invalid("press needs a key, e.g. 'Enter' or 'Escape'."));
    }
    if let Some(to) = str_arg(arguments, "to") {
        if !matches!(to, "top" | "bottom") {
            return Err(invalid("to must be one of: top, bottom."));
        }
    }
    require_host(
        shared,
        context,
        "drive_preview",
        "preview.act bridge (preview.act.request)",
        arguments,
    )
}

fn drive_preview_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::plain_string_enum(DRIVE_ACTIONS),
            "Start with 'elements'.",
        )
        .property_documented(
            "ref",
            PropertySchema::plain_string(),
            "Element ref from an earlier elements call.",
        )
        .property_documented(
            "selector",
            PropertySchema::plain_string(),
            "CSS selector fallback. Prefer ref.",
        )
        .property_documented("text", PropertySchema::string(0, 8192), "type: the text.")
        .property_documented(
            "key",
            PropertySchema::plain_string(),
            "press: key name ('Enter', 'Escape', 'ArrowDown').",
        )
        .property_documented(
            "submit",
            PropertySchema::boolean(),
            "type: press Enter + submit the form after.",
        )
        .property_documented(
            "allow_shortcut",
            PropertySchema::boolean(),
            "press: allow a printable key on body/html.",
        )
        .property_documented(
            "amount",
            PropertySchema::integer(-100_000, 100_000),
            "scroll: pixels (negative = up).",
        )
        .property_documented(
            "to",
            PropertySchema::plain_string_enum(&["top", "bottom"]),
            "scroll: jump to top/bottom instead.",
        )
        .property_documented(
            "max",
            PropertySchema::integer(0, 10_000),
            "elements: cap the inventory.",
        )
        .property_documented(
            "full",
            PropertySchema::boolean(),
            "elements: full re-read instead of a delta.",
        )
        .require("action")
}

fn focus_pane_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let pane = str_arg(arguments, "pane")
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if !PANES.contains(&pane.as_str()) {
        return Err(invalid(format!(
            "pane must be one of: {}.",
            PANES.join(", ")
        )));
    }
    require_host(
        shared,
        context,
        "focus_pane",
        "pane.reveal emitter",
        arguments,
    )
}

fn focus_pane_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "pane",
            PropertySchema::plain_string_enum(PANES),
            "Which pane to reveal.",
        )
        .require("pane")
}

fn validate_tour_steps(steps: &Value) -> Result<(), ToolError> {
    let Some(items) = steps.as_array() else {
        return Err(invalid(
            "start needs a non-empty steps array, or no steps for the built-in tour.",
        ));
    };
    if items.is_empty() {
        return Err(invalid(
            "start needs a non-empty steps array, or no steps for the built-in tour.",
        ));
    }
    for (index, step) in items.iter().enumerate() {
        let Some(step) = step.as_object() else {
            return Err(invalid(format!("steps[{index}] must be an object.")));
        };
        let has_pointer = ["selector", "title", "text"].iter().any(|key| {
            step.get(*key)
                .and_then(Value::as_str)
                .is_some_and(|text| !text.trim().is_empty())
        });
        if !has_pointer {
            return Err(invalid(format!(
                "steps[{index}] needs a selector and/or title/text."
            )));
        }
        if let Some(side) = step.get("side").and_then(Value::as_str) {
            if !SIDES.contains(&side) {
                return Err(invalid(format!(
                    "steps[{index}].side must be one of: {}.",
                    SIDES.join(", ")
                )));
            }
        }
    }
    Ok(())
}

fn gui_tour_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let verb = str_arg(arguments, "action")
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    if !TOUR_ACTIONS.contains(&verb.as_str()) {
        return Err(invalid(format!(
            "action must be one of: {}.",
            TOUR_ACTIONS.join(", ")
        )));
    }
    let surface = str_arg(arguments, "surface")
        .unwrap_or("app")
        .trim()
        .to_ascii_lowercase();
    if !TOUR_SURFACES.contains(&surface.as_str()) {
        return Err(invalid(format!(
            "surface must be one of: {}.",
            TOUR_SURFACES.join(", ")
        )));
    }
    if let Some(side) = str_arg(arguments, "side") {
        if !SIDES.contains(&side) {
            return Err(invalid(format!(
                "side must be one of: {}.",
                SIDES.join(", ")
            )));
        }
    }
    let preset = str_arg(arguments, "preset");
    let steps = arguments.get("steps");
    if let Some(preset) = preset {
        if !TOUR_PRESETS.contains(&preset) {
            return Err(invalid(format!(
                "preset must be one of: {}.",
                TOUR_PRESETS.join(", ")
            )));
        }
        if steps.is_some() {
            return Err(invalid(
                "preset picks a built-in tour; pass steps or preset, not both.",
            ));
        }
    }
    if verb == "show"
        && trimmed_arg(arguments, "selector").is_none()
        && trimmed_arg(arguments, "title").is_none()
        && trimmed_arg(arguments, "text").is_none()
    {
        return Err(invalid(
            "show needs a selector (and/or title/text for the popover).",
        ));
    }
    if verb == "start" && steps.is_none() && surface != "app" {
        return Err(invalid(
            "The built-in tour runs on surface='app'; pass steps for a preview tour.",
        ));
    }
    if verb == "start" {
        if let Some(steps) = steps {
            validate_tour_steps(steps)?;
        }
    }
    require_host(
        shared,
        context,
        "gui_tour",
        "tour.request bridge",
        arguments,
    )
}

fn gui_tour_schema() -> ToolSchema {
    let step_properties = vec![
        ObjectProperty::new("selector", PropertySchema::plain_string()),
        ObjectProperty::new("title", PropertySchema::plain_string()),
        ObjectProperty::new("text", PropertySchema::plain_string()),
        ObjectProperty::new("side", PropertySchema::plain_string_enum(SIDES)),
    ];
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::plain_string_enum(TOUR_ACTIONS),
            "start alone runs the built-in tour; targets first for custom steps.",
        )
        .property_default(
            "surface",
            PropertySchema::plain_string_enum(TOUR_SURFACES),
            "'app' or 'preview'.",
            json!("app"),
        )
        .property_documented(
            "selector",
            PropertySchema::plain_string(),
            "show: selector from targets (prefer stable).",
        )
        .property_documented(
            "title",
            PropertySchema::plain_string(),
            "show: popover title.",
        )
        .property_documented(
            "text",
            PropertySchema::string(0, 8192),
            "show: popover body.",
        )
        .property_documented(
            "side",
            PropertySchema::plain_string_enum(SIDES),
            "show: popover side; omit to auto-place.",
        )
        .property_documented(
            "steps",
            PropertySchema::object_array(step_properties, &[]),
            "start: ordered steps; omit for the built-in tour.",
        )
        .property_documented(
            "preset",
            PropertySchema::plain_string_enum(TOUR_PRESETS),
            "start without steps: 'quick' (four essentials) or 'full'.",
        )
        .property_documented(
            "step_index",
            PropertySchema::integer(0, 100_000),
            "start: 0-indexed first step.",
        )
        .require("action")
}

fn read_terminal_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    // The terminal buffer lives in the desktop renderer (xterm.js); this
    // runtime owns no PTY/process buffer to read, so there is no local
    // success path to offer.
    require_host(
        shared,
        context,
        "read_terminal",
        "terminal.read.request bridge",
        arguments,
    )
}

fn read_terminal_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "start_line",
            PropertySchema::integer(0, 10_000_000),
            "0-indexed first line (0 = oldest). Omit for the visible screen.",
        )
        .property_documented(
            "count",
            PropertySchema::integer(0, 1_000_000),
            "Lines to read from start_line. Defaults to the visible row count.",
        )
}

fn read_window_below_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    require_host(
        shared,
        context,
        "read_window_below",
        "window.read.request bridge (native window enumeration)",
        arguments,
    )
}

fn close_terminal_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    if trimmed_arg(arguments, "process_id").is_none() {
        return Err(invalid(
            "process_id is required (the background process whose tab to close).",
        ));
    }
    require_host(
        shared,
        context,
        "close_terminal",
        "terminal.close sink (process registry on_close)",
        arguments,
    )
}

fn close_terminal_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "process_id",
            PropertySchema::string(1, 256),
            "The background process's session id whose tab should be closed.",
        )
        .require("process_id")
}

// ── `computer_use` ──────────────────────────────────────────────────────────

/// Oracle hard-blocked key combos (canonicalized), checked before any host.
const BLOCKED_KEY_COMBOS: &[&[&str]] = &[
    &["cmd", "shift", "backspace"],
    &["cmd", "option", "backspace"],
    &["cmd", "ctrl", "q"],
    &["cmd", "shift", "q"],
    &["cmd", "option", "shift", "q"],
    &["win", "l"],
    &["ctrl", "option", "delete"],
    &["ctrl", "option", "del"],
    &["option", "f4"],
];

fn canonical_key_part(part: &str) -> &str {
    match part {
        "command" | "\u{2318}" => "cmd",
        "control" => "ctrl",
        "alt" | "\u{2325}" => "option",
        "windows" | "super" | "meta" => "win",
        other => other,
    }
}

fn blocked_key_combo(keys: &str) -> Option<Vec<&'static str>> {
    let owned: Vec<String> = keys
        .split(['+', '-'])
        .map(|part| canonical_key_part(part.trim().to_ascii_lowercase().as_str()).to_owned())
        .filter(|part| !part.is_empty())
        .collect();
    BLOCKED_KEY_COMBOS.iter().find_map(|blocked| {
        if blocked
            .iter()
            .all(|part| owned.iter().any(|held| held == part))
        {
            let mut sorted = blocked.to_vec();
            sorted.sort_unstable();
            Some(sorted)
        } else {
            None
        }
    })
}

const BLOCKED_TYPE_PATTERNS: &[&str] = &[
    r"curl\s+[^|]*\|\s*bash",
    r"curl\s+[^|]*\|\s*sh",
    r"wget\s+[^|]*\|\s*bash",
    r"\bsudo\s+rm\s+-[rf]",
    r"\brm\s+-rf\s+/\s*$",
    r":\s*\(\)\s*\{\s*:\|:\s*&\s*\}",
];

fn pipe_to_shell(lower: &str, head: &str, tail: &str) -> bool {
    let mut cursor = 0;
    while let Some(offset) = lower[cursor..].find(head) {
        let start = cursor + offset;
        let rest = &lower[start + head.len()..];
        let trimmed = rest.trim_start();
        if trimmed.len() < rest.len() {
            if let Some(pipe) = trimmed.find('|') {
                let after = trimmed[pipe + 1..].trim_start();
                if after.starts_with(tail) {
                    return true;
                }
            }
        }
        cursor = start + head.len();
    }
    false
}

fn word_occurs_at(lower: &str, index: usize, word: &str) -> bool {
    let bytes = lower.as_bytes();
    if !lower[index..].starts_with(word) {
        return false;
    }
    index == 0 || !(bytes[index - 1].is_ascii_alphanumeric() || bytes[index - 1] == b'_')
}

fn blocked_type_pattern(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if pipe_to_shell(&lower, "curl", "bash") {
        return Some(BLOCKED_TYPE_PATTERNS[0]);
    }
    if pipe_to_shell(&lower, "curl", "sh") {
        return Some(BLOCKED_TYPE_PATTERNS[1]);
    }
    if pipe_to_shell(&lower, "wget", "bash") {
        return Some(BLOCKED_TYPE_PATTERNS[2]);
    }
    // \bsudo\s+rm\s+-[rf]
    let mut cursor = 0;
    while let Some(offset) = lower[cursor..].find("sudo") {
        let index = cursor + offset;
        if word_occurs_at(&lower, index, "sudo") {
            let rest = &lower[index + 4..];
            let trimmed = rest.trim_start();
            if trimmed.len() < rest.len() && trimmed.starts_with("rm") {
                let after_rm = &trimmed[2..];
                let after_ws = after_rm.trim_start();
                if after_ws.len() < after_rm.len() {
                    let bytes = after_ws.as_bytes();
                    if bytes.len() >= 2
                        && bytes[0] == b'-'
                        && (bytes[1] == b'r' || bytes[1] == b'f')
                    {
                        return Some(BLOCKED_TYPE_PATTERNS[3]);
                    }
                }
            }
        }
        cursor = index + 4;
    }
    // \brm\s+-rf\s+/\s*$
    let tail = lower.trim_end();
    let mut cursor = 0;
    while let Some(offset) = tail[cursor..].find("rm") {
        let index = cursor + offset;
        if word_occurs_at(tail, index, "rm") {
            let rest = &tail[index + 2..];
            let trimmed = rest.trim_start();
            if trimmed.len() < rest.len() && trimmed.starts_with("-rf") {
                let after_rm = &trimmed[3..];
                let after_ws = after_rm.trim_start();
                if after_ws.len() < after_rm.len() && after_ws == "/" {
                    return Some(BLOCKED_TYPE_PATTERNS[4]);
                }
            }
        }
        cursor = index + 2;
    }
    let compact: String = lower.chars().filter(|ch| !ch.is_whitespace()).collect();
    if compact.contains(":(){:|:&}") {
        return Some(BLOCKED_TYPE_PATTERNS[5]);
    }
    None
}

fn computer_use_handler(
    shared: &Arc<SharedState>,
    context: &ToolContext,
    arguments: &Value,
) -> Result<Value, ToolError> {
    context.check()?;
    let action = str_arg(arguments, "action").unwrap_or_default();
    // Hard-blocked input is refused before any host probe, exactly as the
    // oracle refuses it before approval/backend dispatch.
    if action == "key" {
        let keys = str_arg(arguments, "keys").unwrap_or_default();
        if keys.trim().is_empty() {
            return Err(invalid("key needs keys, e.g. 'cmd+s' or 'return'."));
        }
        if let Some(blocked) = blocked_key_combo(keys) {
            let rendered = blocked
                .iter()
                .map(|part| py_repr(part))
                .collect::<Vec<_>>()
                .join(", ");
            return Ok(json!({
                "error": format!("blocked key combo: [{rendered}]"),
                "hint": "Destructive system shortcuts are hard-blocked.",
            }));
        }
    }
    if action == "type" {
        let text = str_arg(arguments, "text");
        if text.is_none() {
            return Err(invalid("type needs the text to type."));
        }
        if let Some(text) = text {
            if let Some(pattern) = blocked_type_pattern(text) {
                return Ok(json!({
                    "error": format!("blocked pattern in type text: {}", py_repr(pattern)),
                    "hint": "Dangerous shell patterns cannot be typed via computer_use.",
                }));
            }
        }
    }
    if action == "wait" && arguments.get("seconds").is_none() {
        return Err(invalid("wait needs seconds."));
    }
    if arguments
        .get("bring_to_front")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && str_arg(arguments, "delivery_mode").unwrap_or("background") != "foreground"
    {
        return Ok(json!({
            "error": "bring_to_front requires delivery_mode='foreground'",
            "code": "bring_to_front_requires_foreground",
        }));
    }
    if action == "drag" {
        let has_elements = arguments
            .get("from_element")
            .is_some_and(|value| !value.is_null())
            && arguments
                .get("to_element")
                .is_some_and(|value| !value.is_null());
        let src = arguments
            .get("from_coordinate")
            .and_then(Value::as_array)
            .filter(|value| !value.is_empty());
        let dst = arguments
            .get("to_coordinate")
            .and_then(Value::as_array)
            .filter(|value| !value.is_empty());
        if !has_elements && !(src.is_some() && dst.is_some()) {
            return Ok(json!({
                "error": "drag requires from_coordinate/to_coordinate or from_element/to_element",
            }));
        }
    }
    if let Some(modifiers) = arguments.get("modifiers").and_then(Value::as_array) {
        for modifier in modifiers {
            let name = modifier.as_str().unwrap_or_default();
            if !COMPUTER_USE_MODIFIERS.contains(&name) {
                return Err(ToolError::new(
                    ToolErrorCode::ArgumentRange,
                    format!("argument 'modifiers' contains an unknown modifier '{name}'"),
                ));
            }
        }
    }
    // Fail closed without a desktop host: never synthesize mouse/keyboard
    // (or screenshot) success on a headless CLI.
    require_host(
        shared,
        context,
        "computer_use",
        "cua-driver computer-use backend",
        arguments,
    )
}

fn computer_use_schema() -> ToolSchema {
    ToolSchema::new()
        .property_documented(
            "action",
            PropertySchema::plain_string_enum(COMPUTER_USE_ACTIONS),
            "Which action to perform. `capture` is free (no side effects); all other actions require approval unless auto-approved.",
        )
        .property_default("mode", PropertySchema::plain_string_enum(&["som", "vision", "ax"]), "Capture mode.", json!("som"))
        .property_documented("app", PropertySchema::plain_string(), "Optional app (name or bundle ID); 'screen'/'desktop' for the full-screen/OS surfaces.")
        .property_documented("pid", PropertySchema::integer(0, i64::MAX), "Optional exact process target for capture.")
        .property_documented("window_id", PropertySchema::integer(0, i64::MAX), "Optional exact native window target for capture.")
        .property_documented("element", PropertySchema::integer(0, i64::MAX), "1-based SOM index from the last capture.")
        .property_documented("coordinate", PropertySchema::integer_array_bounded(2, 2), "Pixel coordinates [x, y] relative to the captured window.")
        .property_default("button", PropertySchema::plain_string_enum(&["left", "right", "middle"]), "Mouse button.", json!("left"))
        .property_documented("modifiers", PropertySchema::string_array(16, 16), "Modifier keys held during the action.")
        .property_documented("from_element", PropertySchema::integer(0, i64::MAX), "Source element index (drag).")
        .property_documented("to_element", PropertySchema::integer(0, i64::MAX), "Target element index (drag).")
        .property_documented("from_coordinate", PropertySchema::integer_array_bounded(2, 2), "Source [x,y] (drag).")
        .property_documented("to_coordinate", PropertySchema::integer_array_bounded(2, 2), "Target [x,y] (drag).")
        .property_documented("direction", PropertySchema::plain_string_enum(&["up", "down", "left", "right"]), "Scroll direction.")
        .property_default("amount", PropertySchema::integer(-100_000, 100_000), "Scroll wheel ticks.", json!(3))
        .property_documented("value", PropertySchema::string(0, 4096), "For set_value: the value to set.")
        .property_documented("text", PropertySchema::string(0, 8192), "Text to type.")
        .property_documented("keys", PropertySchema::plain_string(), "Key combo, e.g. 'cmd+s'. Use '+' to combine.")
        .property_documented("seconds", PropertySchema::number(0.0, 30.0), "wait: seconds to pause.")
        .property_default("raise_window", PropertySchema::boolean(), "focus_app only: bring the window to front.", json!(false))
        .property_default("delivery_mode", PropertySchema::plain_string_enum(&["background", "foreground"]), "Input delivery mode.", json!("background"))
        .property_default("bring_to_front", PropertySchema::boolean(), "Only valid with delivery_mode='foreground'.", json!(false))
        .property_documented("capture_after", PropertySchema::boolean(), "Take a follow-up capture after the action.")
        .require("action")
}

// ── Registration ────────────────────────────────────────────────────────────

/// Register the eleven desktop-bridge tools against `config`.
///
/// `set_theme`, `show_tip`, and `desktop_preview` execute against the local
/// state seam; the other eight validate and then require a desktop host.
pub(super) fn register_desktop_tools(
    registry: &mut ToolRegistry,
    config: &DesktopBridgeConfig,
) -> Result<(), RegistryError> {
    let shared = Arc::new(SharedState {
        config: config.clone(),
        lock: Mutex::new(()),
    });
    let scopes: &[Scope] = &[Scope::Local, Scope::Hosted];

    let state = Arc::clone(&shared);
    registry.register(
        "set_theme",
        "Change how the Hermes desktop app looks: accent colour, light/dark mode, layout. Pass the values to apply them now; pass picker instead to show the user a picker card. This headless CLI persists applied values to its bridge state and reports applied_to_desktop_ui=false.",
        set_theme_schema(),
        scopes,
        move |context, arguments| set_theme_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "show_tip",
        "Point at one desktop UI element with a small arrow bubble (no dimming or tour). Get selectors from gui_tour action='targets', prefer stable:true, never guess. This headless CLI records the tip in its bridge state and reports shown_in_desktop_ui=false.",
        show_tip_schema(),
        scopes,
        move |context, arguments| show_tip_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "desktop_preview",
        "Open, close, or read the preview pane beside the chat. open: show a web URL (bare domains fine), a localhost dev server, or a file path. close: dismiss the whole pane, or one tab via url. read: what the pane currently shows; a file tab answers identity only. In this headless CLI, open/close/file-read operate on the persisted preview state; reading a URL tab requires a desktop host.",
        desktop_preview_schema(),
        scopes,
        move |context, arguments| desktop_preview_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "annotate_preview",
        "Highlight preview-pane elements with lasting marks. Use the refs from drive_preview action='elements'. Requires a live desktop preview page (desktop host).",
        annotate_preview_schema(),
        scopes,
        move |context, arguments| annotate_preview_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "drive_preview",
        "Use the desktop preview-pane page: log in, fill forms, click through flows. ALWAYS start with action='elements'. Requires a live desktop preview page (desktop host).",
        drive_preview_schema(),
        scopes,
        move |context, arguments| drive_preview_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "focus_pane",
        "Show a desktop pane: chat, files, terminal, review (git diff) or sessions. Requires the desktop app (desktop host).",
        focus_pane_schema(),
        scopes,
        move |context, arguments| focus_pane_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "gui_tour",
        "Run a guided desktop GUI tour: dim the screen, highlight elements, add popovers. Requires the desktop app (desktop host).",
        gui_tour_schema(),
        scopes,
        move |context, arguments| gui_tour_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "read_terminal",
        "Read the in-app terminal pane beside this chat. Requires the desktop renderer's terminal buffer (desktop host).",
        read_terminal_schema(),
        scopes,
        move |context, arguments| read_terminal_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "read_window_below",
        "Identify the app window behind the Hermes desktop window. Requires native window enumeration (desktop host).",
        ToolSchema::new(),
        scopes,
        move |context, arguments| read_window_below_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "close_terminal",
        "Hide a background process's desktop terminal tab; the process keeps running. Requires the desktop app's terminal.close sink (desktop host). To stop the process, use process(action='kill') instead.",
        close_terminal_schema(),
        scopes,
        move |context, arguments| close_terminal_handler(&state, context, arguments),
    )?;

    let state = Arc::clone(&shared);
    registry.register(
        "computer_use",
        "Drive the desktop via cua-driver: screenshots, mouse, keyboard, scroll, drag. macOS, Windows, and Linux. Requires a desktop host computer-use backend; on a headless CLI this fails closed with unsupported_host and synthesizes no input.",
        computer_use_schema(),
        scopes,
        move |context, arguments| computer_use_handler(&state, context, arguments),
    )?;

    Ok(())
}
