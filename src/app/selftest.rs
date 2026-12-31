//! 自动验收：在真窗口里连一台临时测试服务器，把关键动作走一遍，结果打印到标准输出。
//! 只在打开 selftest 功能时编译。需要的环境变量：
//!   SSH_TOOL_SELFTEST       端口号，服务器固定是 127.0.0.1，用户名固定是 tester
//!   SSH_TOOL_SELFTEST_PW    存着临时密码的文件
//!   SSH_TOOL_SELFTEST_FP    服务器真实指纹，用来核对界面上显示的对不对
//!   SSH_TOOL_SELFTEST_HOLD  停在哪一屏给人看。测完再停：shell、vim、top、ime、key、changed；
//!                           只连上一个终端就停：idle（量空闲内存）、home、recent、group、form、
//!                           form-key、form-test、secret、find、host-menu、group-menu、
//!                           delete-host、delete-group；文件管理的 files、files-menu、
//!                           files-delete、files-same、files-name、files-empty。
//!                           监控的 monitor（真读 5 分钟）、monitor-demo、monitor-odd、
//!                           monitor-mute、monitor-stale、monitor-closed；快捷命令的 shortcut、shortcut-menu、
//!                           shortcut-list、shortcut-delete；关标签的 close-busy。
//!                           还有三个不停下来的：filing 只跑文件管理那几项，big 只传 1 GB，
//!                           daily 只跑监控、快捷命令和关标签

mod daily;
mod filing;
mod i18n;
mod multi_exec;
mod polish;
mod v12_batch1;
mod v12_batch2;
mod v12_batch3;
mod v14_batch1;
mod v14_batch2;
mod v14_batch3;
mod v15_batch1;
mod v15_batch2;
mod v15_batch3;
mod v2_batch1;
mod v2_batch2;
mod v2_batch3;
mod v2_batch4;
mod v3_batch1;
mod v3_batch2;
mod v3_batch3;
mod v3_batch4;

use super::{form::TestState, *};
use gpui::point;
use crate::{secret::Slot, ssh::Login, store::Auth};
use crate::term;
use alacritty_terminal::{grid::Dimensions as _, index::{Column, Line}, term::cell::Flags};
use gpui::{AsyncWindowContext, Keystroke, WeakEntity, size};
use std::time::Instant;

type Cx = AsyncWindowContext;
type App_ = WeakEntity<AppView>;

pub fn start(view: &Entity<AppView>, window: &mut Window, cx: &mut App) {
    let Ok(port) = std::env::var("SSH_TOOL_SELFTEST") else {
        return;
    };
    let port = port.parse().expect("SSH_TOOL_SELFTEST 要填端口号");
    let view = view.downgrade();
    window
        .spawn(cx, async move |cx| {
            match run(view, port, cx).await {
                Ok(()) => println!("RESULT ok"),
                Err(err) => println!("RESULT failed: {err:#}"),
            }
        })
        .detach();
}

async fn pause(cx: &Cx, ms: u64) {
    cx.background_executor().timer(Duration::from_millis(ms)).await;
}

/// 在 macOS 上如果测试窗口被别的窗口（如 Kettu）抢走焦点，立即重新拉回最前，避免系统停止刷新。
fn keep_front(cx: &mut Cx) {
    #[cfg(target_os = "macos")]
    let _ = cx.update(|window, cx| {
        if !window.is_window_active() {
            cx.activate(true);
            window.activate_window();
        }
    });
    #[cfg(not(target_os = "macos"))]
    let _ = cx;
}

/// 每 30 毫秒看一次，直到条件成立或超时。
async fn wait<T>(
    cx: &mut Cx,
    what: &str,
    seconds: u64,
    mut check: impl FnMut(&mut Cx) -> Option<T>,
) -> anyhow::Result<T> {
    let start = Instant::now();
    loop {
        if let Some(value) = check(cx) {
            return Ok(value);
        }
        anyhow::ensure!(start.elapsed().as_secs() < seconds, "等不到：{what}");
        keep_front(cx);
        pause(cx, 30).await;
    }
}

fn pass(name: &str, detail: impl std::fmt::Display) {
    println!("PASS {name}: {detail}");
}

/// 屏幕上的文字，一行一个字符串。汉字后面那半格不算。
fn screen(shared: &Shared) -> Vec<String> {
    let term = shared.term.lock();
    let grid = term.grid();
    let row = |line: usize| {
        let cells = &grid[Line(line as i32)];
        (0..grid.columns())
            .map(|col| &cells[Column(col)])
            .filter(|cell| !cell.flags.contains(Flags::WIDE_CHAR_SPACER))
            .map(|cell| cell.c)
            .collect::<String>()
            .trim_end()
            .to_string()
    };
    (0..grid.screen_lines()).map(row).collect()
}

fn count(shared: &Shared, text: &str) -> usize {
    screen(shared).iter().map(|line| line.matches(text).count()).sum()
}

fn press(cx: &mut Cx, keys: &'static str) -> anyhow::Result<()> {
    keep_front(cx);
    for key in keys.split(' ') {
        cx.update(|window, cx| window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx))?;
    }
    Ok(())
}

/// 像人打字那样一个键一个键按，最后按回车。
fn type_line(cx: &mut Cx, text: &str) -> anyhow::Result<()> {
    type_text(cx, text)?;
    press(cx, "enter")
}

fn type_text(cx: &mut Cx, text: &str) -> anyhow::Result<()> {
    keep_front(cx);
    for c in text.chars() {
        let key = Keystroke {
            modifiers: Default::default(),
            key: if c == ' ' { "space".into() } else { c.to_string() },
            key_char: Some(c.to_string()),
        };
        cx.update(|window, cx| window.dispatch_keystroke(key, cx))?;
    }
    Ok(())
}

/// 打开一个菜单，等它画出来，再用键盘选。
async fn menu(app: &App_, cx: &mut Cx, owner: &Owner, keys: &'static str) -> anyhow::Result<()> {
    let (owner, at) = (owner.clone(), At::Pointer(point(px(400.), px(300.))));
    app.update_in(cx, |app, window, cx| app.open_menu(owner, at, window, cx))?;
    anyhow::ensure!(app.update(cx, |app, _| app.menu.is_some())?, "菜单没打开");
    pause(cx, 300).await;
    press(cx, keys)?;
    pause(cx, 300).await;
    anyhow::ensure!(app.update(cx, |app, _| app.menu.is_none())?, "选完以后菜单没关");
    Ok(())
}

