//! 监控、快捷命令、关标签前先问，这几样的自动验收。

use super::{
    filing::{Desk, local, mouse},
    *,
};
use crate::app::{monitor::Monitor, shortcuts::AskShortcut};
use crate::files::{Place, Side};
use crate::monitor::{Disk, Net, Reading, Trouble, Usage};
use crate::store::ShortcutStore;
use alacritty_terminal::term::TermMode;
use gpui::{KeyDownEvent, Keystroke, Modifiers, MouseButton, Pixels, PlatformInput, Point};
use std::fs;

pub async fn check(app: &App_, cx: &mut Cx, id: usize, host: &Host, password: &str) -> anyhow::Result<()> {
    watching(app, cx, id, host, password).await?;
    shortcuts(app, cx, id).await?;
    closing(app, cx, id, host, password).await
}

fn switch(app: &App_, cx: &mut Cx, id: usize, tab: Tab) -> anyhow::Result<()> {
    app.update_in(cx, |app, window, cx| app.switch(id, tab, window, cx))
}

fn monitor(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<Entity<Monitor>> {
    let found = app.update(cx, |app, _| app.session(id).and_then(|session| session.monitor.clone()))?;
    found.ok_or_else(|| anyhow::anyhow!("会话没了"))
}

/// 等到读数满足条件。
async fn reading(
    monitor: &Entity<Monitor>,
    cx: &mut Cx,
    what: &str,
    seconds: u64,
    good: impl Fn(&Reading) -> bool,
) -> anyhow::Result<Reading> {
    wait(cx, what, seconds, |cx| {
        monitor.read_with(cx, |monitor, _| monitor.now().filter(|now| good(now)).cloned())
    })
    .await
    .map_err(|err| {
        let now = monitor.read_with(cx, |monitor, _| {
            format!("{:?} {:?}", monitor.trouble(), monitor.now())
        });
        err.context(now)
    })
}

/// 在终端里跑一条命令，拿回 `名字=` 后面的东西。
pub(super) async fn ask(app: &App_, cx: &mut Cx, id: usize, command: &str) -> anyhow::Result<String> {
    switch(app, cx, id, Tab::Terminal)?;
    pause(cx, 200).await;
    press(cx, "ctrl-l")?;
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    // 网络慢的时候清屏要等一会儿，不等就会把上一条的回答当成这一条的。
    wait(cx, "清屏", 10, |_| {
        (!screen(&shared).iter().any(|line| line.starts_with("answer="))).then_some(())
    })
    .await?;
    // 分两段写，屏幕上自己打的那行就不会被当成回答。
    view.update(cx, |view, cx| view.fill_command(&format!("echo ans\"\"wer=$({command})"), cx));
    press(cx, "enter")?;
    wait(cx, "命令的回答", 10, |_| {
        screen(&shared).into_iter().find_map(|line| line.strip_prefix("answer=").map(String::from))
    })
    .await
}

async fn watching(app: &App_, cx: &mut Cx, id: usize, host: &Host, password: &str) -> anyhow::Result<()> {
    let page = monitor(app, cx, id)?;
    anyhow::ensure!(!page.read_with(cx, |page, _| page.is_watching()), "没点开监控就在读了");
    switch(app, cx, id, Tab::Monitor)?;
    let start = Instant::now();
    reading(&page, cx, "监控的数字", 10, |now| now.cpu.is_some()).await?;
    let took = start.elapsed();

    // 和用户自己在终端里敲命令看到的对得上。切走以后还在接着读。
    let before = page.read_with(cx, |page, _| page.dots());
    let real = ask(
        app,
        cx,
        id,
        "grep -c '^cpu[0-9]' /proc/stat; awk '/^MemTotal/ {print $2}' /proc/meminfo; \
         df -kP / | awk 'NR==2 {print $2, $5}'; awk '$2 == \"00000000\" {print $1; exit}' /proc/net/route",
    )
    .await?;
    let now = reading(&page, cx, "切走以后的新数字", 10, |_| true).await?;
    let root = now.disks.first().filter(|disk| disk.at == "/");
    let root = root.ok_or_else(|| anyhow::anyhow!("第一块盘不是 /：{:?}", now.disks))?;
    let shown = format!(
        "{} {} {} {}% {}",
        now.cores,
        now.memory.total / 1024,
        root.usage.total / 1024,
        root.percent,
        now.net.as_ref().map_or("", |net| &net.name)
    );
    anyhow::ensure!(real == shown, "和服务器上看到的不一样：终端 {real}，监控 {shown}");
    anyhow::ensure!(now.memory.used > 0 && now.memory.used < now.memory.total, "内存不对：{:?}", now.memory);
    wait(cx, "切到终端以后接着读", 10, |cx| {
        page.read_with(cx, |page, _| page.dots() > before + 1).then_some(())
    })
    .await?;
    pass("monitor", format!("{} 毫秒后有了数字，和终端里看到的一样：{shown}", took.as_millis()));

    // 让服务器忙起来，两条曲线要跟着上去。
    ask(app, cx, id, "(timeout 9 sh -c 'while :; do :; done' >/dev/null 2>&1 &) ; echo ok").await?;
    let busy = reading(&page, cx, "CPU 忙起来", 12, |now| now.cpu > Some(0.35)).await?;
    type_line(cx, "base64 /dev/urandom | head -c 30000000; echo")?;
    let sent = |now: &Reading| now.net.as_ref().and_then(|net| net.speed).map_or(0, |speed| speed[1]);
    let flow = reading(&page, cx, "网速上来", 30, |now| sent(now) > 300_000).await?;
    pass(
        "monitor-moves",
        format!(
            "跑满一个核时 CPU {:.0}%，刷屏时发 {} KB/s",
            busy.cpu.unwrap() * 100.,
            sent(&flow) / 1024
        ),
    );
    pause(cx, 3000).await;
    press(cx, "ctrl-c")?;

    // 服务器卡住不回应：图留着，说清楚是旧的，自己换一条通道接着读。
    ask(app, cx, id, "pkill -STOP -f '[@]system'; echo ok").await?;
    let before = page.read_with(cx, |page, _| page.dots());
    wait(cx, "说图是旧的", 30, |cx| page.read_with(cx, |page, _| page.is_stale().then_some(()))).await?;
    wait(cx, "自己恢复", 15, |cx| {
        page.read_with(cx, |page, _| (!page.is_stale() && page.dots() > before).then_some(()))
    })
    .await?;
    let stuck = "ps -o pid,stat,args | awk '/[@]system/ && $2 ~ /T/ {print $1}' | xargs kill -9; echo ok";
    ask(app, cx, id, stuck).await?;
    pass("monitor-stall", "服务器卡住时图还在，说明是旧的，之后自己接着读");

    // 关掉标签，服务器上的脚本也要跟着结束。
    let second = connect(app, cx, host, password)?;
    connected(app, cx, second).await?;
    switch(app, cx, second, Tab::Monitor)?;
    let other = monitor(app, cx, second)?;
    reading(&other, cx, "第二个标签的数字", 10, |_| true).await?;
    drop(other);
    let scripts = "ps -o args | grep -c '[@]system'";
    let two: usize = ask(app, cx, id, scripts).await?.trim().parse()?;
    close(app, cx, second)?;
    let mut one = two;
    for _ in 0..10 {
        pause(cx, 300).await;
        one = ask(app, cx, id, scripts).await?.trim().parse()?;
        if one < two {
            break;
        }
    }
    anyhow::ensure!(two > one && one > 0, "关了标签，脚本还在服务器上跑：{two} → {one}");
    pass("monitor-ends", "关掉标签，服务器上的脚本马上结束");

    // 不是 Linux 的服务器要说清楚，终端照样能用。
    let odd = Host { user: "odd".into(), ..host.clone() };
    let third = connect(app, cx, &odd, password)?;
    connected(app, cx, third).await?;
    switch(app, cx, third, Tab::Monitor)?;
    let odd = monitor(app, cx, third)?;
    let why = wait(cx, "看不了监控的说明", 10, |cx| odd.read_with(cx, |page, _| page.trouble())).await?;
    anyhow::ensure!(why == Trouble::NotLinux, "说错了：{why:?}");
    anyhow::ensure!(ask(app, cx, third, "echo fine").await? == "fine", "终端不能用了");
    close(app, cx, third)?;
    pass("monitor-odd", "看不懂命令的服务器会说看不了监控，终端不受影响");
    switch(app, cx, id, Tab::Terminal)
}

fn asking(app: &App_, cx: &mut Cx) -> anyhow::Result<[Entity<InputState>; 2]> {
    let found = app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Shortcut(AskShortcut { name, command, .. })) => {
            Some([name.clone(), command.clone()])
        }
        _ => None,
    })?;
    found.ok_or_else(|| anyhow::anyhow!("快捷命令的弹窗没开着"))
}

