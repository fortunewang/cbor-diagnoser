mod app;
mod cdn_highlighter;

use std::path::PathBuf;

use app::{APP_TITLE, AppView, OpenFile, SaveAsFile, SaveFile, ToggleSoftWrap};
use gpui_kit::*;

/// Keep the window wide enough for the header controls and tall enough for a
/// useful editor viewport; the layout itself also degrades gracefully below
/// these values (titles truncate, status text ellipsizes).
const MIN_WINDOW_WIDTH: f32 = 720.0;
const MIN_WINDOW_HEIGHT: f32 = 480.0;

#[cfg(target_os = "macos")]
const KEY_OPEN: &str = "cmd-o";
#[cfg(target_os = "macos")]
const KEY_SAVE: &str = "cmd-s";
#[cfg(target_os = "macos")]
const KEY_SAVE_AS: &str = "cmd-shift-s";

#[cfg(not(target_os = "macos"))]
const KEY_OPEN: &str = "ctrl-o";
#[cfg(not(target_os = "macos"))]
const KEY_SAVE: &str = "ctrl-s";
#[cfg(not(target_os = "macos"))]
const KEY_SAVE_AS: &str = "ctrl-shift-s";

const KEY_TOGGLE_SOFT_WRAP: &str = "alt-z";

fn main() {
    let initial_path = std::env::args_os().nth(1).map(PathBuf::from);

    gpui_kit::application()
        .with_assets(gpui_kit::assets::Assets)
        .run(move |cx| {
            gpui_kit::init(cx);
            // The whole UI is Chinese, so built-in component strings (such as
            // the editor context menu's 剪切 / 复制 / 粘贴 / 全选) follow suit.
            gpui_kit::component::set_locale("zh-CN");
            cdn_highlighter::init(cx);
            cx.bind_keys([
                KeyBinding::new(KEY_OPEN, OpenFile, None),
                KeyBinding::new(KEY_SAVE, SaveFile, None),
                KeyBinding::new(KEY_SAVE_AS, SaveAsFile, None),
                KeyBinding::new(KEY_TOGGLE_SOFT_WRAP, ToggleSoftWrap, None),
            ]);
            cx.activate(true);

            let bounds = Bounds::centered(None, size(px(1240.), px(820.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(MIN_WINDOW_WIDTH), px(MIN_WINDOW_HEIGHT))),
                titlebar: Some(TitlebarOptions {
                    title: Some(APP_TITLE.into()),
                    ..Default::default()
                }),
                ..Default::default()
            };
            let path = initial_path.clone();

            gpui_kit::open_window(options, cx, move |window, cx| {
                cx.new(|cx| AppView::new(path, window, cx))
            })
            .detach_and_log_err(cx);
        });
}
