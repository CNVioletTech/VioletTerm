#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod agent;
mod ai;
mod app;
mod backup;
mod copy;
mod editor;
mod files;
mod forward;
mod i18n;
mod migrate;
mod monitor;
mod proxy;
mod pty;
mod rdp;
mod secret;
mod serial;
mod ssh;
mod ssh_config;
mod store;
mod sync;
mod sync_crypto;
mod telnet;
mod term;
mod term_assist;
mod term_transfer;
mod term_view;
mod theme;
mod totp;
mod transfer;
mod trash;
mod trzsz;
mod ui;
mod update;
mod zmodem;

use gpui::{
    AnyWindowHandle, App, AppContext as _, Bounds, TitlebarOptions, WeakEntity, WindowBounds,
    WindowOptions, point, px, size,
};
use gpui_component::Root;
use std::{cell::RefCell, rc::Rc, time::Duration};

fn main() {
    gpui_platform::application()
        .with_assets(ui::Assets)
        .run(|cx: &mut App| {
            gpui_component::init(cx);
            let initial_settings = store::Settings::open(&store::data_dir());
            term::set_live_prefs(
                initial_settings.copy_on_select,
                initial_settings.osc52_clipboard,
                initial_settings.click_open_url,
            );
            term_assist::set_live_assist(
                initial_settings.term_ghost_text,
                initial_settings.term_highlight,
                &initial_settings.highlight_rules,
            );
            let initial_lang = initial_settings.language.resolve(i18n::detect_system());
            i18n::apply_language(initial_lang, cx);
            ui::apply_theme(theme::ThemeId::Cloud, cx);
            term_view::init(cx);
            app::init(cx);

            #[cfg(target_os = "macos")]
            app::refresh_menus(cx);

            let main_slot: Rc<RefCell<Option<(AnyWindowHandle, WeakEntity<app::AppView>)>>> =
                Rc::default();

            {
                let main_slot = main_slot.clone();
                cx.on_action(move |_: &app::Quit, cx| {
                    let target = main_slot.borrow().clone();
                    if let Some((handle, view)) = target {
                        // 菜单栏或全局快捷键触发时当前窗口正被 GPUI 借走，推到这一拍末尾再改窗口状态。
                        cx.defer(move |cx| {
                            if handle
                                .update(cx, |_, window, cx| {
                                    let _ = view.update(cx, |this, cx| {
                                        this.request_quit(window, cx)
                                    });
                                })
                                .is_err()
                            {
                                cx.quit();
                            }
                        });
                        return;
                    }
                    cx.quit();
                });
            }

            {
                let main_slot = main_slot.clone();
                cx.on_action(move |_: &app::OpenSettings, cx| {
                    let target = main_slot.borrow().clone();
                    if let Some((handle, view)) = target {
                        cx.defer(move |cx| {
                            let _ = handle.update(cx, |_, window, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.open_preferences(window, cx)
                                });
                            });
                        });
                    }
                });
            }

            // 兜底：如果用户从 Mac 程序坞右键直接退出（绕过 Cmd+Q 和窗口关闭按钮），
            // 还是停下传输并把服务器上的半截文件删干净。
            // GPUI 只给 on_app_quit 的异步收尾留 200 毫秒，这里直接同步等，最多 3 秒。
            {
                let main_slot = main_slot.clone();
                cx.on_app_quit(move |cx| {
                    let view = main_slot.borrow().as_ref().map(|(_, view)| view.clone());
                    let forced = view
                        .as_ref()
                        .and_then(|view| {
                            view.update(cx, |this, cx| {
                                this.stop_all_loggers(cx);
                                let forced = this.is_force_quitting();
                                if !forced && this.has_unfinished(cx) {
                                    this.stop_all_transfers(cx);
                                }
                                forced
                            })
                            .ok()
                        })
                        .unwrap_or(false);
                    if !forced && !transfer::is_idle() {
                        transfer::wait_idle(Duration::from_secs(3));
                    }
                    if !forced && !forward::is_idle() {
                        forward::wait_idle(Duration::from_secs(2));
                    }
                    rdp::cleanup_all_temp_files();
                    editor::cleanup_all_temp_dirs();
                    async {}
                })
                .detach();
            }

            cx.on_window_closed(|cx, _| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();

            let bounds = Bounds::centered(None, size(px(1180.), px(761.)), cx);
            let options = WindowOptions {
                app_id: Some("tech.cnviolet.violetterm".into()),
                window_decorations: cfg!(target_os = "linux")
                    .then_some(gpui::WindowDecorations::Client),
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                window_min_size: Some(size(px(960.), px(620.))),
                titlebar: Some(TitlebarOptions {
                    title: Some(copy::app_name().into()),
                    appears_transparent: true,
                    traffic_light_position: Some(point(px(10.), px(10.))),
                }),
                ..Default::default()
            };
            let slot = main_slot.clone();
            let window = cx.open_window(options, move |window, cx| {
                let view = cx.new(|cx| app::AppView::new(window, cx));
                *slot.borrow_mut() = Some((window.window_handle(), view.downgrade()));
                #[cfg(feature = "selftest")]
                app::selftest::start(&view, window, cx);
                cx.new(|cx| Root::new(view, window, cx))
            });
            cx.spawn(async move |cx| {
                if let Err(err) = window.await {
                    eprintln!("{}{err:#}", i18n::tr("窗口打不开：", "Failed to open window: "));
                    cx.update(|cx| cx.quit());
                }
            })
            .detach();
            cx.activate(true);
        });
}