/// 主机和分组的菜单：编辑、复制、删除、改名、展开。password 用来看钥匙串里的删没删对。
async fn menus(app: &App_, cx: &mut Cx, host: &Host, password: &str) -> anyhow::Result<()> {
    let names = |cx: &mut Cx| {
        app.update(cx, |app, _| {
            app.hosts.hosts().iter().map(|h| h.name.clone()).collect::<Vec<_>>()
        })
    };
    let asking = |cx: &mut Cx| {
        app.update(cx, |app, _| matches!(app.dialog, Some(Dialog::Delete(_))))
    };
    let slot = Slot::of(host);
    {
        let (slot, secret) = (slot.clone(), password.to_string());
        cx.background_executor().spawn(async move { slot.write(&secret) }).await?;
    }
    // 不用真服务器：地址一样就行，这里只看记录和钥匙串。
    let one = Host { id: 0, name: "菜单甲".into(), remember: true, group: "菜单组".into(), ..host.clone() };
    let one = app.update(cx, |app, _| app.hosts.put(one))??;
    let owner = Owner::Host(one.id);

    menu(app, cx, &owner, "down down enter").await?;
    let editing = app.update(cx, |app, cx| match &app.dialog {
        Some(Dialog::Form(form)) => form.editing().then(|| form.name.read(cx).value().to_string()),
        _ => None,
    })?;
    anyhow::ensure!(editing.as_deref() == Some("菜单甲"), "“编辑”没打开这台：{editing:?}");
    press(cx, "escape")?;
    anyhow::ensure!(app.update(cx, |app, _| app.dialog.is_none())?, "Esc 没关掉编辑框");

    menu(app, cx, &owner, "down down down enter").await?;
    let all = names(cx)?;
    anyhow::ensure!(all.ends_with(&["菜单甲".into(), "菜单甲 副本".into()]), "复制得不对：{all:?}");
    let copy = app.update(cx, |app, _| app.hosts.hosts().last().unwrap().clone())?;

    // 按上键会绕到最后一项“删除”；先反悔一次，再真删。
    menu(app, cx, &owner, "up enter").await?;
    anyhow::ensure!(asking(cx)?, "删除前没有问");
    press(cx, "escape")?;
    anyhow::ensure!(!asking(cx)? && names(cx)?.contains(&"菜单甲".into()), "取消以后不该删");
    menu(app, cx, &owner, "up enter").await?;
    app.update_in(cx, |app, window, cx| app.delete(window, cx))?;
    pause(cx, 500).await;
    anyhow::ensure!(!names(cx)?.contains(&"菜单甲".into()), "没有删掉");
    anyhow::ensure!(stored(cx, &slot).await?.is_some(), "副本还用着这个密码，不该删");
    menu(app, cx, &Owner::Host(copy.id), "up enter").await?;
    app.update_in(cx, |app, window, cx| app.delete(window, cx))?;
    let mut left = true;
    for _ in 0..50 {
        left = stored(cx, &slot).await?.is_some();
        if !left {
            break;
        }
        pause(cx, 100).await;
    }
    anyhow::ensure!(!left, "主机都删了，密码还留在钥匙串里");
    pass("host-menu", "编辑、复制、删除都对；最后一台删掉后，钥匙串里的密码也没了");

    let two = Host { id: 0, name: "菜单乙".into(), group: "菜单组".into(), ..host.clone() };
    let two = app.update(cx, |app, _| app.hosts.put(two))??;
    app.update_in(cx, |app, window, cx| {
        app.fold("菜单组", cx);
        app.filter(Filter::Group("菜单组".into()), window, cx);
    })?;
    menu(app, cx, &Owner::Group("菜单组".into()), "down enter").await?;
    type_line(cx, "group-2")?;
    app.update(cx, |app, _| {
        anyhow::ensure!(app.dialog.is_none(), "改名的弹窗没关");
        anyhow::ensure!(app.hosts.get(two.id).unwrap().group == "group-2", "主机没跟着改");
        anyhow::ensure!(app.filter == Filter::Group("group-2".into()), "正在看的分组没跟着改");
        anyhow::ensure!(app.unfolded.contains("group-2"), "展开的分组改名后收起来了");
        anyhow::Ok(())
    })??;
    menu(app, cx, &Owner::Group("group-2".into()), "up enter").await?;
    anyhow::ensure!(asking(cx)?, "删除分组前没有问");
    app.update_in(cx, |app, window, cx| {
        app.delete(window, cx);
        anyhow::ensure!(app.hosts.get(two.id).unwrap().group == DEFAULT_GROUP, "主机没回默认分组");
        anyhow::ensure!(app.filter == Filter::All, "分组没了，还停在那个分组");
        app.open_menu(Owner::Group(DEFAULT_GROUP.into()), At::Pointer(point(px(9.), px(9.))), window, cx);
        anyhow::ensure!(app.menu.is_none(), "默认分组不该有菜单");
        app.hosts.remove(two.id)
    })??;

    // 左栏里点一台连着的主机，是切过去，不是再开一个
    let count = app.update(cx, |app, _| app.sessions.len())?;
    app.update_in(cx, |app, window, cx| {
        app.visit(host, window, cx);
        anyhow::ensure!(app.active.is_some() && app.sessions.len() == count, "没有切到已经连着的那个");
        Ok(())
    })??;
    pass("group-menu", "改名、删除都对，主机一台没丢；左栏点已连接的主机会切过去");
    Ok(())
}

fn connect(app: &App_, cx: &mut Cx, host: &Host, password: &str) -> anyhow::Result<usize> {
    let (host, login) = (host.clone(), Login::Password(password.to_string()));
    app.update_in(cx, |app, window, cx| {
        app.connect(host, login, None, window, cx);
        app.active.unwrap()
    })
}

/// 等这个会话连上。连不上就说是什么原因。
async fn connected(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<()> {
    wait(cx, "连上", 20, |cx| {
        app.update(cx, |app, _| match &app.session(id)?.status {
            Status::Connected => Some(Ok(())),
            Status::Failed(why) => Some(Err(anyhow::anyhow!("没连上：{why:?}"))),
            _ => None,
        })
        .ok()?
    })
    .await?
}

/// 像点了“连接”那样开始，等到连上或停下来问密码，返回会话编号和有没有在问。
async fn begin(app: &App_, cx: &mut Cx, host: &Host) -> anyhow::Result<(usize, bool)> {
    let next = app.update(cx, |app, _| app.next_id)?;
    let host = host.clone();
    app.update_in(cx, |app, window, cx| app.start(host, window, cx))?;
    wait(cx, "连上或者问密码", 20, |cx| {
        app.update(cx, |app, _| {
            let asking = app.dialog.is_some();
            let done = app.session(next).is_some_and(|s| !matches!(s.status, Status::Connecting));
            (asking || done).then_some((next, asking))
        })
        .ok()?
    })
    .await
}

async fn stored(cx: &Cx, slot: &Slot) -> anyhow::Result<Option<String>> {
    let slot = slot.clone();
    Ok(cx.background_executor().spawn(async move { slot.read() }).await?)
}

async fn erase(cx: &Cx, slot: &Slot) -> anyhow::Result<()> {
    let slot = slot.clone();
    Ok(cx.background_executor().spawn(async move { slot.delete() }).await?)
}

fn close(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| app.close_session(id, window, cx))
}

/// 数据文件夹里所有文件，一个都不许出现密码。
fn no_secret_on_disk(secret: &str) -> anyhow::Result<usize> {
    let mut seen = 0;
    for entry in std::fs::read_dir(store::data_dir())? {
        let path = entry?.path();
        if path.is_file() {
            let bytes = std::fs::read(&path)?;
            let found = bytes.windows(secret.len()).any(|part| part == secret.as_bytes());
            anyhow::ensure!(!found, "密码写进文件了：{}", path.display());
            seen += 1;
        }
    }
    Ok(seen)
}

