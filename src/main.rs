#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod copy;
mod files;
mod monitor;
mod secret;
mod ssh;
mod store;
mod term;
mod term_view;
mod transfer;
mod trash;
mod ui;

use gpui::{
    App, AppContext as _, Bounds, KeyBinding, TitlebarOptions, WindowBounds, WindowOptions,
    actions, point, px, size,
};
use gpui_component::{Root, Theme, ThemeMode};

actions!(ssh_tool, [Quit]);

fn main() {
    gpui_platform::application()
        .with_assets(ui::Assets)
        .run(|cx: &mut App| {
            gpui_component::init(cx);
            Theme::change(ThemeMode::Light, None, cx);
            ui::paint_library(cx);
            term_view::init(cx);
            app::init(cx);

            cx.on_action(|_: &Quit, cx| cx.quit());
            #[cfg(target_os = "macos")]
            cx.bind_keys([KeyBinding::new("cmd-q", Quit, None)]);
            #[cfg(not(target_os = "macos"))]
            cx.bind_keys([KeyBinding::new("alt-f4", Quit, None)]);
            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let bounds = Bounds::centered(None, size(px(1180.), px(761.)), cx);
            let options = WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(960.), px(620.))),
                titlebar: Some(TitlebarOptions {
                    title: Some(copy::APP_NAME.into()),
                    appears_transparent: cfg!(target_os = "macos"),
                    traffic_light_position: Some(point(px(10.), px(10.))),
                }),
                ..Default::default()
            };
            let window = cx.open_window(options, |window, cx| {
                let view = cx.new(|cx| app::AppView::new(window, cx));
                #[cfg(feature = "selftest")]
                app::selftest::start(&view, window, cx);
                cx.new(|cx| Root::new(view, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(err) = window.await {
                    eprintln!("窗口打不开：{err:#}");
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });
}