fn problem(app: &App_, cx: &mut Cx) -> anyhow::Result<Option<String>> {
    app.update(cx, |app, _| match &app.dialog {
        Some(Dialog::Shortcut(ask)) => ask.error.as_ref().map(|why| why.to_string()),
        _ => None,
    })
}

/// 在快捷命令那一排上从左往右找，右键点中了 id 那条就返回位置。菜单留着开着。
async fn hunt(app: &App_, cx: &mut Cx, id: u64) -> anyhow::Result<Point<Pixels>> {
    cx.update(|window, cx| {
        cx.activate(true);
        window.activate_window();
    })?;
    pause(cx, 200).await;
    let size = cx.update(|window, _| window.viewport_size())?;
    let mut x = px(230.);
    while x < size.width {
        let at = point(x, size.height - px(47.));
        mouse(cx, at, MouseButton::Right, 1, Modifiers::default())?;
        let owner = app.update(cx, |app, _| app.menu.as_ref().map(|menu| menu.owner.clone()))?;
        if owner == Some(Owner::Shortcut(id)) {
            pause(cx, 300).await;
            return Ok(at);
        }
        if owner.is_some() {
            pause(cx, 100).await;
            press(cx, "escape")?;
            pause(cx, 100).await;
        }
        x += px(14.);
    }
    anyhow::bail!("那一排里找不到这条快捷命令")
}