fn set(cx: &mut Cx, input: &Entity<InputState>, value: &str) -> anyhow::Result<()> {
    let (input, value) = (input.clone(), value.to_string());
    cx.update(|window, cx| input.update(cx, |input, cx| input.set_value(value, window, cx)))
}

/// 打开新建弹窗，把测试服务器填进去。
fn fill_form(app: &App_, cx: &mut Cx, port: u16, password: &str) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| app.open_form(None, window, cx))?;
    let inputs = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Form(f)) => {
            [&f.name, &f.addr, &f.port, &f.user, &f.password].map(|input| input.clone())
        }
        _ => unreachable!(),
    })?;
    let port = port.to_string();
    for (input, value) in inputs.iter().zip(["填表测试", "127.0.0.1", &port, "tester", password]) {
        set(cx, input, value)?;
    }
    Ok(())
}

/// 点“测试连接”，等结果。
async fn form_test(app: &App_, cx: &mut Cx) -> anyhow::Result<Result<(), String>> {
    app.update_in(cx, |app, window, cx| app.run_test(window, cx))?;
    wait(cx, "测试连接的结果", 20, |cx| {
        app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::Form(Form { test: Some(test), .. })) => match &test.state {
                TestState::Running => None,
                TestState::Passed(_) => Some(Ok(())),
                TestState::Failed(why) => Some(Err(why.to_string())),
            },
            Some(Dialog::Form(Form { error: Some(why), .. })) => Some(Err(why.to_string())),
            _ => None,
        })
        .ok()?
    })
    .await
}

fn failure(app: &App_, cx: &mut Cx, id: usize) -> Option<Failure> {
    app.update(cx, |app, _| match &app.session(id)?.status {
        Status::Failed(why) => Some(why.clone()),
        _ => None,
    })
    .ok()?
}

