//! Hermex native desktop GUI (GPUI, pure Rust).
//!
//! Starts the in-process Hermex web backend + gateway and opens the native window.

mod app;
mod backend;
mod chat;
mod icons;
mod markdown;
mod settings;
mod sidebar;
mod style;
mod text_input;
mod theme;

use gpui::{
    px, App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowDecorations,
    WindowOptions,
};

use app::{window_size, HermexApp, StartupOptions};
use backend::Backend;
use style::{MIN_HEIGHT, MIN_WIDTH};
use text_input::init_key_bindings;

const USAGE: &str = "\
hermex-gpui \u{2014} Hermex native desktop GUI

USAGE:
    hermex-gpui [OPTIONS]

OPTIONS:
    --fixture                 Use an isolated fixture profile (temp HERMEX_HOME)
    --size WxH                Initial window size, e.g. 1280x780
    --theme <preset>          nous|github|catppuccin|everforest|solarized|midnight|ember|mono|cyberpunk|slate
    --mode <mode>             system|light|dark
    --view <chat|settings[:tab]>
    --session <id|first|latest>
    --new-chat                Open an empty chat instead of a recent session
    --model-picker            Open the model picker on launch
    -h, --help                Show this help
";

fn main() {
    let mut options = StartupOptions::default();
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        let next = |index: &mut usize| -> Option<String> {
            *index += 1;
            args.get(*index).cloned()
        };
        match arg {
            "-h" | "--help" => {
                print!("{USAGE}");
                return;
            }
            "--fixture" => options.fixture = true,
            "--new-chat" => options.new_chat = true,
            "--model-picker" => options.model_picker_open = true,
            "--size" => {
                if let Some(value) = next(&mut index) {
                    let mut parts = value.split(['x', 'X']);
                    if let (Some(w), Some(h)) = (parts.next(), parts.next()) {
                        if let (Ok(w), Ok(h)) = (w.parse::<f32>(), h.parse::<f32>()) {
                            options.width = Some(w);
                            options.height = Some(h);
                        }
                    }
                }
            }
            "--theme" => options.theme = next(&mut index),
            "--mode" => options.mode = next(&mut index),
            "--view" => options.view = next(&mut index),
            "--session" => options.session = next(&mut index),
            other => {
                eprintln!("hermex-gpui: unknown argument `{other}`\n\n{USAGE}");
                std::process::exit(2);
            }
        }
        index += 1;
    }

    let backend = match Backend::start(options.fixture) {
        Ok(backend) => backend,
        Err(error) => {
            eprintln!("hermex-gpui: failed to start backend: {error}");
            std::process::exit(1);
        }
    };

    let (width, height) = window_size(&options);

    gpui_platform::application()
        .with_assets(icons::Assets)
        .run(move |cx: &mut App| {
            init_key_bindings(cx);
            cx.set_text_rendering_mode(gpui::TextRenderingMode::Subpixel);
            let fonts: Vec<std::borrow::Cow<'static, [u8]>> = vec![
                std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/MonaSans-Regular.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/MonaSans-Medium.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/MonaSans-SemiBold.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!(
                    "../assets/fonts/MonaSans-SemiBoldItalic.ttf"
                )),
                std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/MonaSans-Bold.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/Oswald-Regular.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!("../assets/fonts/NotoSansThai.ttf")),
                std::borrow::Cow::Borrowed(include_bytes!(
                    "../assets/fonts/JetBrainsMono-Regular.ttf"
                )),
                std::borrow::Cow::Borrowed(include_bytes!(
                    "../assets/fonts/JetBrainsMono-Bold.ttf"
                )),
                std::borrow::Cow::Borrowed(include_bytes!(
                    "../assets/fonts/JetBrainsMono-Italic.ttf"
                )),
            ];
            if let Err(error) = cx.text_system().add_fonts(fonts) {
                eprintln!("hermex-gpui: font registration failed: {error}");
            }
            let window_size = gpui::size(px(width), px(height));
            let window_options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
                    None,
                    window_size,
                    cx,
                ))),
                titlebar: Some(TitlebarOptions {
                    title: Some("Hermex".into()),
                    appears_transparent: true,
                    traffic_light_position: None,
                }),
                app_owns_titlebar_drag: true,
                window_min_size: Some(gpui::size(px(MIN_WIDTH), px(MIN_HEIGHT))),
                window_decorations: Some(WindowDecorations::Client),
                app_id: Some("network.vonix.hermex".to_owned()),
                ..Default::default()
            };

            let backend_for_window = backend.clone();
            let options_for_window = options.clone();
            let opened = cx.open_window(window_options, move |window, cx| {
                cx.new(|cx| HermexApp::new(backend_for_window, options_for_window, window, cx))
            });
            opened.detach();
            cx.activate(true);
        });
}
