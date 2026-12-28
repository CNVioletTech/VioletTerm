//! 多语言（i18n）自动验收：
//! 1. 偏好设置实时切换 English 预览（含全局语言、组件库 locale、长驻搜索框占位符、默认分组展示、离线 AI 英文检索）
//! 2. 按 Esc 取消完整退回原语言
//! 3. 再次切 English 点完成落盘，验证 `settings.json`、`DEFAULT_GROUP` 存储键保持与英文态重名拦截
//! 4. 恢复为跟随系统并落盘；另提供 `pose` 供截取中/英文实物图

use super::*;
use crate::{
    i18n::{self, Lang, LanguagePref},
    store::{DEFAULT_GROUP, Protocol, Settings},
    theme::ThemeId,
};

pub async fn check(app: &App_, cx: &mut Cx, id: usize, host: &Host) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| {
        cx.activate(true);
        window.activate_window();
        app.show(None, window, cx);
        window.refresh();
    })?;
    pause(cx, 250).await;

    let initial_pref = app.update(cx, |app, _| app.settings.language)?;
    let initial_lang = app.update(cx, |_, cx| i18n::current(cx))?;

    // 1. 打开偏好设置，实时预览切换到 English（不保存）。
    app.update_in(cx, |app, window, cx| {
        app.open_settings(window, cx);
        app.pick_draft_language(LanguagePref::En, window, cx);
    })?;
    pause(cx, 250).await;

    app.update(cx, |app, cx| {
        anyhow::ensure!(i18n::current(cx) == Lang::En, "预览英文后 ActiveLang 没变");
        anyhow::ensure!(i18n::live() == Lang::En, "预览英文后原子语言没变");
        anyhow::ensure!(&*gpui_component::locale() == "en", "组件库 locale 没切到 en");
        anyhow::ensure!(
            crate::copy::get().banner_title == "Connect servers, hassle-free",
            "英文文案未生效"
        );
        anyhow::ensure!(
            i18n::group_label(DEFAULT_GROUP) == "Default",
            "英文态默认分组显示名不对"
        );
        anyhow::ensure!(
            app.ai_input_placeholder().contains("Search commands"),
            "英文态 AI 输入占位符不对：{}",
            app.ai_input_placeholder()
        );
        // 离线 AI 指南英文关键词检索
        let guide = crate::ai::search_local_guide("disk space full");
        let has_df = guide.blocks.iter().any(|b| match b {
            crate::ai::ReplyBlock::Command { cmd, .. } => cmd.contains("df -hT"),
            _ => false,
        });
        anyhow::ensure!(
            has_df && !guide.subtitle.contains("本地指南"),
            "英文态离线 AI 指南没切英文：{:?}",
            guide.subtitle
        );
        anyhow::Ok(())
    })??;

    // 2. 按 Esc 取消，必须完整退回打开前的语言和占位符。
    press(cx, "escape")?;
    pause(cx, 250).await;
    app.update(cx, |app, cx| {
        anyhow::ensure!(app.dialog.is_none(), "Esc 没关偏好设置");
        anyhow::ensure!(i18n::current(cx) == initial_lang, "取消后语言没退回");
        anyhow::ensure!(
            &*gpui_component::locale() == initial_lang.code(),
            "取消后组件库 locale 没退回"
        );
        anyhow::ensure!(
            app.ai_input_placeholder().contains("Search commands") == initial_lang.is_en(),
            "取消后占位符语言没退回"
        );
        anyhow::Ok(())
    })??;

    // 3. 重新打开偏好设置，切 English 并点完成落盘。
    app.update_in(cx, |app, window, cx| {
        app.open_settings(window, cx);
        app.pick_draft_language(LanguagePref::En, window, cx);
        app.save_settings(window, cx);
    })?;
    pause(cx, 250).await;

    let saved = Settings::open(&store::data_dir());
    anyhow::ensure!(
        saved.language == LanguagePref::En,
        "英文偏好没存进 settings.json：{saved:?}"
    );
    app.update(cx, |_, cx| {
        anyhow::ensure!(i18n::current(cx) == Lang::En, "保存后 ActiveLang 不对");
        anyhow::Ok(())
    })??;

    // 4. 英文态拦截新建名为 "Default" 的分组，避免与默认分组重名。
    app.update_in(cx, |app, window, cx| app.ask_group(None, window, cx))?;
    let input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Group(ask)) => ask.name.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &input, "Default")?;
    app.update_in(cx, |app, window, cx| app.submit_group(window, cx))?;
    let err = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Group(ask)) => ask.error.clone(),
        _ => None,
    })?;
    anyhow::ensure!(
        err.as_deref() == Some("Cannot use the default group name"),
        "英文态没拦住新建同名 Default 分组：{err:?}"
    );
    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;

    // 5. 英文态通过新建表单保存到默认分组，底层存储键必须仍是 DEFAULT_GROUP（"默认分组"）。
    app.update_in(cx, |app, window, cx| app.open_form(None, window, cx))?;
    let (name_in, addr_in, user_in, pw_in) = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => (
            f.name.clone(),
            f.addr.clone(),
            f.user.clone(),
            f.password.clone(),
        ),
        _ => unreachable!(),
    })?;
    set(cx, &name_in, "I18n Test Host")?;
    set(cx, &addr_in, "192.0.2.99")?;
    set(cx, &user_in, "ops")?;
    set(cx, &pw_in, "dummy")?;
    app.update_in(cx, |app, window, cx| {
        app.edit_form(cx, |f| f.remember = false);
        app.submit_form(false, window, cx);
    })?;
    pause(cx, 150).await;
    let added = app.update(cx, |app, _| {
        app.hosts
            .hosts()
            .iter()
            .find(|h| h.name == "I18n Test Host")
            .cloned()
    })?;
    let added = added.ok_or_else(|| anyhow::anyhow!("英文态保存主机失败"))?;
    anyhow::ensure!(
        added.group == DEFAULT_GROUP,
        "英文态保存默认分组写歪了：got {:?}",
        added.group
    );
    app.update(cx, |app, _| app.hosts.remove(added.id))??;

    // 6. 恢复初始语言偏好并切回终端页，不影响后续验收。
    app.update_in(cx, |app, window, cx| {
        app.open_settings(window, cx);
        app.pick_draft_language(initial_pref, window, cx);
        app.save_settings(window, cx);
        app.show(Some(id), window, cx);
    })?;
    pause(cx, 200).await;
    let _ = host;
    pass(
        "i18n",
        "多语言实时预览、Esc 退回、落盘、组件库与搜索框联动、英文离线 AI 与默认分组存储键兼容全过",
    );
    Ok(())
}