async fn run(app: App_, port: u16, cx: &mut Cx) -> anyhow::Result<()> {
    let password = std::fs::read_to_string(std::env::var("SSH_TOOL_SELFTEST_PW")?)?;
    let password = password.trim();
    let real = std::env::var("SSH_TOOL_SELFTEST_FP")?;
    let hold = std::env::var("SSH_TOOL_SELFTEST_HOLD").unwrap_or_default();
    // 窗口被别的窗口挡住时系统不刷新画面，先拿到最前面来。
    cx.update(|window, cx| {
        cx.activate(true);
        window.activate_window();
    })?;
    pause(cx, 800).await;

    let host = app.update(cx, |app, _| {
        app.hosts.put(Host {
            id: 0,
            name: "本机测试".into(),
            addr: "127.0.0.1".into(),
            port,
            user: "tester".into(),
            group: DEFAULT_GROUP.into(),
            protocol: Protocol::Ssh,
            proxy_id: None,
            auth: Auth::Password,
            serial: None,
            rdp: None,
            ssh: None,
            remember: false,
            last: None,
        })
    })??;

    // 1. 第一次连接要停下来让人核对指纹
    let after = ["", "shell", "vim", "top", "ime", "key", "changed"].contains(&hold.as_str());
    let first = if after { "definitely-wrong" } else { password };
    let id = connect(&app, cx, &host, first)?;
    let shown = wait(cx, "指纹确认框", 15, |cx| {
        app.update(cx, |app, _| {
            app.session(id)?.pending_key.as_ref().map(|key| key.fingerprint.clone())
        })
        .ok()?
    })
    .await?;
    anyhow::ensure!(shown == real, "指纹不对：显示 {shown}，实际 {real}");
    pass("first-key", "停下来等确认，显示的指纹和服务器一致");
    if hold == "key" {
        return Ok(());
    }
    app.update(cx, |app, cx| app.answer_key(id, true, cx))?;
    if !after {
        connected(&app, cx, id).await?;
        return show(&app, cx, &hold, id, &host, password).await;
    }

    // 2. 密码错
    let why = wait(cx, "登录失败", 20, |cx| failure(&app, cx, id)).await?;
    anyhow::ensure!(why == Failure::Auth, "应该是密码不对，结果是 {why:?}");
    pass("wrong-password", "提示用户名或密码不对");

    // 3. 密码对，而且不再问指纹
    let id = connect(&app, cx, &host, password)?;
    wait(cx, "连上", 20, |cx| {
        app.update(cx, |app, _| {
            let session = app.session(id)?;
            assert!(session.pending_key.is_none(), "同一台又问了一次指纹");
            matches!(session.status, Status::Connected).then_some(())
        })
        .ok()?
    })
    .await?;
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    wait(cx, "提示符", 10, |_| (count(&shared, "$") > 0).then_some(())).await?;
    pass("login", "连上了，指纹没有重复问");

    // 4. 普通按键，每个字只进一次
    type_line(cx, "echo k-$((40+2))-abc")?;
    wait(cx, "echo 结果", 10, |_| (count(&shared, "k-42-abc") > 0).then_some(())).await?;
    anyhow::ensure!(count(&shared, "echo k-$((40+2))-abc") == 1, "打的字有重复或丢失");
    pass("typing", "逐键输入没有重复、没有丢");

    // 记住密码：登录成功后进钥匙串，下次不再问；密码不落进任何文件
    let slot = Slot::of(&host);
    erase(cx, &slot).await?;
    let keeper = Host { remember: true, ..host.clone() };
    let keeper = app.update(cx, |app, _| app.hosts.put(keeper))??;
    let (_, asked) = begin(&app, cx, &keeper).await?;
    anyhow::ensure!(asked, "钥匙串里没有密码，应该先问");
    let input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Secret(ask)) => ask.secret.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &input, password)?;
    let second = app.update(cx, |app, _| app.next_id)?;
    app.update_in(cx, |app, window, cx| app.submit_secret(window, cx))?;
    connected(&app, cx, second).await?;
    let mut kept = None;
    for _ in 0..50 {
        kept = stored(cx, &slot).await?;
        if kept.is_some() {
            break;
        }
        pause(cx, 100).await;
    }
    anyhow::ensure!(kept.as_deref() == Some(password), "钥匙串里没有存对");
    close(&app, cx, second)?;
    let (third, asked) = begin(&app, cx, &keeper).await?;
    anyhow::ensure!(!asked, "存过密码了还在问");
    connected(&app, cx, third).await?;
    close(&app, cx, third)?;
    let files = no_secret_on_disk(password)?;
    app.update(cx, |app, _| app.hosts.put(host.clone()))??;
    erase(cx, &slot).await?;
    anyhow::ensure!(stored(cx, &slot).await?.is_none(), "钥匙串里没删干净");
    pass("keychain", format!("存进系统钥匙串，下次直接连上；查了 {files} 个文件都没有密码"));

    // 密钥登录：没口令的、有口令的、RSA 的、服务器不认的
    app.update_in(cx, |app, window, cx| app.show(Some(id), window, cx))?;
    let dir = store::data_dir().join("keys");
    std::fs::create_dir_all(&dir)?;
    let mut lines = String::from("mkdir -p .ssh; chmod 700 .ssh; ");
    for (name, kind, lock) in
        [("plain", "ed25519", ""), ("locked", "ed25519", password), ("rsa", "rsa", ""), ("stranger", "ed25519", "")]
    {
        let made = std::process::Command::new("ssh-keygen")
            .args(["-q", "-t", kind, "-C", "selftest", "-N", lock, "-f"])
            .arg(dir.join(name))
            .status()?;
        anyhow::ensure!(made.success(), "ssh-keygen 没做出密钥");
        if name != "stranger" {
            let public = std::fs::read_to_string(dir.join(format!("{name}.pub")))?;
            lines += &format!("echo {} >> .ssh/authorized_keys; ", public.trim());
        }
    }
    press(cx, "ctrl-l")?;
    // 公钥很长，整段填进去再回车，和点快捷命令是同一条路。
    view.update(cx, |view, cx| view.fill_command(&(lines + "echo keys-$((2+2))"), cx));
    press(cx, "enter")?;
    wait(cx, "公钥放好", 10, |_| (count(&shared, "keys-4") > 0).then_some(())).await?;
    let with = |name: &str, remember| Host {
        auth: Auth::Key(dir.join(name).display().to_string()),
        remember,
        ..host.clone()
    };
    for name in ["plain", "rsa"] {
        let (key, asked) = begin(&app, cx, &with(name, false)).await?;
        anyhow::ensure!(!asked, "{name} 没有口令，不该问");
        connected(&app, cx, key).await?;
        close(&app, cx, key)?;
    }
    let (stranger, _) = begin(&app, cx, &with("stranger", false)).await?;
    let why = failure(&app, cx, stranger);
    anyhow::ensure!(why == Some(Failure::KeyRejected), "应该是服务器不认，结果是 {why:?}");
    close(&app, cx, stranger)?;
    let locked = with("locked", true);
    let slot = Slot::of(&locked);
    erase(cx, &slot).await?;
    let (first, asked) = begin(&app, cx, &locked).await?;
    let why = failure(&app, cx, first);
    anyhow::ensure!(
        asked && why == Some(Failure::Passphrase { wrong: false }),
        "有口令的密钥应该停下来问，结果是 {why:?}"
    );
    let input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Secret(ask)) => ask.secret.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &input, password)?;
    let second = app.update(cx, |app, _| app.next_id)?;
    app.update_in(cx, |app, window, cx| app.submit_secret(window, cx))?;
    connected(&app, cx, second).await?;
    close(&app, cx, second)?;
    pause(cx, 500).await;
    let (third, asked) = begin(&app, cx, &locked).await?;
    anyhow::ensure!(!asked, "口令存过了还在问");
    connected(&app, cx, third).await?;
    close(&app, cx, third)?;
    erase(cx, &slot).await?;
    no_secret_on_disk(password)?;
    pass("key-login", "ed25519、RSA、带口令的都能登录；不认的密钥说得清楚");

    // 测试连接：只试不存
    let before = app.update(cx, |app, _| app.hosts.hosts().len())?;
    fill_form(&app, cx, port, password)?;
    let good = form_test(&app, cx).await?;
    anyhow::ensure!(good.is_ok(), "测试连接应该通过：{good:?}");
    fill_form(&app, cx, port, "definitely-wrong")?;
    let bad = form_test(&app, cx).await?;
    anyhow::ensure!(bad.is_err(), "密码错了，测试连接却通过了");
    app.update_in(cx, |app, window, cx| app.close_dialog(window, cx))?;
    let after = app.update(cx, |app, _| app.hosts.hosts().len())?;
    anyhow::ensure!(before == after, "只是测试，却存了主机");
    pass("test-connection", "对的能过，错的会说，都没有存下来");

    // 分组和最近连接
    app.update_in(cx, |app, window, cx| app.ask_group(None, window, cx))?;
    let input = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Group(ask)) => ask.name.clone(),
        _ => unreachable!(),
    })?;
    set(cx, &input, "生产环境")?;
    app.update_in(cx, |app, window, cx| app.submit_group(window, cx))?;
    app.update_in(cx, |app, window, cx| {
        anyhow::ensure!(app.filter == Filter::Group("生产环境".into()), "没有切到新分组");
        anyhow::ensure!(app.listed(cx).is_empty(), "新分组应该是空的");
        app.filter(Filter::Recent, window, cx);
        anyhow::ensure!(app.listed(cx).first().map(|h| h.id) == Some(host.id), "最近连接不对");
        app.filter(Filter::All, window, cx);
        app.show(Some(id), window, cx);
        Ok(())
    })??;
    pass("groups", "新建分组、按分组筛选、最近连接都对");
    menus(&app, cx, &host, password).await?;
    app.update_in(cx, |app, window, cx| app.show(Some(id), window, cx))?;

    // 调字号：格子变了，服务器也要知道
    let normal = view.read_with(cx, |view, _| view.size());
    let (bigger, reset) =
        if cfg!(target_os = "macos") { ("cmd-= cmd-=", "cmd-0") } else { ("ctrl-= ctrl-=", "ctrl-0") };
    press(cx, bigger)?;
    pause(cx, 500).await;
    let big = view.read_with(cx, |view, _| view.size());
    anyhow::ensure!(big.cols < normal.cols && big.rows < normal.rows, "字没有变大");
    anyhow::ensure!(Settings::open(&store::data_dir()).font_size == Some(16), "字号没存下来");
    press(cx, "ctrl-l")?;
    type_line(cx, "stty size")?;
    let expect = format!("{} {}", big.rows, big.cols);
    wait(cx, "字变大后的 stty 结果", 10, |_| {
        screen(&shared).iter().any(|line| *line == expect).then_some(())
    })
    .await?;
    press(cx, reset)?;
    pause(cx, 500).await;
    anyhow::ensure!(view.read_with(cx, |view, _| view.size()) == normal, "没有变回原来的大小");
    pass("font-size", format!("放大两级后 {expect}（行 列），能变回来"));

    // 5. 窗口大小同步给服务器
    cx.update(|window, _| window.resize(size(px(1040.), px(700.))))?;
    wait(cx, "终端跟着窗口变小", 10, |cx| {
        view.read_with(cx, |view, _| view.size().cols < normal.cols).then_some(())
    })
    .await?;
    pause(cx, 500).await;
    let fit = view.read_with(cx, |view, _| view.size());
    type_line(cx, "stty size")?;
    let expect = format!("{} {}", fit.rows, fit.cols);
    wait(cx, "stty 结果", 10, |_| {
        screen(&shared).iter().any(|line| *line == expect).then_some(())
    })
    .await?;
    cx.update(|window, _| window.resize(size(px(1180.), px(761.))))?;
    wait(cx, "终端变回原来的大小", 10, |cx| {
        view.read_with(cx, |view, _| view.size() == normal).then_some(())
    })
    .await?;
    pass("resize", format!("服务器看到的是 {expect}（行 列）"));

    // 6. 输入法
    ime::check(&view, &shared, cx).await?;

    // 7. 一次刷 10 万行，同时盯着界面线程有没有卡
    press(cx, "ctrl-l")?;
    pause(cx, 300).await;
    type_line(cx, "seq 1 100000; echo end-$((1+1))")?;
    let before = view.read_with(cx, |view, _| view.frames);
    let start = Instant::now();
    let mut last = Instant::now();
    let mut worst = Duration::ZERO;
    wait(cx, "10 万行刷完", 50, |_| {
        worst = worst.max(last.elapsed());
        last = Instant::now();
        (count(&shared, "end-2") > 0).then_some(())
    })
    .await?;
    let took = start.elapsed();
    anyhow::ensure!(count(&shared, "100000") >= 1, "最后一行不对");
    let frames = view.read_with(cx, |view, _| view.frames) - before;
    anyhow::ensure!(frames >= 3, "窗口被挡住了，只画了 {frames} 帧，这次的速度不算数");
    let line = format!(
        "用了 {} 毫秒，画了 {frames} 帧，界面最长一次停顿 {} 毫秒",
        took.as_millis(),
        worst.saturating_sub(Duration::from_millis(30)).as_millis()
    );
    anyhow::ensure!(worst < Duration::from_millis(500), "界面卡住了：{line}");
    pass("flood", line);

    // 查找：一万行历史里找，跳得到、数得对、绕得回来
    let start_at = Instant::now();
    view.update(cx, |view, cx| view.find("9876", cx));
    let took = start_at.elapsed();
    let offset = || shared.term.lock().grid().display_offset();
    let (last, at) = (view.read_with(cx, |view, _| view.found()), offset());
    anyhow::ensure!(last == (11, 11) && at > 0, "找到的不对：{last:?}，往上翻了 {at} 行");
    view.update(cx, |view, cx| view.find_step(true, cx));
    let (first, up) = (view.read_with(cx, |view, _| view.found()), offset());
    anyhow::ensure!(first == (1, 11) && up > at, "没有绕回第一个：{first:?}");
    view.update(cx, |view, cx| view.find("no-such-text", cx));
    anyhow::ensure!(view.read_with(cx, |view, _| view.found()) == (0, 0), "找到了不存在的东西");
    pass("find", format!("一万行里找一次用了 {} 毫秒", took.as_millis()));

    // 查找条：快捷键打开，边打边找，回车往上、Shift+回车往下，Esc 关掉后接着打命令
    let bar = |cx: &mut Cx| app.update(cx, |app, _| app.session(id).unwrap().find.is_some());
    let found = |cx: &mut Cx| view.read_with(cx, |view, _| view.found());
    press(cx, if cfg!(target_os = "macos") { "cmd-f" } else { "ctrl-shift-f" })?;
    anyhow::ensure!(bar(cx)?, "快捷键没打开查找条");
    pause(cx, 300).await;
    type_text(cx, "9876")?;
    anyhow::ensure!(found(cx) == (11, 11), "边打边找不对：{:?}", found(cx));
    press(cx, "enter")?;
    anyhow::ensure!(found(cx) == (10, 11), "回车没有往上找：{:?}", found(cx));
    press(cx, "shift-enter shift-enter")?;
    anyhow::ensure!(found(cx) == (1, 11), "Shift+回车没有往下找：{:?}", found(cx));
    press(cx, "escape")?;
    anyhow::ensure!(!bar(cx)? && found(cx) == (0, 0), "Esc 没有关掉查找条");
    pause(cx, 300).await;
    type_line(cx, "echo after-$((3+4))")?;
    wait(cx, "关掉查找条后打的命令", 10, |_| (count(&shared, "after-7") > 0).then_some(())).await?;
    pass("find-bar", "打开、边打边找、上下跳、关掉后接着打字都对");

    // 开着查找时刷屏，界面也不能卡
    view.update(cx, |view, cx| view.find("y", cx));
    type_line(cx, "yes | head -300000; echo end-$((2+1))")?;
    let mut last = Instant::now();
    let mut worst = Duration::ZERO;
    wait(cx, "开着查找刷完", 50, |_| {
        worst = worst.max(last.elapsed());
        last = Instant::now();
        (count(&shared, "end-3") > 0).then_some(())
    })
    .await?;
    let worst = worst.saturating_sub(Duration::from_millis(30)).as_millis();
    anyhow::ensure!(worst < 300, "开着查找刷屏，界面停了 {worst} 毫秒");
    pause(cx, 600).await;
    let (_, total) = view.read_with(cx, |view, _| view.found());
    anyhow::ensure!(total == term::MAX_MATCHES, "刷完以后的总数不对：{total}");
    view.update(cx, |view, cx| view.find("", cx));
    pass("find-busy", format!("满屏都是结果时刷 30 万行，界面最长停 {worst} 毫秒"));

    // 8. 停不下来的输出，Ctrl+C 要马上管用
    type_line(cx, "yes")?;
    pause(cx, 1000).await;
    let start = Instant::now();
    press(cx, "ctrl-c")?;
    wait(cx, "Ctrl+C 停住", 10, |_| (count(&shared, "^C") > 0).then_some(())).await?;
    pass("interrupt", format!("{} 毫秒后停住", start.elapsed().as_millis()));

    // 9. 指纹变了要拦下，而且不能把密码发出去
    let file = store::data_dir().join("known_hosts");
    let saved = std::fs::read_to_string(&file)?;
    let other = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIAABAgMEBQYHCAkKCwwNDg8QERITFBUWFxgZGhscHR4f";
    std::fs::write(&file, format!("[127.0.0.1]:{port} {other}\n"))?;
    let blocked = connect(&app, cx, &host, password)?;
    let why = wait(cx, "拦下", 15, |cx| failure(&app, cx, blocked)).await;
    std::fs::write(&file, saved)?;
    let why = why?;
    anyhow::ensure!(
        matches!(&why, Failure::KeyChanged { got, .. } if *got == real),
        "应该因为指纹变了被拦下，结果是 {why:?}"
    );
    pass("changed-key", "拦下了，没有登录");
    if hold == "changed" {
        return Ok(());
    }
    close(&app, cx, blocked)?;
    app.update_in(cx, |app, window, cx| app.show(Some(id), window, cx))?;

    // 监控、快捷命令、关标签、文件管理、第二版第一/二/三批，最后测主题、偏好设置和退出先问。1 GB 的单独跑
    if hold.is_empty() {
        daily::check(&app, cx, id, &host, password).await?;
        filing::check(&app, cx, id, &host, password).await?;
        v2_batch1::check(&app, cx, &host).await?;
        v2_batch2::check(&app, cx, &host, password).await?;
        v2_batch3::check(&app, cx, id, &host, password).await?;
        v2_batch4::check(&app, cx, id, &host).await?;
        v3_batch1::check(&app, cx).await?;
        v3_batch2::check(&app, cx, port).await?;
        v3_batch3::check(&app, cx).await?;
        v3_batch4::check(&app, cx, id, &host).await?;
        i18n::check(&app, cx, id, &host).await?;
        multi_exec::check(&app, cx, id, &host, password).await?;
        v12_batch1::check(&app, cx, id, &host).await?;
        v12_batch2::check(&app, cx, id, &host).await?;
        v12_batch3::check(&app, cx, id, &host).await?;
        v14_batch1::check(&app, cx, id, &host, password).await?;
        v14_batch2::check(&app, cx, id, &host, password).await?;
        v14_batch3::check(&app, cx, id, &host, password).await?;
        v15_batch1::check(&app, cx, id, &host, password).await?;
        v15_batch2::check(&app, cx, id, &host, password).await?;
        v15_batch3::check(&app, cx, id, &host, password).await?;
        return polish::check(&app, cx, id, &host, password).await;
    }

    // 10. 停在指定画面，给人截图看
    press(cx, "ctrl-l")?;
    match hold.as_str() {
        "vim" => type_line(cx, "vim -c 'syntax on' /etc/ssh/sshd_config")?,
        "top" => type_line(cx, "top")?,
        "shell" => {
            type_line(cx, "echo '中文显示：你好，世界。English 混排 ok'; ls -la --color=always / | head -14")?;
            type_line(cx, "for i in $(seq 40 47) $(seq 100 107); do printf \"\\033[${i}m  \"; done; printf '\\033[0m\\n'")?;
        }
        #[cfg(target_os = "macos")]
        "ime" => ime::compose(cx, "ni hao shi jie", 14)?,
        _ => {}
    }
    Ok(())
}

