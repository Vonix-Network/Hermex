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
    "icons/bot.svg" => "bot.svg",
    "icons/send.svg" => "send.svg",
}

/// Render an embedded icon at `size` px, tinted with `color`.
#[track_caller]
pub fn icon(path: &'static str, size: f32, color: Hsla) -> gpui::Svg {
    svg().path(path).size(px(size)).text_color(color)
}
