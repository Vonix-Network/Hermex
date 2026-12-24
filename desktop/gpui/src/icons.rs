//! Embedded monochrome SVG icons, tinted by GPUI `text_color`.

use std::borrow::Cow;

use gpui::{prelude::*, px, svg, Hsla, SharedString};

pub struct Assets;

macro_rules! icons {
    ($($name:literal => $file:literal),* $(,)?) => {
        impl gpui::AssetSource for Assets {
            fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
                let data: &'static [u8] = match path {
                    $($name => include_bytes!(concat!(env!("CARGO_MANIFEST_DIR"), "/assets/icons/", $file)),)*
                    _ => return Ok(None),
                };
                Ok(Some(Cow::Borrowed(data)))
            }

            fn list(&self, _path: &str) -> gpui::Result<Vec<SharedString>> {
                Ok(vec![$(SharedString::from(concat!("icons/", $file))),*])
            }
        }
    };
}

icons! {
    "icons/plus.svg" => "plus.svg",
    "icons/plus-composer.svg" => "plus-composer.svg",
    "icons/mic-composer.svg" => "mic-composer.svg",
    "icons/chevron-down-composer.svg" => "chevron-down-composer.svg",
    "icons/waveform-composer.svg" => "waveform-composer.svg",
    "icons/chevron-down-caret.svg" => "chevron-down-caret.svg",
    "icons/arrow-up.svg" => "arrow-up.svg",
    "icons/stop.svg" => "stop.svg",
    "icons/paperclip.svg" => "paperclip.svg",
    "icons/settings.svg" => "settings.svg",
    "icons/chat.svg" => "chat.svg",
    "icons/chevron-down.svg" => "chevron-down.svg",
    "icons/chevron-right.svg" => "chevron-right.svg",
    "icons/x.svg" => "x.svg",
    "icons/minus.svg" => "minus.svg",
    "icons/maximize.svg" => "maximize.svg",
    "icons/logo.svg" => "logo.svg",
    "icons/sun.svg" => "sun.svg",
    "icons/moon.svg" => "moon.svg",
    "icons/monitor.svg" => "monitor.svg",
    "icons/refresh.svg" => "refresh.svg",
    "icons/trash.svg" => "trash.svg",
    "icons/copy.svg" => "copy.svg",
    "icons/check.svg" => "check.svg",
    "icons/search.svg" => "search.svg",
    "icons/file.svg" => "file.svg",
    "icons/clock.svg" => "clock.svg",
    "icons/alert.svg" => "alert.svg",
    "icons/eye.svg" => "eye.svg",
    "icons/eye-off.svg" => "eye-off.svg",
    "icons/sidebar.svg" => "sidebar.svg",
    "icons/terminal.svg" => "terminal.svg",
    "icons/sliders.svg" => "sliders.svg",
    "icons/shield.svg" => "shield.svg",
    "icons/edit.svg" => "edit.svg",
    "icons/pencil-pixel.svg" => "pencil-pixel.svg",
    "icons/corner-up-left.svg" => "corner-up-left.svg",
    "icons/undo.svg" => "undo.svg",
    "icons/bot.svg" => "bot.svg",
    "icons/agent-card.png" => "agent-card.png",
    "icons/agent-card-light.png" => "agent-card-light.png",
    "icons/agent-orb.png" => "agent-orb.png",
    "icons/wing-badge.png" => "wing-badge.png",
    "icons/noise-sidebar-light.png" => "noise-sidebar-light.png",
    "icons/noise-sidebar-dark.png" => "noise-sidebar-dark.png",
    "icons/noise-stage-light.png" => "noise-stage-light.png",
    "icons/noise-128-stage-light-conv.png" => "noise-128-stage-light-conv.png",
    "icons/noise-128-stage-dark.png" => "noise-128-stage-dark.png",
    "icons/noise-128-rail-dark.png" => "noise-128-rail-dark.png",
    "icons/send.svg" => "send.svg",
    "icons/dots.svg" => "dots.svg",
    "icons/dots-vertical.svg" => "dots-vertical.svg",
    "icons/filter.svg" => "filter.svg",
    "icons/mic.svg" => "mic.svg",
    "icons/waveform.svg" => "waveform.svg",
    "icons/folder.svg" => "folder.svg",
    "icons/bell.svg" => "bell.svg",
    "icons/plug.svg" => "plug.svg",
    "icons/store.svg" => "store.svg",
    "icons/book.svg" => "book.svg",
    "icons/inbox.svg" => "inbox.svg",
    "icons/users.svg" => "users.svg",
    "icons/layout-left.svg" => "layout-left.svg",
    "icons/layout-right.svg" => "layout-right.svg",
    "icons/star.svg" => "star.svg",
    "icons/globe.svg" => "globe.svg",
    "icons/chat-plus.svg" => "chat-plus.svg",
    "icons/panel.svg" => "panel.svg",
    "icons/chevron-up.svg" => "chevron-up.svg",
    "icons/message.svg" => "message.svg",
    "icons/message-plus.svg" => "message-plus.svg",
    "icons/circle-square.svg" => "circle-square.svg",
    "icons/arrow-bar-left.svg" => "arrow-bar-left.svg",
    "icons/sidebar-right.svg" => "sidebar-right.svg",
    "icons/hash.svg" => "hash.svg",
    "icons/shield-off.svg" => "shield-off.svg",
    "icons/rail-robot.svg" => "rail-robot.svg",
    "icons/panel-square.svg" => "panel-square.svg",
    "icons/wing.svg" => "wing.svg",
    "icons/coins.svg" => "coins.svg",
    "icons/archive.svg" => "archive.svg",
    "icons/upload.svg" => "upload.svg",
    "icons/cpu.svg" => "cpu.svg",
    "icons/zap.svg" => "zap.svg",
    "icons/colors-swatch.svg" => "colors-swatch.svg",
    "icons/keyboard.svg" => "keyboard.svg",
    "icons/server.svg" => "server.svg",
    "icons/chart-line.svg" => "chart-line.svg",
    "icons/circle-info.svg" => "circle-info.svg",
    "icons/book-open.svg" => "book-open.svg",
    "icons/external-link.svg" => "external-link.svg",
    "icons/settings-cog.svg" => "settings-cog.svg",
    "icons/search-lucide.svg" => "search-lucide.svg",
    "icons/filter-list.svg" => "filter-list.svg",
    "icons/star-pixel.svg" => "star-pixel.svg",
    "icons/check-pixel.svg" => "check-pixel.svg",
    "icons/refresh-sync.svg" => "refresh-sync.svg",
}

/// Render an embedded icon at `size` px, tinted with `color`.
#[track_caller]
pub fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    svg().path(path).size(px(size)).text_color(color)
}

/// Browser-style `background-repeat` for the 128px noise tiles: an absolutely
/// positioned `rows × cols` grid of the tile image anchored at the panel's
/// top-left (CSS `0 0 / 128px repeat`). Callers clip via an ancestor's
/// `overflow_hidden`.
pub fn noise_grid(path: &'static str, rows: usize, cols: usize) -> gpui::AnyElement {
    use gpui::{div, prelude::*, px};
    let mut grid = div().absolute().top(px(0.)).left(px(0.)).flex().flex_col();
    for _ in 0..rows {
        let mut row = div().flex().flex_row();
        for _ in 0..cols {
            row = row.child(gpui::img(path).w(px(128.)).h(px(128.)).flex_none());
        }
        grid = grid.child(row);
    }
    grid.into_any_element()
}