/// 只连上一个终端，然后停在指定的画面给人看。
async fn show(
    app: &App_,
    cx: &mut Cx,
    hold: &str,
    id: usize,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    match hold {
        "idle" => return Ok(()),
        "filing" => return filing::check(app, cx, id, host, password).await,
        "big" => return filing::big(app, cx, id).await,
        "daily" => return daily::check(app, cx, id, host, password).await,
        "polish" => return polish::check(app, cx, id, host, password).await,
        "v2-batch1" => return v2_batch1::check(app, cx, host).await,
        "v2-batch2" => return v2_batch2::check(app, cx, host, password).await,
        "v2-batch3" => return v2_batch3::check(app, cx, id, host, password).await,
        "v2-batch4" => return v2_batch4::check(app, cx, id, host).await,
        "v3-batch1" => return v3_batch1::check(app, cx).await,
        "v3-batch2" => return v3_batch2::check(app, cx, host.port).await,
        "v3-batch3" => return v3_batch3::check(app, cx).await,
        "v3-batch4" => return v3_batch4::check(app, cx, id, host).await,
        "i18n" => return i18n::check(app, cx, id, host).await,
        "multi-exec" => return multi_exec::check(app, cx, id, host, password).await,
        "v12-batch1" => return v12_batch1::check(app, cx, id, host).await,
        _ if hold.starts_with("v12-batch1-") => {
            return v12_batch1::pose(app, cx, hold, id, host).await;
        }
        "v12-batch2" => return v12_batch2::check(app, cx, id, host).await,
        _ if hold.starts_with("v12-batch2-") => {
            return v12_batch2::pose(app, cx, hold, id, host).await;
        }
        "v12-batch3" => return v12_batch3::check(app, cx, id, host).await,
        _ if hold.starts_with("v12-batch3-") => {
            return v12_batch3::pose(app, cx, hold, id, host).await;
        }
        "v14-batch1" => return v14_batch1::check(app, cx, id, host, password).await,
        _ if hold.starts_with("v14-batch1-") => {
            return v14_batch1::pose(app, cx, hold, id, host).await;
        }
        "v14-batch2" => return v14_batch2::check(app, cx, id, host, password).await,
        _ if hold.starts_with("v14-batch2-") => {
            return v14_batch2::pose(app, cx, hold, id, host).await;
        }
        "v14-batch3" => return v14_batch3::check(app, cx, id, host, password).await,
        _ if hold.starts_with("v14-batch3-") => {
            return v14_batch3::pose(app, cx, hold, id, host).await;
        }
        "v15-batch1" => return v15_batch1::check(app, cx, id, host, password).await,
        _ if hold.starts_with("v15-batch1-") => {
            return v15_batch1::pose(app, cx, hold, id, host, password).await;
        }
        "v15-batch2" => return v15_batch2::check(app, cx, id, host, password).await,
        _ if hold.starts_with("v15-batch2-") => {
            return v15_batch2::pose(app, cx, hold, id, host, password).await;
        }
        "v15-batch3" => return v15_batch3::check(app, cx, id, host, password).await,
        _ if hold.starts_with("v15-batch3-") => {
            return v15_batch3::pose(app, cx, hold, id, host, password).await;
        }
        _ if hold.starts_with("multi-exec-") => {
            return multi_exec::pose(app, cx, hold, id, host, password).await;
        }
        _ if hold.starts_with("i18n-") => return i18n::pose(app, cx, hold, id, host).await,
        _ if hold.starts_with("v3-ai-cloud-") => return v3_batch4::pose(app, cx, hold, id, host).await,
        _ if hold.starts_with("v3-sync-") => return v3_batch3::pose(app, cx, hold, host).await,
        _ if hold.starts_with("v3-rdp-") => return v3_batch2::pose(app, cx, hold, host).await,
        _ if hold.starts_with("v3-") => return v3_batch1::pose(app, cx, hold, host).await,
        _ if hold.starts_with("v2-ai-") => return v2_batch4::pose(app, cx, hold, id, host).await,
        _ if hold.starts_with("v2-fwd-") => return v2_batch3::pose(app, cx, hold, host).await,
        _ if ["v2-sftp-", "v2-proxy-", "v2-batch2-"].iter().any(|p| hold.starts_with(p)) => {
            return v2_batch2::pose(app, cx, hold, host, password).await;
        }
        _ if hold.starts_with("v2-") => return v2_batch1::pose(app, cx, hold, host).await,
        _ if ["prefs", "theme", "quit", "win-home"].iter().any(|start| hold.starts_with(start)) => {
            return polish::pose(app, cx, id, hold, host).await;
        }
        _ if ["monitor", "shortcut", "close"].iter().any(|start| hold.starts_with(start)) => {
            return daily::pose(app, cx, id, hold, host, password).await;
        }
        _ if hold.starts_with("files") => return filing::pose(app, cx, id, hold).await,
        _ => {}
    }
    app.update(cx, |app, _| {
        for (name, addr, group) in [
            ("Web 服务器", "web.example.com", "生产环境"),
            ("数据库", "db.example.com", "生产环境"),
            ("跳板机", "jump.example.com", "测试环境"),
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
    })??;
    let to = match hold {
        "recent" => Filter::Recent,
        "group" | "delete-group" => Filter::Group("生产环境".into()),
        _ => Filter::All,
    };
    if hold != "find" {
        app.update_in(cx, |app, window, cx| app.filter(to, window, cx))?;
    }
    let menu_at = At::Pointer(point(px(560.), px(360.)));
    app.update(cx, |app, cx| app.fold("生产环境", cx))?;
    match hold {
        "host-menu" => app.update_in(cx, |app, window, cx| {
            app.open_menu(Owner::Host(host.id), menu_at, window, cx)
        })?,
        "group-menu" => app.update_in(cx, |app, window, cx| {
            let at = At::Button(point(px(162.), px(272.)));
            app.open_menu(Owner::Group("生产环境".into()), at, window, cx)
        })?,
        "delete-host" => {
            let host = Host { addr: "192.0.2.40".into(), name: "测试机".into(), ..host.clone() };
            app.update_in(cx, |app, window, cx| app.ask_delete(Doomed::Host(host), window, cx))?
        }
        "delete-group" => app.update_in(cx, |app, window, cx| {
            app.ask_delete(Doomed::Group("生产环境".into()), window, cx)
        })?,
        "form" => app.update_in(cx, |app, window, cx| app.open_form(None, window, cx))?,
        "form-key" | "form-test" => {
            fill_form(app, cx, host.port, password)?;
            if hold == "form-key" {
                let auth = Auth::Key("/Users/demo/keys/web".into());
                let host = Host { auth, ..host.clone() };
                app.update_in(cx, |app, window, cx| app.open_form(Some(host), window, cx))?;
            }
            app.update(cx, |app, cx| {
                app.edit_form(cx, |form| {
                    form.advanced = true;
                    form.scroll.scroll_to_bottom();
                })
            })?;
            let _ = form_test(app, cx).await?;
        }
        "secret" => {
            let host = host.clone();
            app.update_in(cx, |app, window, cx| app.ask_secret(host, window, cx))?;
        }
        "find" => {
            let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
            pause(cx, 500).await;
            type_line(cx, "ls -la --color=always /etc | head -24")?;
            pause(cx, 500).await;
            app.update_in(cx, |app, window, cx| app.open_find(window, cx))?;
            pause(cx, 300).await;
            type_text(cx, "root")?;
            press(cx, "enter enter enter")?;
            anyhow::ensure!(view.read_with(cx, |view, _| view.found()).1 > 0, "没找到东西");
        }
        _ => {}
    }
    Ok(())
}

/// Linux（Wayland / X11）暂不通过原生接口注入输入法事件，仅保留验收桩以保持 `--features selftest` 可编译。
#[cfg(not(any(target_os = "macos", windows)))]
mod ime {
    use super::*;

    pub(super) async fn check(
        _view: &Entity<TerminalView>,
        _shared: &Arc<Shared>,
        _cx: &mut Cx,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

/// 用这台电脑上真的拼音输入法打字：模拟真实按键，让输入法自己拼、自己上屏。
/// 只在我们的窗口在最前面时才按键，免得打到别的程序里。
#[cfg(target_os = "windows")]
mod ime {
    use super::*;
    use std::ffi::c_void;

    #[repr(C)]
    #[derive(Clone, Copy, Default, Debug, PartialEq)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[repr(C)]
    #[derive(Default)]
    struct CompositionForm {
        style: u32,
        spot: Point,
        area: [i32; 4],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct KeyInput {
        kind: u32,
        gap: u32,
        key: u16,
        scan: u16,
        flags: u32,
        time: u32,
        extra: usize,
        padding: [u32; 2],
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetForegroundWindow() -> *mut c_void;
        fn GetWindowThreadProcessId(window: *mut c_void, process: *mut u32) -> u32;
        fn SendInput(count: u32, inputs: *const KeyInput, size: i32) -> u32;
        fn MapVirtualKeyW(code: u32, kind: u32) -> u32;
        fn GetDpiForWindow(window: *mut c_void) -> u32;
    }

    #[link(name = "imm32")]
    unsafe extern "system" {
        fn ImmGetContext(window: *mut c_void) -> *mut c_void;
        fn ImmReleaseContext(window: *mut c_void, context: *mut c_void) -> i32;
        fn ImmGetCompositionWindow(context: *mut c_void, form: *mut CompositionForm) -> i32;
    }

    const _: () = assert!(size_of::<KeyInput>() == 40);

    const SHIFT: u16 = 0x10;
    const SPACE: u16 = 0x20;
    const ESCAPE: u16 = 0x1b;

    /// 我们自己的窗口，而且正在最前面。
    fn front() -> anyhow::Result<*mut c_void> {
        let window = unsafe { GetForegroundWindow() };
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(window, &mut process) };
        anyhow::ensure!(process == std::process::id(), "窗口不在最前面，不按键");
        Ok(window)
    }

    async fn key(cx: &mut Cx, key: u16) -> anyhow::Result<()> {
        front()?;
        let input = |flags| KeyInput {
            kind: 1,
            gap: 0,
            key,
            scan: unsafe { MapVirtualKeyW(key as u32, 0) } as u16,
            flags,
            time: 0,
            extra: 0,
            padding: [0; 2],
        };
        let inputs = [input(0), input(2)];
        let sent = unsafe { SendInput(2, inputs.as_ptr(), size_of::<KeyInput>() as i32) };
        anyhow::ensure!(sent == 2, "系统不让模拟按键");
        pause(cx, 60).await;
        Ok(())
    }

    async fn letters(cx: &mut Cx, text: &str) -> anyhow::Result<()> {
        for c in text.bytes() {
            key(cx, c.to_ascii_uppercase() as u16).await?;
        }
        pause(cx, 300).await;
        Ok(())
    }

    /// 告诉输入法的光标位置（窗口里的物理像素）。
    fn caret() -> anyhow::Result<(Point, f64)> {
        let window = front()?;
        let mut form = CompositionForm::default();
        unsafe {
            let context = ImmGetContext(window);
            anyhow::ensure!(!context.is_null(), "这个窗口没有接上输入法");
            let ok = ImmGetCompositionWindow(context, &mut form);
            ImmReleaseContext(window, context);
            anyhow::ensure!(ok != 0, "读不到输入法位置");
            Ok((form.spot, GetDpiForWindow(window) as f64 / 96.0))
        }
    }

    /// Windows 上候选框放在这个词开始的地方：输入法拿到的位置要和终端里画的光标对上。返回横坐标。
    fn follows(view: &Entity<TerminalView>, cx: &mut Cx) -> anyhow::Result<i32> {
        let (spot, scale) = caret()?;
        let drawn = view.read_with(cx, |view, _| view.caret());
        let x = f32::from(drawn.x) as f64 * scale;
        let y = f32::from(drawn.y) as f64 * scale;
        anyhow::ensure!(
            (spot.x as f64 - x).abs() <= 2.0 && spot.y as f64 >= y && (spot.y as f64) < y + 21.0 * scale,
            "候选框位置不对：输入法拿到 {spot:?}，光标画在 {x:.0},{y:.0}"
        );
        Ok(spot.x)
    }

    pub async fn check(
        view: &Entity<TerminalView>,
        shared: &Shared,
        cx: &mut Cx,
    ) -> anyhow::Result<()> {
        press(cx, "ctrl-l")?;
        pause(cx, 400).await;
        type_line(cx, "cat > /tmp/ime.txt")?;
        pause(cx, 400).await;

        // 输入法可能停在英文状态：字母会直接进来，那就清掉、按 Shift 切成中文再试。
        letters(cx, "nihao").await?;
        if !view.read_with(cx, |view, _| view.composing()) {
            for _ in 0..5 {
                press(cx, "backspace")?;
            }
            key(cx, SHIFT).await?;
            pause(cx, 300).await;
            letters(cx, "nihao").await?;
        }
        anyhow::ensure!(
            view.read_with(cx, |view, _| view.composing()),
            "没有进入拼字状态，这台电脑可能没有拼音输入法"
        );
        anyhow::ensure!(count(shared, "nihao") == 0, "拼音字母漏进终端了");
        let first = follows(view, cx)?;
        key(cx, SPACE).await?;
        wait(cx, "第一个词上屏", 5, |_| (count(shared, "你好") == 1).then_some(())).await?;

        letters(cx, "shijie").await?;
        let second = follows(view, cx)?;
        key(cx, SPACE).await?;
        wait(cx, "第二个词上屏", 5, |_| (count(shared, "你好世界") == 1).then_some(())).await?;

        // 拼到一半取消，什么都不该留下。
        letters(cx, "quxiao").await?;
        key(cx, ESCAPE).await?;
        pause(cx, 300).await;
        anyhow::ensure!(
            !view.read_with(cx, |view, _| view.composing()) && count(shared, "quxiao") == 0,
            "取消后有残留"
        );

        press(cx, "enter ctrl-d")?;
        type_line(cx, "echo n=$(cat /tmp/ime.txt)")?;
        let result = wait(cx, "服务器收到的内容", 8, |_| {
            screen(shared).into_iter().find(|line| line.starts_with("n=") && !line.contains('$'))
        })
        .await?;
        anyhow::ensure!(result == "n=你好世界", "服务器收到的不对：{result}");
        pass("ime-text", "真拼音输入法打“你好世界”，服务器收到的不多不少");

        anyhow::ensure!(second > first, "候选框没有往右走：{first} → {second}");
        pass("ime-caret", "候选框位置跟着光标走");
        Ok(())
    }
}

/// 直接调用系统输入法会调用的那几个接口（NSTextInputClient），走的是和真输入法一样的路。
#[cfg(target_os = "macos")]
mod ime {
    use super::*;
    use objc2::{msg_send, runtime::AnyObject};
    use objc2_foundation::{NSNotFound, NSRange, NSRect, NSString};
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};

    const NOWHERE: NSRange = NSRange { location: NSNotFound as usize, length: 0 };

    fn native(cx: &mut Cx) -> anyhow::Result<*mut AnyObject> {
        cx.update(|window, _| match HasWindowHandle::window_handle(window).map(|h| h.as_raw()) {
            Ok(RawWindowHandle::AppKit(handle)) => Ok(handle.ns_view.as_ptr().cast()),
            _ => anyhow::bail!("拿不到 Mac 窗口"),
        })?
    }

    // 下面几个都在主线程上调用，而且不在任何 update 里面，和系统来调用时一样。
    pub fn compose(cx: &mut Cx, text: &str, caret: usize) -> anyhow::Result<()> {
        let view = native(cx)?;
        let text = NSString::from_str(text);
        let selected = NSRange { location: caret, length: 0 };
        let _: () = unsafe {
            msg_send![view, setMarkedText: &*text, selectedRange: selected, replacementRange: NOWHERE]
        };
        Ok(())
    }

    fn commit(cx: &mut Cx, text: &str) -> anyhow::Result<()> {
        let view = native(cx)?;
        let text = NSString::from_str(text);
        let _: () = unsafe { msg_send![view, insertText: &*text, replacementRange: NOWHERE] };
        Ok(())
    }

    fn caret(cx: &mut Cx) -> anyhow::Result<NSRect> {
        let view = native(cx)?;
        let range = NSRange { location: 0, length: 0 };
        let nothing: *mut NSRange = std::ptr::null_mut();
        Ok(unsafe { msg_send![view, firstRectForCharacterRange: range, actualRange: nothing] })
    }

    fn composing(cx: &mut Cx) -> anyhow::Result<bool> {
        let view = native(cx)?;
        Ok(unsafe { msg_send![view, hasMarkedText] })
    }

    pub async fn check(
        view: &Entity<TerminalView>,
        shared: &Shared,
        cx: &mut Cx,
    ) -> anyhow::Result<()> {
        press(cx, "ctrl-l")?;
        pause(cx, 400).await;
        type_line(cx, "stty -echoctl; cat > /tmp/ime.txt")?;
        pause(cx, 400).await;

        // 逐个字母拼，再选词上屏，连着来几轮。
        let words = [("ni hao", "你好"), ("shi jie", "世界"), ("zhong wen", "中文，"), ("shu ru", "输入")];
        let mut spots = Vec::new();
        for (letters, word) in words {
            spots.push(caret(cx)?.origin.x);
            for end in 1..=letters.len() {
                compose(cx, &letters[..end], end)?;
                pause(cx, 20).await;
            }
            anyhow::ensure!(composing(cx)?, "拼字状态没记住");
            anyhow::ensure!(count(shared, letters) == 0, "拼音字母漏进终端了：{letters}");
            commit(cx, word)?;
            anyhow::ensure!(!composing(cx)?, "上屏后拼字状态没清掉");
            pause(cx, 250).await;
        }
        let whole = "你好世界中文，输入";
        wait(cx, "中文上屏", 5, |_| (count(shared, whole) == 1).then_some(())).await?;

        // 拼到一半取消，什么都不该留下。
        compose(cx, "quxiao", 6)?;
        press(cx, "backspace")?;
        compose(cx, "", 0)?;
        pause(cx, 200).await;
        anyhow::ensure!(!composing(cx)? && count(shared, "quxiao") == 0, "取消后有残留");

        press(cx, "enter ctrl-d")?;
        type_line(cx, "stty echoctl; echo n=$(wc -m < /tmp/ime.txt) $(cat /tmp/ime.txt)")?;
        let result = wait(cx, "服务器收到的内容", 8, |_| {
            screen(shared).into_iter().find(|line| line.starts_with("n="))
        })
        .await?;
        anyhow::ensure!(result.ends_with(&format!(" {whole}")), "服务器收到的不对：{result}");
        pass("ime-text", format!("服务器收到“{whole}”，不多不少"));

        // 候选框位置：每次都要跟着光标往右走，走的距离正好是上一个词的宽度。
        let cell = view.read_with(cx, |view, _| view.cell_width()) as f64;
        for (index, (_, word)) in words.iter().take(3).enumerate() {
            let moved = spots[index + 1] - spots[index];
            let expect = cell * 2.0 * word.chars().count() as f64;
            anyhow::ensure!((moved - expect).abs() < 1.0, "候选框位置不对：移动 {moved}，应为 {expect}");
        }
        pass("ime-caret", "候选框位置跟着光标走");
        Ok(())
    }
}
