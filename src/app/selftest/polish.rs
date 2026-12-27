//! 第四批自动验收：四套主题、跟随系统、偏好设置、顶栏主题菜单、关窗口/退出时还在传先问。

use super::{
    filing::{Desk, local},
    *,
};
use crate::{
    files::{Place, Side},
    store::Settings,
    theme::{self, ThemeId},
};
use gpui::{Modifiers, point};
use std::fs;

pub async fn check(
    app: &App_,
    cx: &mut Cx,
    _id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    // 前面的断线重连测试会换掉原来的会话编号，这里取当前连着的那个（没有就现连一个）。
    let id = match app.update(cx, |app, _| {
        app.sessions
            .iter()
            .rfind(|s| !s.is_local() && matches!(s.status, Status::Connected))
            .map(|s| s.id)
    })? {
        Some(id) => id,
        None => {
            let fresh = connect(app, cx, host, password)?;
            connected(app, cx, fresh).await?;
            fresh
        }
    };
    app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.switch(id, Tab::Terminal, window, cx);
        window.refresh();
    })?;
    pause(cx, 500).await;
    prefs_and_themes(app, cx, id).await?;
    quit_while_busy(app, cx, id, host, password).await
}

async fn prefs_and_themes(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<()> {
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let base_size = view.read_with(cx, |view, _| view.size());

    // 1. 用真实快捷键打开偏好设置，实时预览深海蓝和 18px 字号，弹窗开着时字号快捷键不改设置，按 Esc 必须全部退回。
    let open_key = if cfg!(target_os = "macos") { "cmd-," } else { "ctrl-," };
    let zoom_key = if cfg!(target_os = "macos") { "cmd-=" } else { "ctrl-=" };
    press(cx, open_key)?;
    pause(cx, 250).await;
    anyhow::ensure!(
        app.update(cx, |app, _| matches!(app.dialog, Some(Dialog::Settings(_))))?,
        "快捷键 {open_key} 没打开偏好设置弹窗"
    );
    app.update_in(cx, |app, window, cx| {
        app.pick_draft_theme(ThemeId::Deepsea, cx);
        app.preview_font_size(FontSize::clamped(18), window, cx);
    })?;
    press(cx, zoom_key)?;
    pause(cx, 300).await;
    cx.update(|_, cx| {
        anyhow::ensure!(theme::current_id(cx) == ThemeId::Deepsea, "预览深海蓝没生效");
        anyhow::ensure!(gpui_component::Theme::global(cx).mode.is_dark(), "组件库没切到深色");
        anyhow::ensure!(cx.global::<FontSize>().0 == 18, "偏好设置开着时字号快捷键串改了字号");
        anyhow::Ok(())
    })??;
    press(cx, "escape")?;
    pause(cx, 300).await;
    app.update(cx, |app, cx| {
        anyhow::ensure!(app.dialog.is_none(), "Esc 没关掉偏好设置");
        anyhow::ensure!(theme::current_id(cx) == ThemeId::Cloud, "取消后主题没退回云雾白");
        anyhow::ensure!(!gpui_component::Theme::global(cx).mode.is_dark(), "取消后组件库没退回浅色");
        anyhow::ensure!(cx.global::<FontSize>().0 == 14, "取消后字号没退回 14");
        anyhow::Ok(())
    })??;

    // 2. 打开偏好设置：开启跟随系统，选暖砂杏 + 薄荷夜，改字号 16，点完成保存。
    app.update_in(cx, |app, window, cx| {
        app.open_settings(window, cx);
        app.toggle_follow_system(true, cx);
        app.pick_draft_theme(ThemeId::Sand, cx);
        app.pick_draft_theme(ThemeId::Mint, cx);
        app.preview_font_size(FontSize::clamped(16), window, cx);
        app.save_settings(window, cx);
    })?;
    pause(cx, 400).await;
    let saved = Settings::open(&store::data_dir());
    anyhow::ensure!(
        saved.follow_system
            && saved.light_theme == ThemeId::Sand
            && saved.dark_theme == ThemeId::Mint
            && saved.font_size == Some(16),
        "偏好设置没存对：{saved:?}"
    );
    app.update(cx, |app, cx| {
        let want = if app.system_dark { ThemeId::Mint } else { ThemeId::Sand };
        anyhow::ensure!(theme::current_id(cx) == want, "跟随系统生效的主题不对");
        anyhow::Ok(())
    })??;
    let grown = view.read_with(cx, |view, _| view.size());
    anyhow::ensure!(
        grown.cols < base_size.cols && grown.rows < base_size.rows,
        "保存字号后终端格子没跟着变：{base_size:?} -> {grown:?}"
    );
    pass("prefs", "偏好设置实时预览、取消恢复、跟随系统、字号落盘都对");

    // 3. 顶栏调色盘快切菜单：选深海蓝，关掉跟随系统并落盘；再切回默认云雾白和 14px。
    // 菜单里第 1 项是“跟随系统”，第 2 云雾白，第 3 暖砂杏，第 4 深海蓝。
    menu(app, cx, &Owner::Theme, "down down down down enter").await?;
    let after = Settings::open(&store::data_dir());
    anyhow::ensure!(
        !after.follow_system && after.theme == ThemeId::Deepsea,
        "顶栏快切主题不对：{after:?}"
    );
    cx.update(|_, cx| {
        anyhow::ensure!(theme::current_id(cx) == ThemeId::Deepsea, "切完深海蓝没生效");
        anyhow::Ok(())
    })??;

    // 切回云雾白、14px，不影响后面的检查。
    app.update_in(cx, |app, window, cx| {
        app.quick_theme(ThemeId::Cloud, window, cx);
        app.zoom(0, window, cx);
    })?;
    pause(cx, 300).await;
    anyhow::ensure!(view.read_with(cx, |view, _| view.size()) == base_size, "字号没恢复");
    pass("themes", "四套主题与顶栏快切切换、落盘和组件库配色都对");
    Ok(())
}

async fn quit_while_busy(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    // 没有传输时，关闭窗口直接放行、不弹窗。
    let allowed = app.update_in(cx, |app, window, cx| app.may_close_window(window, cx))?;
    anyhow::ensure!(allowed, "没有传输时不该拦住关窗口");

    let second = connect(app, cx, host, password)?;
    connected(app, cx, second).await?;
    let desk = Desk::open(app, cx, second).await?;
    let big = store::data_dir().join("files/quit-busy");
    fs::create_dir_all(&big)?;
    fs::File::create(big.join("big-quit.bin"))?.set_len(3 << 30)?;
    desk.go(cx, Side::Local, local(&big)).await?;
    let own = desk.own_folder(cx).await?;
    let Place::Remote(base) = &own else { unreachable!() };
    let folder = format!("{base}/quit-busy-check");
    daily::ask(app, cx, id, &format!("rm -rf {folder} && mkdir -p {folder}")).await?;
    app.update_in(cx, |app, window, cx| app.switch(second, Tab::Files, window, cx))?;
    desk.go(cx, Side::Remote, Place::Remote(folder.as_str().into())).await?;
    cx.update(|window, _| window.activate_window())?;
    pause(cx, 250).await;
    desk.click(cx, Side::Local, "big-quit.bin", Modifiers::default())?;
    desk.send(cx, Side::Local).await?;
    let done = |cx: &mut Cx| desk.files.read_with(cx, |files, _| files.rows[0].meter.done());
    wait(cx, "开始上传", 20, |cx| (done(cx) > 1 << 20).then_some(())).await?;

    // 1. 模拟点窗口关闭按钮：拦住并弹窗。
    let allowed = app.update_in(cx, |app, window, cx| app.may_close_window(window, cx))?;
    anyhow::ensure!(!allowed, "还在传文件，关窗口却放行了");
    let asked = app.update(cx, |app, _| app.quitting == Some(false))?;
    anyhow::ensure!(asked, "关窗口前没弹出确认框");
    press(cx, "escape")?;
    pause(cx, 200).await;
    anyhow::ensure!(app.update(cx, |app, _| app.quitting.is_none())?, "Esc 没关掉退出确认框");
    let before = done(cx);
    wait(cx, "取消退出后继续传", 20, |cx| (done(cx) > before).then_some(())).await?;

    // 2. 填着新建连接表单时按真实 Cmd+Q / Alt+F4：弹退出确认，按 Esc 取消退出后表单还在。
    app.update_in(cx, |app, window, cx| app.open_form(None, window, cx))?;
    pause(cx, 200).await;
    let quit_key = if cfg!(target_os = "macos") { "cmd-q" } else { "alt-f4" };
    press(cx, quit_key)?;
    pause(cx, 250).await;
    let stacked = app.update(cx, |app, _| {
        app.quitting == Some(false) && matches!(app.dialog, Some(Dialog::Form(_)))
    })?;
    anyhow::ensure!(stacked, "按 {quit_key} 没叠出退出确认框或把表单顶掉了");
    press(cx, "escape")?;
    pause(cx, 200).await;
    let kept = app.update(cx, |app, _| {
        app.quitting.is_none() && matches!(app.dialog, Some(Dialog::Form(_)))
    })?;
    anyhow::ensure!(kept, "取消退出后下面填着的表单丢了");
    press(cx, "escape")?;
    pause(cx, 200).await;
    anyhow::ensure!(app.update(cx, |app, _| app.dialog.is_none())?, "Esc 没关掉表单");

    // 3. 停掉所有传输，验证后台清理完全结束且 .part 文件被清干净（不真杀进程，留着验收收尾）。
    app.update(cx, |app, cx| app.stop_all_transfers(cx))?;
    wait(cx, "传输停止", 15, |cx| {
        app.update(cx, |app, cx| (!app.has_unfinished(cx) && crate::transfer::is_idle()).then_some(()))
            .ok()?
    })
    .await?;

    let mut left = String::new();
    for _ in 0..20 {
        left = daily::ask(app, cx, id, &format!("ls -A {folder}")).await?;
        if left.is_empty() {
            break;
        }
        pause(cx, 300).await;
    }
    anyhow::ensure!(left.is_empty(), "退出停传后服务器上还留着半截文件：{left}");

    close(app, cx, second)?;
    let _ = fs::remove_dir_all(&big);
    app.update_in(cx, |app, window, cx| app.switch(id, Tab::Terminal, window, cx))?;
    pass("quit-busy", "还在传时关窗口和按退出都会先问，取消接着传，停传后服务器没留半截文件");
    Ok(())
}

/// 停在第四批的指定画面给人看图。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    hold: &str,
    host: &Host,
) -> anyhow::Result<()> {
    let add_samples = |cx: &mut Cx| -> anyhow::Result<()> {
        app.update(cx, |app, _| {
            for (name, addr, group) in [
                ("Web 服务器", "web.example.com", "生产环境"),
                ("数据库", "192.0.2.21", "生产环境"),
                ("测试机", "192.0.2.40", DEFAULT_GROUP),
            ] {
                app.hosts.put(Host {
                    id: 0,
                    name: name.into(),
                    addr: addr.into(),
                    port: 22,
                    user: "ops".into(),
                    group: group.into(),
                    last: None,
                    ..host.clone()
                })?;
            }
            anyhow::Ok(())
        })?
    };

    match hold {
        "prefs" | "prefs-follow" | "theme-menu" | "win-home" => {
            add_samples(cx)?;
            app.update_in(cx, |app, window, cx| app.filter(Filter::All, window, cx))?;
            if hold == "prefs" {
                app.update_in(cx, |app, window, cx| app.open_settings(window, cx))?;
            } else if hold == "prefs-follow" {
                app.update_in(cx, |app, window, cx| {
                    app.system_dark = true;
                    app.open_settings(window, cx);
                    app.toggle_follow_system(true, cx);
                })?;
            } else if hold == "theme-menu" {
                let size = cx.update(|window, _| window.viewport_size())?;
                let at = At::Button(point(size.width - px(150.), px(34.)));
                app.update_in(cx, |app, window, cx| app.open_menu(Owner::Theme, at, window, cx))?;
            }
        }
        "theme-deepsea-home" | "theme-mint-home" | "theme-sand-home" => {
            add_samples(cx)?;
            let theme = match hold {
                "theme-deepsea-home" => ThemeId::Deepsea,
                "theme-mint-home" => ThemeId::Mint,
                _ => ThemeId::Sand,
            };
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(theme, window, cx);
                app.filter(Filter::All, window, cx);
            })?;
        }
        "theme-deepsea-term" | "theme-mint-term" | "theme-sand-term" => {
            let theme = match hold {
                "theme-deepsea-term" => ThemeId::Deepsea,
                "theme-mint-term" => ThemeId::Mint,
                _ => ThemeId::Sand,
            };
            let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
            let shared = view.read_with(cx, |view, _| view.shared().clone());
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(theme, window, cx);
                app.show(Some(id), window, cx);
            })?;
            wait(cx, "提示符", 10, |_| (count(&shared, "$") > 0).then_some(())).await?;
            pause(cx, 300).await;
            press(cx, "ctrl-l")?;
            pause(cx, 300).await;
            type_line(cx, "ls -la --color=always /etc | head -10")?;
            wait(cx, "ls 完成", 10, |_| (count(&shared, "group") > 0).then_some(())).await?;
            pause(cx, 250).await;
            type_line(
                cx,
                "printf '普通 \\033[30mblack \\033[31mred \\033[32mgreen \\033[33myellow \\033[34mblue \\033[35mmagenta \\033[36mcyan \\033[37mwhite\\033[0m\\n'",
            )?;
            wait(cx, "文字色完成", 10, |_| (count(&shared, "普通 black") > 0).then_some(())).await?;
            pause(cx, 250).await;
            type_line(
                cx,
                "for i in $(seq 40 47); do printf \"\\033[${i}m    \"; done; printf '\\033[0m\\n'; for i in $(seq 100 107); do printf \"\\033[${i}m    \"; done; printf '\\033[0m\\n'; echo '中文混排测试：你好，世界。SSH Tool'",
            )?;
            wait(cx, "色块与中文完成", 10, |_| (count(&shared, "中文混排测试：你好") > 0).then_some(())).await?;
        }
        "quit-busy" => {
            let desk = Desk::open(app, cx, id).await?;
            let big = store::data_dir().join("files/quit-pose");
            fs::create_dir_all(&big)?;
            for (name, size) in [("backup.tar.gz", 3 << 30), ("video.mp4", 2 << 30)] {
                fs::File::create(big.join(name))?.set_len(size)?;
            }
            desk.go(cx, Side::Local, local(&big)).await?;
            desk.own_folder(cx).await?;
            for name in ["backup.tar.gz", "video.mp4"] {
                desk.click(cx, Side::Local, name, Modifiers::default())?;
                desk.send(cx, Side::Local).await?;
            }
            pause(cx, 1500).await;
            app.update_in(cx, |app, window, cx| app.request_quit(window, cx))?;
        }
        _ => {}
    }
    pause(cx, 500).await;
    Ok(())
}