async fn shortcuts(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<()> {
    switch(app, cx, id, Tab::Terminal)?;
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    let names = |cx: &mut Cx| {
        app.update(cx, |app, _| {
            app.shortcuts.list().iter().map(|one| one.label().to_string()).collect::<Vec<_>>()
        })
    };
    let before = names(cx)?;

    // 新建：空着不行，写了两行不行（填进去等于替人按了回车）。
    app.update_in(cx, |app, window, cx| app.ask_shortcut(None, window, cx))?;
    pause(cx, 300).await;
    press(cx, "enter")?;
    anyhow::ensure!(problem(app, cx)?.is_some(), "没填命令也能保存");
    let [_, command] = asking(app, cx)?;
    set(cx, &command, "echo one\necho two")?;
    press(cx, "enter")?;
    let refused = problem(app, cx)?;
    let kept = app.update(cx, |app, _| app.shortcuts.list().last().map(|one| one.command.clone()))?;
    anyhow::ensure!(
        refused.is_some() || !kept.unwrap_or_default().contains(char::is_control),
        "存进了带换行的命令"
    );
    if refused.is_none() {
        // 输入框自己把换行去掉了，那就已经存好了，再开一次。
        app.update_in(cx, |app, window, cx| {
            let last = app.shortcuts.list().last().unwrap().id;
            app.shortcuts.remove(last).unwrap();
            app.ask_shortcut(None, window, cx)
        })?;
        pause(cx, 300).await;
    }
    let [_, command] = asking(app, cx)?;
    type_text(cx, "calc")?;
    set(cx, &command, "echo sc-$((20+3))")?;
    press(cx, "enter")?;
    anyhow::ensure!(app.update(cx, |app, _| app.dialog.is_none())?, "保存以后弹窗没关：{:?}", problem(app, cx)?);
    let expect: Vec<_> = before.iter().cloned().chain(["calc".into()]).collect();
    anyhow::ensure!(names(cx)? == expect, "加完以后不对：{:?}", names(cx)?);
    let new = app.update(cx, |app, _| app.shortcuts.list().last().unwrap().id)?;

    // 真的用鼠标点：只填进去，不运行；按了回车才运行。
    press(cx, "ctrl-l")?;
    pause(cx, 300).await;
    let at = hunt(app, cx, new).await?;
    press(cx, "escape")?;
    pause(cx, 300).await;
    mouse(cx, at, MouseButton::Left, 1, Modifiers::default())?;
    wait(cx, "命令填进终端", 5, |_| (count(&shared, "echo sc-$((20+3))") == 1).then_some(())).await?;
    pause(cx, 700).await;
    // 在菜单里按下、一直没松的回车会连着传过来，不能算数。
    for _ in 0..3 {
        let held = KeyDownEvent {
            keystroke: Keystroke::parse("enter")?,
            is_held: true,
            prefer_character_input: false,
        };
        cx.update(|window, cx| window.dispatch_event(PlatformInput::KeyDown(held), cx))?;
    }
    pause(cx, 700).await;
    anyhow::ensure!(count(&shared, "sc-23") == 0, "没按回车就自己运行了");
    press(cx, "enter")?;
    wait(cx, "按回车以后运行", 5, |_| (count(&shared, "sc-23") == 1).then_some(())).await?;

    // 改和删都从右键菜单走，改完还在原来的位置。
    let first = app.update(cx, |app, _| app.shortcuts.list()[0].clone())?;
    menu(app, cx, &Owner::Shortcut(first.id), "down enter").await?;
    let [name, command] = asking(app, cx)?;
    let old = cx.update(|_, cx| command.read(cx).value().to_string())?;
    anyhow::ensure!(old == first.command, "编辑时没带出原来的命令：{old}");
    set(cx, &name, "看磁盘")?;
    press(cx, "enter")?;
    anyhow::ensure!(names(cx)?[0] == "看磁盘", "改名没成：{:?}", names(cx)?);
    menu(app, cx, &Owner::Shortcut(new), "up enter").await?;
    let sure = app.update(cx, |app, _| matches!(app.dialog, Some(Dialog::Delete(_))))?;
    anyhow::ensure!(sure, "删除前没有问");
    app.update_in(cx, |app, window, cx| app.delete(window, cx))?;
    let saved = ShortcutStore::open(&store::data_dir());
    let saved: Vec<_> = saved.list().iter().map(|one| one.label().to_string()).collect();
    anyhow::ensure!(saved.len() == before.len() && saved[0] == "看磁盘", "重开以后不对：{saved:?}");

    // “快捷命令”那个下拉里也能点。
    press(cx, "ctrl-l")?;
    menu(app, cx, &Owner::Shortcuts(id), "down enter").await?;
    let line = first.command.clone();
    wait(cx, "从下拉里填进去", 5, |_| (count(&shared, &line) == 1).then_some(())).await?;
    press(cx, "ctrl-c")?;

    // vim 开着时一个字母就是一个操作，不能填。
    type_line(cx, "vim -u NONE")?;
    let full = || shared.term.lock().mode().contains(TermMode::ALT_SCREEN);
    wait(cx, "vim 打开", 5, |_| full().then_some(())).await?;
    pause(cx, 500).await;
    let before = screen(&shared);
    app.update_in(cx, |app, window, cx| app.fill(id, first.id, window, cx))?;
    pause(cx, 700).await;
    anyhow::ensure!(screen(&shared) == before, "vim 开着也填进去了");
    type_line(cx, ":q!")?;
    wait(cx, "vim 退出", 5, |_| (!full()).then_some(())).await?;
    pass("shortcuts", "新建、编辑、删除、重开还在；点了只填不运行，按住的回车不算，vim 开着不填");
    Ok(())
}

async fn closing(app: &App_, cx: &mut Cx, id: usize, host: &Host, password: &str) -> anyhow::Result<()> {
    let second = connect(app, cx, host, password)?;
    connected(app, cx, second).await?;
    let desk = Desk::open(app, cx, second).await?;
    // 只占个大小，不真写进 3 GB。
    let big = store::data_dir().join("files/closing");
    fs::create_dir_all(&big)?;
    fs::File::create(big.join("huge.bin"))?.set_len(3 << 30)?;
    desk.go(cx, Side::Local, local(&big)).await?;
    let own = desk.own_folder(cx).await?;
    desk.click(cx, Side::Local, "huge.bin", Modifiers::default())?;
    desk.send(cx, Side::Local).await?;
    let done = |cx: &mut Cx| desk.files.read_with(cx, |files, _| files.rows[0].meter.done());
    wait(cx, "开始传", 20, |cx| (done(cx) > 1 << 20).then_some(())).await?;

    let asked = |cx: &mut Cx| {
        app.update(cx, |app, _| {
            (matches!(app.dialog, Some(Dialog::Close(_))), app.session(second).is_some())
        })
    };
    app.update_in(cx, |app, window, cx| app.ask_close(second, window, cx))?;
    pause(cx, 300).await;
    anyhow::ensure!(asked(cx)? == (true, true), "还在传，关标签前没有问");
    press(cx, "escape")?;
    anyhow::ensure!(asked(cx)? == (false, true), "取消以后标签不该关");
    let before = done(cx);
    wait(cx, "取消以后接着传", 20, |cx| (done(cx) > before).then_some(())).await?;
    app.update_in(cx, |app, window, cx| {
        app.ask_close(second, window, cx);
        app.close_anyway(window, cx)
    })?;
    anyhow::ensure!(asked(cx)? == (false, false), "点了“关掉标签”却没关");

    // 从另一个标签看：没留下完整的，也没留下半截的。
    let Place::Remote(folder) = &own else { unreachable!() };
    let folder = folder.to_string();
    let mut left = String::new();
    for _ in 0..20 {
        left = ask(app, cx, id, &format!("ls -A {folder}")).await?;
        if left.is_empty() {
            break;
        }
        pause(cx, 300).await;
    }
    anyhow::ensure!(left.is_empty(), "服务器上留下了：{left}");

    // 关的时候服务器正卡着，删不掉：先记住，下次连上再删。
    let slow = connect(app, cx, host, password)?;
    connected(app, cx, slow).await?;
    let desk = Desk::open(app, cx, slow).await?;
    desk.go(cx, Side::Local, local(&big)).await?;
    desk.go(cx, Side::Remote, own.clone()).await?;
    desk.click(cx, Side::Local, "huge.bin", Modifiers::default())?;
    desk.send(cx, Side::Local).await?;
    let done = |cx: &mut Cx| desk.files.read_with(cx, |files, _| files.rows[0].meter.done());
    wait(cx, "再传一次", 20, |cx| (done(cx) > 1 << 20).then_some(())).await?;
    ask(app, cx, id, "pkill -STOP -f internal-sftp; echo ok").await?;
    app.update_in(cx, |app, window, cx| app.close_session(slow, window, cx))?;
    pause(cx, 6500).await;
    let left = ask(app, cx, id, &format!("pkill -KILL -f internal-sftp; sleep 1; ls -A {folder}")).await?;
    anyhow::ensure!(left.ends_with(".part"), "这一步没有考到：{left}");
    let after = connect(app, cx, host, password)?;
    connected(app, cx, after).await?;
    let mut left = left;
    for _ in 0..20 {
        pause(cx, 300).await;
        left = ask(app, cx, id, &format!("ls -A {folder}")).await?;
        if left.is_empty() {
            break;
        }
    }
    anyhow::ensure!(left.is_empty(), "重新连上也没收拾：{left}");
    close(app, cx, after)?;

    // 没东西在传，点叉就直接关。
    let third = connect(app, cx, host, password)?;
    connected(app, cx, third).await?;
    app.update_in(cx, |app, window, cx| app.ask_close(third, window, cx))?;
    let gone = app.update(cx, |app, _| app.dialog.is_none() && app.session(third).is_none())?;
    anyhow::ensure!(gone, "没东西在传，不该问");
    fs::remove_dir_all(&big)?;
    switch(app, cx, id, Tab::Terminal)?;
    pass("close-busy", "还在传会先问；取消接着传，关掉后服务器上什么都没留下，当时删不掉的下次连上就删");
    Ok(())
}

/// 停在指定的画面给人看。
pub async fn pose(
    app: &App_,
    cx: &mut Cx,
    id: usize,
    hold: &str,
    host: &Host,
    password: &str,
) -> anyhow::Result<()> {
    match hold {
        // 真的读 5 分钟，中间让服务器忙几阵子。
        "monitor" => {
            switch(app, cx, id, Tab::Monitor)?;
            let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
            let work = "for i in 1 2 3 4 5 6; do timeout $((i*4)) sh -c 'while :; do :; done'; \
                        head -c $((i*2000000)) /dev/urandom | base64 | head -c $((i*1500000)); sleep 14; done";
            view.update(cx, |view, cx| {
                view.fill_command(work, cx);
                view.fill_command("\n", cx);
            });
            pause(cx, 306_000).await;
        }
        // 照草稿的样子编一份数，用来和草稿逐处比。
        "monitor-demo" => {
            switch(app, cx, id, Tab::Monitor)?;
            monitor(app, cx, id)?.update(cx, |monitor, cx| {
                monitor.disconnected();
                monitor.pretend("Ubuntu 24.04", demo());
                cx.notify();
            });
        }
        "monitor-odd" | "monitor-mute" => {
            let user = hold.trim_start_matches("monitor-").to_string();
            let name = "Web 服务器".into();
            let odd = connect(app, cx, &Host { user, name, ..host.clone() }, password)?;
            connected(app, cx, odd).await?;
            switch(app, cx, odd, Tab::Monitor)?;
            let page = monitor(app, cx, odd)?;
            wait(cx, "说明", 30, |cx| page.read_with(cx, |page, _| page.trouble())).await?;
        }
        // 服务器卡住了，正在自己重试。
        "monitor-stale" => {
            switch(app, cx, id, Tab::Monitor)?;
            let page = monitor(app, cx, id)?;
            page.update(cx, |page, _| page.pretend("Ubuntu 24.04", demo()));
            reading(&page, cx, "真的数字", 10, |now| now.cores != 4 && now.cpu.is_some()).await?;
            ask(app, cx, id, "pkill -STOP -f '[@]system'; echo ok").await?;
            switch(app, cx, id, Tab::Monitor)?;
            wait(cx, "说图是旧的", 30, |cx| page.read_with(cx, |page, _| page.is_stale().then_some(()))).await?;
            // 停在这个样子。
            page.update(cx, |page, cx| {
                page.freeze();
                cx.notify();
            });
        }
        "monitor-closed" => {
            pause(cx, 500).await;
            type_line(cx, "exit")?;
            pause(cx, 1500).await;
            switch(app, cx, id, Tab::Monitor)?;
        }
        "close-busy" => {
            let desk = Desk::open(app, cx, id).await?;
            let big = store::data_dir().join("files/closing");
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
            app.update_in(cx, |app, window, cx| app.ask_close(id, window, cx))?;
        }
        _ => {
            pause(cx, 500).await;
            type_line(cx, "ls -la --color=always /etc | head -20")?;
            pause(cx, 500).await;
            let logs = store::Shortcut { id: 0, name: "看日志".into(), command: "tail -f /var/log/syslog".into(), group: String::new() };
            let last = app.update(cx, |app, _| {
                app.shortcuts.put(logs)?;
                anyhow::Ok(app.shortcuts.list().last().unwrap().clone())
            })??;
            match hold {
                "shortcut" => app.update_in(cx, |app, window, cx| app.ask_shortcut(None, window, cx))?,
                "shortcut-delete" => app.update_in(cx, |app, window, cx| {
                    app.ask_delete(Doomed::Shortcut(last), window, cx)
                })?,
                // 真的点在那一条上，看菜单开在哪里。
                "shortcut-menu" => {
                    pause(cx, 300).await;
                    hunt(app, cx, last.id).await?;
                }
                _ => {
                    let size = cx.update(|window, _| window.viewport_size())?;
                    let at = point(px(262.), size.height - px(47.));
                    mouse(cx, at, MouseButton::Left, 1, Modifiers::default())?;
                }
            }
        }
    }
    pause(cx, 500).await;
    Ok(())
}

fn demo() -> Vec<Reading> {
    const GB: u64 = 1 << 30;
    let disk = |at: &str, source: &str, used: f64, total: u64, percent| Disk {
        source: source.into(),
        at: at.into(),
        usage: Usage { used: (used * GB as f64) as u64, total: total * GB },
        percent,
        io_speed: None,
    };
    let disks = vec![
        disk("/", "/dev/vda1", 29., 80, 37),
        disk("/data", "/dev/vdb1", 412., 500, 82),
        disk("/boot", "/dev/vda2", 0.3, 1, 30),
        disk("/mnt/backup", "/dev/vdc1", 921.6, 2048, 45),
    ];
    let wave = |beat: usize, pace: f64| (beat as f64 / pace).sin() + (beat as f64 / pace * 2.7).sin() * 0.6;
    (0..=100)
        .map(|beat| Reading {
            cores: 4,
            load: ["0.42", "0.51", "0.48"].map(String::from),
            uptime: 1_052_880. + beat as f64 * 3.,
            cpu: Some((0.33 + wave(beat, 7.) * 0.09) as f32),
            memory: Usage {
                used: ((2.05 + wave(beat, 9.) * 0.05) * GB as f64) as u64,
                total: 8 * GB,
            },
            net: Some(Net {
                name: "eth0".into(),
                speed: Some([
                    ((3. + wave(beat, 5.) * 1.7) * 1048576.) as u64,
                    ((0.8 + wave(beat, 11.) * 0.25) * 1048576.) as u64,
                ]),
            }),
            disks: disks.clone(),
            ..Default::default()
        })
        .collect()
}