/// 停在多语言验收画面供截图检查。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
) -> anyhow::Result<()> {
    let add_samples = |cx: &mut Cx, en: bool| -> anyhow::Result<()> {
        app.update(cx, |app, _| {
            let samples: [(&str, &str, &str, Protocol); 3] = if en {
                [
                    ("Prod Web", "web.example.com", "Production", Protocol::Ssh),
                    ("Database", "192.0.2.21", "Production", Protocol::Ssh),
                    ("Office Win", "rdp.example.com", "Workstations", Protocol::Rdp),
                ]
            } else {
                [
                    ("Web 服务器", "web.example.com", "生产环境", Protocol::Ssh),
                    ("数据库", "192.0.2.21", "生产环境", Protocol::Ssh),
                    ("测试机", "192.0.2.40", DEFAULT_GROUP, Protocol::Ssh),
                ]
            };
            for (name, addr, group, proto) in samples {
                app.hosts.put(Host {
                    id: 0,
                    name: name.into(),
                    addr: addr.into(),
                    port: proto.default_port(),
                    user: "ops".into(),
                    group: group.into(),
                    protocol: proto,
                    last: None,
                    ..host.clone()
                })?;
            }
            anyhow::Ok(())
        })?
    };

    app.update_in(cx, |_app, window, cx| {
        cx.activate(true);
        window.activate_window();
    })?;

    match hold {
        "i18n-prefs-zh" => {
            add_samples(cx, false)?;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.show(None, window, cx);
                app.open_settings(window, cx);
                app.pick_draft_language(LanguagePref::Auto, window, cx);
            })?;
        }
        "i18n-prefs-en" => {
            add_samples(cx, true)?;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.show(None, window, cx);
                app.open_settings(window, cx);
                app.pick_draft_language(LanguagePref::En, window, cx);
            })?;
        }
        "i18n-home-en" => {
            add_samples(cx, true)?;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Deepsea, window, cx);
                app.apply_active_language(Lang::En, window, cx);
                app.show(None, window, cx);
            })?;
        }
        "i18n-form-en" => {
            add_samples(cx, true)?;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.apply_active_language(Lang::En, window, cx);
                app.show(None, window, cx);
                app.open_form(None, window, cx);
            })?;
        }
        "i18n-session-en" => {
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.apply_active_language(Lang::En, window, cx);
                app.show(Some(id), window, cx);
                app.toggle_ai(id, window, cx);
            })?;
        }
        "i18n-account-en" => {
            add_samples(cx, true)?;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.apply_active_language(Lang::En, window, cx);
                app.show(None, window, cx);
                app.open_account(window, cx);
            })?;
        }
        "i18n-forward-en" => {
            add_samples(cx, true)?;
            app.update_in(cx, |app, window, cx| {
                app.quick_theme(ThemeId::Cloud, window, cx);
                app.apply_active_language(Lang::En, window, cx);
                app.show(None, window, cx);
                app.open_forwards(None, window, cx);
            })?;
        }
        _ => {}
    }
    pause(cx, 400).await;
    Ok(())
}
