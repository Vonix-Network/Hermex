//! Shared layout constants and platform font helpers.

use gpui::{font, Font, FontWeight, SharedString};

/// Height of the custom window titlebar, in logical pixels.
pub const TITLEBAR_HEIGHT: f32 = 40.0;
/// Sidebar width from upstream `styles.css` (`--sidebar-width: 14.8125rem` at 16px root).
pub const SIDEBAR_WIDTH: f32 = 237.0;
/// Base body font size (upstream `body { font-size: 0.8125rem }`).
pub const BODY_TEXT: f32 = 13.0;
/// Upstream body line-height: 0.8125rem * 1.55.
pub const BODY_LINE_HEIGHT: f32 = 20.15;
/// Secondary/small UI text.
pub const SMALL_TEXT: f32 = 11.5;
/// Default control corner radius (upstream `--radius` family around 8px).
pub const RADIUS: f32 = 8.0;
/// Standard horizontal page padding.
pub const PAGE_PADDING: f32 = 20.0;

/// UI sans family. Inter/JetBrains are not bundled in this build; use platform-native UI
/// fonts so text shaping works on the three CI targets without shipping font binaries.
pub fn ui_family() -> SharedString {
    if cfg!(target_os = "macos") {
        ".SystemUIFont".into()
    } else if cfg!(windows) {
        "Segoe UI".into()
    } else {
        "DejaVu Sans".into()
    }
}

/// Monospace family for code blocks, tool IO, and terminal-like surfaces.
pub fn mono_family() -> SharedString {
    if cfg!(target_os = "macos") {
        "Menlo".into()
    } else if cfg!(windows) {
        "Consolas".into()
    } else {
        "DejaVu Sans Mono".into()
    }
}

pub fn ui_font(weight: FontWeight) -> Font {
    let mut font = font(ui_family());
    font.weight = weight;
    font
}

pub fn mono_font(weight: FontWeight) -> Font {
    let mut font = font(mono_family());
    font.weight = weight;
    font
}

/// Common window size used for parity screenshots.
pub const DEFAULT_WIDTH: f32 = 1280.0;
pub const DEFAULT_HEIGHT: f32 = 780.0;
pub const MIN_WIDTH: f32 = 960.0;
pub const MIN_HEIGHT: f32 = 620.0;
