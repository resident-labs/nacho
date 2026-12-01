mod app;
mod assets;
mod client;
mod file_preview;
mod keybindings;
mod media;
mod remote_image;
mod render_anim;
mod render_chat_list;
mod render_composer;
mod render_content;
mod render_controls;
mod render_dnd;
mod render_layout;
mod suggest;
mod theme;
mod transport;
mod ui_renderer;

use std::sync::Arc;

use gpui::{
    App, AppContext as _, Bounds, TitlebarOptions, WindowBounds, WindowDecorations, WindowOptions,
    point, px, size,
};
use gpui_component::Root;

use crate::app::NachoApp;
use crate::theme::{NachoThemeMode, apply_gpui_theme};
use crate::transport::parse_launch_args;

fn main() {
    let launch_mode = parse_launch_args(std::env::args().skip(1));
    let Ok(runtime) = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    else {
        eprintln!("failed to initialize tokio runtime");
        return;
    };
    let runtime = Arc::new(runtime);

    gpui_platform::application()
        .with_assets(assets::NachoAssets)
        .run(move |cx: &mut App| {
            gpui_component::init(cx);
            apply_gpui_theme(NachoThemeMode::Dark, cx);

            let bounds = Bounds::centered(None, size(px(1360.), px(860.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_decorations: Some(WindowDecorations::Client),
                titlebar: Some(TitlebarOptions {
                    title: Some("Nacho".into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(12.), px(17.))),
                }),
                app_id: Some("nacho".to_owned()),
                ..Default::default()
            };

            let rt = Arc::clone(&runtime);
            let mode = launch_mode.clone();
            if let Err(err) = cx.open_window(options, move |window, cx| {
                let view = cx.new(|cx| NachoApp::new(Arc::clone(&rt), mode, window, cx));
                cx.new(|cx| Root::new(view, window, cx))
            }) {
                eprintln!("failed to open Nacho window: {err}");
                cx.quit();
                return;
            }
            cx.activate(true);
        });
}
