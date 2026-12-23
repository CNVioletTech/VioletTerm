//! 自动验收：在真窗口里连一台临时测试服务器，把关键动作走一遍，结果打印到标准输出。
//! 只在打开 selftest 功能时编译。需要的环境变量：
//!   SSH_TOOL_SELFTEST       端口号，服务器固定是 127.0.0.1，用户名固定是 tester
//!   SSH_TOOL_SELFTEST_PW    存着临时密码的文件
//!   SSH_TOOL_SELFTEST_FP    服务器真实指纹，用来核对界面上显示的对不对
//!   SSH_TOOL_SELFTEST_HOLD  测完以后停在哪一屏给人看：shell、vim、top、ime、key、changed；
//!                           idle 是只连上一个终端就停，用来量空闲内存；home 再切回首页

use super::*;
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
    for key in keys.split(' ') {
        cx.update(|window, cx| window.dispatch_keystroke(Keystroke::parse(key).unwrap(), cx))?;
    }
    Ok(())
}

/// 像人打字那样一个键一个键按。
fn type_line(cx: &mut Cx, text: &str) -> anyhow::Result<()> {
    for c in text.chars() {
        let key = Keystroke {
            modifiers: Default::default(),
            key: if c == ' ' { "space".into() } else { c.to_string() },
            key_char: Some(c.to_string()),
        };
        cx.update(|window, cx| window.dispatch_keystroke(key, cx))?;
    }
    press(cx, "enter")
}

fn connect(app: &App_, cx: &mut Cx, port: u16, password: &str) -> anyhow::Result<usize> {
    let host = Host {
        name: "本机测试".into(),
        addr: "127.0.0.1".into(),
        port,
        user: "tester".into(),
        group: DEFAULT_GROUP.into(),
    };
    let password = password.to_string();
    app.update_in(cx, |app, window, cx| {
        if !app.hosts.hosts.contains(&host) {
            app.hosts.add(host.clone()).unwrap();
        }
        app.connect(host, password, window, cx);
        app.active.unwrap()
    })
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
    cx.update(|window, _| window.activate_window())?;
    pause(cx, 800).await;

    // 1. 第一次连接要停下来让人核对指纹
    let first = if matches!(hold.as_str(), "idle" | "home") { password } else { "definitely-wrong" };
    let id = connect(&app, cx, port, first)?;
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
    if matches!(hold.as_str(), "idle" | "home") {
        wait(cx, "连上", 20, |cx| {
            app.update(cx, |app, _| {
                matches!(app.session(id)?.status, Status::Connected).then_some(())
            })
            .ok()?
        })
        .await?;
        if hold == "home" {
            app.update_in(cx, |app, window, cx| app.show(None, window, cx))?;
        }
        return Ok(());
    }

    // 2. 密码错
    let why = wait(cx, "登录失败", 20, |cx| failure(&app, cx, id)).await?;
    anyhow::ensure!(why == Failure::Auth, "应该是密码不对，结果是 {why:?}");
    pass("wrong-password", "提示用户名或密码不对");

    // 3. 密码对，而且不再问指纹
    let id = connect(&app, cx, port, password)?;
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

    // 5. 窗口大小同步给服务器
    cx.update(|window, _| window.resize(size(px(1040.), px(700.))))?;
    pause(cx, 700).await;
    let fit = view.read_with(cx, |view, _| view.size());
    type_line(cx, "stty size")?;
    let expect = format!("{} {}", fit.rows, fit.cols);
    wait(cx, "stty 结果", 10, |_| {
        screen(&shared).iter().any(|line| *line == expect).then_some(())
    })
    .await?;
    cx.update(|window, _| window.resize(size(px(1180.), px(761.))))?;
    pause(cx, 500).await;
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
    let blocked = connect(&app, cx, port, password)?;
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
    app.update_in(cx, |app, window, cx| app.close_session(blocked, window, cx))?;
    app.update_in(cx, |app, window, cx| app.show(Some(id), window, cx))?;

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
