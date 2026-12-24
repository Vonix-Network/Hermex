//! Shared layout constants and platform font helpers.

use gpui::{font, Font, FontWeight, SharedString};

/// Height of the workspace tab bar, in logical pixels (portal titlebar band).
pub const TITLEBAR_HEIGHT: f32 = 48.0;
/// Global navigation rail width.
pub const RAIL_WIDTH: f32 = 200.0;
/// Chat sidebar width inside the workspace frame.
pub const SIDEBAR_WIDTH: f32 = 340.0;
/// Base body font size (redesign `--portal-type-body-size`).
pub const BODY_TEXT: f32 = 14.0;
/// Secondary/small UI text.
pub const SMALL_TEXT: f32 = 12.0;
/// Default control corner radius (portal control radius 3px; cards use larger radii).
pub const RADIUS: f32 = 3.0;
/// Standard horizontal page padding.
pub const PAGE_PADDING: f32 = 20.0;

/// UI sans family: Mona Sans (bundled OFL stand-in for Aeonik, registered in `main.rs`).
pub fn ui_family() -> SharedString {
    "Mona Sans".into()
}

/// Monospace family for code blocks, tool IO, and terminal-like surfaces.
pub fn mono_family() -> SharedString {
    "JetBrains Mono".into()
}

/// Display family (H1s, wordmark, panel titles): Oswald.
pub fn display_family() -> SharedString {
    "Oswald".into()
}

pub fn display_font(weight: FontWeight) -> Font {
    let mut font = font(display_family());
    font.weight = weight;
    font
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

/// `font-variant-numeric: tabular-nums` for metadata/timestamps.
pub fn tabular_nums() -> gpui::FontFeatures {
    gpui::FontFeatures(std::sync::Arc::new(vec![("tnum".to_owned(), 1)]))
}

/// Common window size used for parity screenshots.
pub const DEFAULT_WIDTH: f32 = 1280.0;
pub const DEFAULT_HEIGHT: f32 = 780.0;
pub const MIN_WIDTH: f32 = 960.0;
pub const MIN_HEIGHT: f32 = 620.0;
