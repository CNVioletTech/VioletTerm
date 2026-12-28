//! 文件管理的自动验收：浏览、新建、改名、删除、上传下载、同名、取消、断线、1 GB 大文件。
//! 本地的东西都放在这次验收自己的数据文件夹里，服务器上的放在测试账号的家目录里。

use super::*;
use crate::app::{
    file_dialogs::FileDialog,
    files::{Files, State},
};
use crate::copy;
use crate::files::{Entry, Place, Side, Trouble, background};
use crate::transfer::Answer;
use gpui::{
    Modifiers, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Pixels, PlatformInput,
    Point,
};
use sha2::{Digest as _, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::{Read as _, Write as _},
    path::{Path, PathBuf},
};

const MB: u64 = 1024 * 1024;

pub struct Desk {
    app: App_,
    id: usize,
    pub files: Entity<Files>,
    /// 本地放测试文件的地方。
    room: PathBuf,
}

pub fn local(path: impl Into<PathBuf>) -> Place {
    Place::Local(path.into())
}

/// 内容看着乱、每次都一样的文件。
fn fill(path: &Path, bytes: u64, seed: u64) -> anyhow::Result<()> {
    let mut file = std::io::BufWriter::with_capacity(1 << 20, fs::File::create(path)?);
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut left = bytes as usize;
    while left > 0 {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        let part = state.to_le_bytes();
        let part = &part[..left.min(8)];
        file.write_all(part)?;
        left -= part.len();
    }
    file.flush()?;
    Ok(())
}

fn checksum(path: &Path) -> anyhow::Result<String> {
    let mut file = fs::File::open(path)?;
    let (mut hash, mut buffer) = (Sha256::new(), vec![0; 1 << 20]);
    loop {
        match file.read(&mut buffer)? {
            0 => break,
            read => hash.update(&buffer[..read]),
        }
    }
    Ok(hash.finalize().iter().map(|byte| format!("{byte:02x}")).collect())
}

/// 文件夹里所有东西：相对位置和内容，文件夹没有内容。
fn tree(root: &Path) -> anyhow::Result<BTreeMap<PathBuf, Option<Vec<u8>>>> {
    let mut found = BTreeMap::new();
    let mut todo = vec![root.to_path_buf()];
    while let Some(folder) = todo.pop() {
        for entry in fs::read_dir(folder)? {
            let path = entry?.path();
            let name = path.strip_prefix(root)?.to_path_buf();
            if path.is_dir() {
                found.insert(name, None);
                todo.push(path);
            } else {
                found.insert(name, Some(fs::read(&path)?));
            }
        }
    }
    Ok(found)
}

/// 真的鼠标事件，和人点的走一样的路。
pub fn mouse(
    cx: &mut Cx,
    position: Point<Pixels>,
    button: MouseButton,
    click_count: usize,
    modifiers: Modifiers,
) -> anyhow::Result<()> {
    let events = [
        PlatformInput::MouseMove(MouseMoveEvent { position, modifiers, ..Default::default() }),
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        }),
        PlatformInput::MouseUp(MouseUpEvent { button, position, modifiers, click_count }),
    ];
    for event in events {
        cx.update(|window, cx| window.dispatch_event(event, cx))?;
    }
    Ok(())
}

impl Desk {
    pub async fn open(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<Self> {
        let room = store::data_dir().join("files");
        fs::create_dir_all(&room)?;
        let files = app.update(cx, |app, _| app.session(id).unwrap().files.clone().unwrap())?;
        // 不看这台电脑上真正的家目录。
        let at = local(&room);
        files.update(cx, |files, _| files.panes[Side::Local as usize].at = at);
        let desk = Self { app: app.clone(), id, files, room };
        app.update_in(cx, |app, window, cx| app.open_files(window, cx))?;
        let tab = app.update(cx, |app, _| app.session(id).map(|session| session.tab))?;
        anyhow::ensure!(tab == Some(Tab::Files), "首页的“文件管理”没有切过来");
        desk.settle(cx).await?;
        Ok(desk)
    }

    /// 等两边都列完，再等画面画出来。
    async fn settle(&self, cx: &mut Cx) -> anyhow::Result<()> {
        wait(cx, "文件列出来", 20, |cx| {
            self.files.read_with(cx, |files, _| {
                files.panes.iter().all(|pane| pane.is_settled()).then_some(())
            })
        })
        .await?;
        // 文件夹是空的、打不开的时候没有列表，不用等。
        wait(cx, "列表画出来（窗口可能被挡住了）", 10, |cx| {
            let drawn = [Side::Local, Side::Remote].iter().all(|side| {
                let [_, top, _, bottom] = self.frame(cx, *side);
                self.names(cx, *side).is_empty() || bottom > top
            });
            drawn.then_some(())
        })
        .await
        .or_else(|err| {
            let front = cx.update(|window, _| window.is_window_active())?;
            Err(err.context(format!("窗口在最前面：{front}")))
        })?;
        pause(cx, 120).await;
        Ok(())
    }

    fn names(&self, cx: &mut Cx, side: Side) -> Vec<String> {
        self.files.read_with(cx, |files, _| {
            files.pane(side).entries.iter().map(|entry| entry.name.clone()).collect()
        })
    }

    fn chosen(&self, cx: &mut Cx, side: Side) -> Vec<String> {
        self.files.read_with(cx, |files, _| {
            files.pane(side).chosen().into_iter().map(|entry| entry.name).collect()
        })
    }

    fn at(&self, cx: &mut Cx, side: Side) -> Place {
        self.files.read_with(cx, |files, _| files.pane(side).at.clone())
    }

    fn trouble(&self, cx: &mut Cx, side: Side) -> Option<Trouble> {
        self.files.read_with(cx, |files, _| files.pane(side).trouble.clone())
    }

    pub async fn go(&self, cx: &mut Cx, side: Side, to: Place) -> anyhow::Result<()> {
        self.files.update_in(cx, |files, window, cx| files.go(side, to, window, cx))?;
        self.settle(cx).await
    }

    /// 在路径栏里打字，按回车。
    async fn type_path(&self, cx: &mut Cx, side: Side, path: &str) -> anyhow::Result<()> {
        let input = self.files.read_with(cx, |files, _| files.pane(side).path.clone());
        set(cx, &input, path)?;
        cx.update(|window, cx| input.update(cx, |input, cx| input.focus(window, cx)))?;
        press(cx, "enter")?;
        self.settle(cx).await
    }

    /// 列表在窗口里的位置：左、上、右、下。
    fn frame(&self, cx: &mut Cx, side: Side) -> [Pixels; 4] {
        self.files.read_with(cx, |files, _| {
            let bounds = files.pane(side).scroll.0.borrow().base_handle.bounds();
            [bounds.left(), bounds.top(), bounds.right(), bounds.bottom()]
        })
    }

    /// 这个名字的那一行在哪里。只管不用滚动就看得见的。
    fn spot(&self, cx: &mut Cx, side: Side, name: &str) -> anyhow::Result<Point<Pixels>> {
        let index = self.names(cx, side).iter().position(|found| found == name);
        let index = index.ok_or_else(|| anyhow::anyhow!("列表里没有 {name}"))?;
        let [left, top, _, bottom] = self.frame(cx, side);
        let at = point(left + px(80.), top + px(30. * index as f32 + 15.));
        anyhow::ensure!(at.y < bottom, "{name} 要滚动才看得见");
        Ok(at)
    }

    pub fn click(&self, cx: &mut Cx, side: Side, name: &str, keys: Modifiers) -> anyhow::Result<()> {
        let at = self.spot(cx, side, name)?;
        mouse(cx, at, MouseButton::Left, 1, keys)
    }

    async fn enter(&self, cx: &mut Cx, side: Side, name: &str) -> anyhow::Result<()> {
        let at = self.spot(cx, side, name)?;
        mouse(cx, at, MouseButton::Left, 1, Modifiers::default())?;
        mouse(cx, at, MouseButton::Left, 2, Modifiers::default())?;
        self.settle(cx).await
    }

    /// 点列表下面的“上传”或“下载”。
    pub async fn send(&self, cx: &mut Cx, side: Side) -> anyhow::Result<()> {
        let rows = |cx: &mut Cx| self.files.read_with(cx, |files, _| files.rows.len());
        let before = rows(cx);
        // 电脑忙的时候，按钮要过一会儿才画成能点的。
        for _ in 0..15 {
            pause(cx, 120).await;
            let [_, _, right, bottom] = self.frame(cx, side);
            let button = point(right - px(45.), bottom + px(22.));
            mouse(cx, button, MouseButton::Left, 1, Modifiers::default())?;
            if rows(cx) > before {
                return Ok(());
            }
        }
        let front = cx.update(|window, _| window.is_window_active())?;
        anyhow::bail!("点了按钮没有开始传（窗口在最前面：{front}）")
    }

    /// 等所有的都传完或停下，返回一共几行、几行没传成。
    async fn sent(&self, cx: &mut Cx, seconds: u64) -> anyhow::Result<()> {
        wait(cx, "传完", seconds, |cx| {
            self.files.read_with(cx, |files, _| {
                files.rows.iter().all(|row| !matches!(row.state, State::Active)).then_some(())
            })
        })
        .await?;
        self.files.read_with(cx, |files, _| {
            for row in &files.rows {
                match &row.state {
                    State::Done(report) if report.failed == 0 => {}
                    State::Done(report) => {
                        anyhow::bail!("{} 里有没传成的：{:?}", row.from.name, report.first)
                    }
                    State::Failed { why, .. } => {
                        anyhow::bail!("{} 没传成：{why:?}", row.from.name)
                    }
                    State::Active => unreachable!(),
                }
            }
            anyhow::Ok(())
        })?;
        // 目标文件夹会自己刷新。
        pause(cx, 400).await;
        self.settle(cx).await
    }

    fn tidy(&self, cx: &mut Cx) {
        self.files.update(cx, |files, _| files.rows.clear());
    }

    /// 在菜单弹出来以后用键盘选。
    async fn right_click(
        &self,
        cx: &mut Cx,
        side: Side,
        name: Option<&str>,
        keys: &'static str,
    ) -> anyhow::Result<()> {
        let at = match name {
            Some(name) => self.spot(cx, side, name)?,
            None => {
                let [left, _, _, bottom] = self.frame(cx, side);
                point(left + px(80.), bottom - px(8.))
            }
        };
        mouse(cx, at, MouseButton::Right, 1, Modifiers::default())?;
        anyhow::ensure!(self.app.update(cx, |app, _| app.menu.is_some())?, "右键没弹出菜单");
        pause(cx, 300).await;
        press(cx, keys)?;
        pause(cx, 300).await;
        anyhow::ensure!(self.app.update(cx, |app, _| app.menu.is_none())?, "选完以后菜单没关");
        Ok(())
    }

    /// 在“新建文件夹”或“改名”里填名字、按回车。返回框里说的问题，成功就是 None。
    async fn answer_name(&self, cx: &mut Cx, text: &str) -> anyhow::Result<Option<String>> {
        let input = self.app.update(cx, |app, _| match &app.dialog {
            Some(Dialog::File(FileDialog::Name { name, .. })) => Some(name.clone()),
            _ => None,
        })?;
        let input = input.ok_or_else(|| anyhow::anyhow!("没有弹出填名字的框"))?;
        set(cx, &input, text)?;
        press(cx, "enter")?;
        let said = wait(cx, "新建或改名的结果", 10, |cx| {
            self.app
                .update(cx, |app, _| match &app.dialog {
                    Some(Dialog::File(FileDialog::Name { error, working, .. })) => {
                        let error = error.as_ref().map(|why| why.to_string());
                        (working.is_none() && error.is_some()).then_some(error)
                    }
                    _ => Some(None),
                })
                .ok()?
        })
        .await?;
        self.settle(cx).await?;
        Ok(said)
    }

    /// 直接问服务器，不看界面上的列表。
    async fn ask_server(&self, cx: &mut Cx, at: &Place) -> anyhow::Result<Vec<Entry>> {
        let lane = self.files.read_with(cx, |files, _| files.lane());
        let lane = lane.ok_or_else(|| anyhow::anyhow!("没连着"))?;
        let at = at.clone();
        background(async move { lane.list(&at).await })
            .await
            .map_err(|why| anyhow::anyhow!("服务器列不出来：{why:?}"))
    }

    fn shared(&self, cx: &mut Cx) -> anyhow::Result<Arc<Shared>> {
        let view = self.app.update(cx, |app, _| {
            app.session(self.id).map(|session| session.view.clone())
        })?;
        let view = view.ok_or_else(|| anyhow::anyhow!("会话没了"))?;
        Ok(view.read_with(cx, |view, _| view.shared().clone()))
    }

    /// 在服务器上建一个这次运行专用的文件夹，走进去。上次剩下的东西碍不着这次。
    pub async fn own_folder(&self, cx: &mut Cx) -> anyhow::Result<Place> {
        let run = run_folder();
        self.command(cx, &format!("mkdir ~/{run}; cd ~/{run}")).await?;
        let own = Place::Remote(format!("/home/tester/{run}").as_str().into());
        self.go(cx, Side::Remote, own.clone()).await?;
        anyhow::ensure!(self.at(cx, Side::Remote) == own, "没有走进专用的文件夹");
        Ok(own)
    }

    /// 在终端里跑一条命令，等它跑完。
    async fn command(&self, cx: &mut Cx, line: &str) -> anyhow::Result<()> {
        self.switch(cx, Tab::Terminal)?;
        pause(cx, 200).await;
        press(cx, "ctrl-l")?;
        // 重新连上以后终端又回到家目录，所以每次都先走进去。
        type_line(cx, &format!("cd ~/{}; {line}; echo done-$((3+4))", run_folder()))?;
        let shared = self.shared(cx)?;
        wait(cx, "命令跑完", 10, |_| (count(&shared, "done-7") > 0).then_some(())).await?;
        self.switch(cx, Tab::Files)?;
        pause(cx, 200).await;
        Ok(())
    }

    fn switch(&self, cx: &mut Cx, tab: Tab) -> anyhow::Result<()> {
        self.app.update_in(cx, |app, window, cx| app.switch(self.id, tab, window, cx))
    }

    /// 在终端里算服务器上那个文件的校验码。
    async fn remote_checksum(&self, cx: &mut Cx, path: &str) -> anyhow::Result<String> {
        self.switch(cx, Tab::Terminal)?;
        pause(cx, 200).await;
        press(cx, "ctrl-l")?;
        type_line(cx, &format!("cd ~/{}; echo sum=$(sha256sum '{path}' | cut -c1-64)", run_folder()))?;
        let shared = self.shared(cx)?;
        let sum = wait(cx, "服务器算完校验码", 60, |_| {
            screen(&shared).into_iter().find_map(|line| {
                line.strip_prefix("sum=").filter(|sum| sum.len() == 64).map(String::from)
            })
        })
        .await?;
        self.switch(cx, Tab::Files)?;
        pause(cx, 200).await;
        Ok(sum)
    }
}

fn run_folder() -> String {
    format!("run-{}", std::process::id())
}

fn no_parts(found: &[Entry]) -> anyhow::Result<()> {
    let left = found.iter().find(|entry| entry.name.ends_with(".part"));
    anyhow::ensure!(left.is_none(), "留下了半截文件：{}", left.unwrap().name);
    Ok(())
}

pub async fn check(app: &App_, cx: &mut Cx, id: usize, host: &Host, password: &str) -> anyhow::Result<()> {
    let none = Modifiers::default();
    let add = cx.update(|_, cx| Modifiers::secondary_key(cx))?;
    let room = store::data_dir().join("files");
    let web = room.join("web");
    for folder in ["assets/deep/er", "空的"] {
        fs::create_dir_all(web.join(folder))?;
    }
    for (name, bytes) in
        [("b.txt", 300), ("A.txt", 9000), ("说明 文档.txt", 40), (".env", 12), ("empty", 0)]
    {
        fill(&web.join(name), bytes, bytes)?;
    }
    for number in 0..120 {
        fill(&web.join(format!("assets/{number:03}.bin")), number * 997, number + 1)?;
    }
    fill(&web.join("assets/deep/er/40000.bin"), 40_000, 7)?;

    // 1. 浏览
    let desk = Desk::open(app, cx, id).await?;
    let home = desk.at(cx, Side::Remote);
    anyhow::ensure!(home.shown() == "/home/tester", "没有从家目录开始：{}", home.shown());
    desk.enter(cx, Side::Local, "web").await?;
    let sorted = ["assets", "空的", "A.txt", "b.txt", "empty", "说明 文档.txt", ".env"];
    anyhow::ensure!(desk.names(cx, Side::Local) == sorted, "顺序不对：{:?}", desk.names(cx, Side::Local));
    let [left, top, right, _] = desk.frame(cx, Side::Local);
    mouse(cx, point(right - px(140.), top - px(17.)), MouseButton::Left, 1, none)?;
    let by_size = ["assets", "空的", "empty", "说明 文档.txt", "b.txt", "A.txt", ".env"];
    anyhow::ensure!(desk.names(cx, Side::Local) == by_size, "点“大小”没有按大小排：{:?}", desk.names(cx, Side::Local));
    pause(cx, 120).await;
    desk.click(cx, Side::Local, "empty", none)?;
    desk.click(cx, Side::Local, "b.txt", Modifiers { shift: true, ..none })?;
    anyhow::ensure!(desk.chosen(cx, Side::Local) == ["empty", "说明 文档.txt", "b.txt"], "Shift 连选不对");
    desk.click(cx, Side::Local, "说明 文档.txt", add)?;
    anyhow::ensure!(desk.chosen(cx, Side::Local) == ["empty", "b.txt"], "按住再点没有去掉一个");
    press(cx, if cfg!(target_os = "macos") { "cmd-a" } else { "ctrl-a" })?;
    anyhow::ensure!(desk.chosen(cx, Side::Local).len() == 7, "全选不对");
    mouse(cx, point(left + px(27.), top - px(58.)), MouseButton::Left, 1, none)?;
    desk.settle(cx).await?;
    anyhow::ensure!(desk.at(cx, Side::Local) == local(&room), "没有回到上一层");
    anyhow::ensure!(desk.chosen(cx, Side::Local) == ["web"], "回到上一层没有选中刚才的文件夹");
    desk.type_path(cx, Side::Remote, "/etc").await?;
    anyhow::ensure!(desk.names(cx, Side::Remote).contains(&"ssh".into()), "路径栏没有走到 /etc");
    desk.type_path(cx, Side::Remote, "/root").await?;
    anyhow::ensure!(desk.trouble(cx, Side::Remote) == Some(Trouble::Denied(Side::Remote)), "/root 应该说没有权限");
    desk.type_path(cx, Side::Remote, "/没有这里").await?;
    anyhow::ensure!(desk.trouble(cx, Side::Remote) == Some(Trouble::Missing(Side::Remote)), "应该说找不到");
    desk.type_path(cx, Side::Remote, "~").await?;
    anyhow::ensure!(desk.at(cx, Side::Remote) == home && desk.trouble(cx, Side::Remote).is_none(), "没有回到家目录");
    if cfg!(windows) {
        desk.go(cx, Side::Local, local("")).await?;
        anyhow::ensure!(desk.names(cx, Side::Local).iter().any(|name| name.starts_with("C:")), "看不到盘符");
        desk.go(cx, Side::Local, local(&room)).await?;
    }
    pass("files-browse", "双击进、往上走、路径栏、排序、连选都对；没权限和找不到说得清楚");

    // 2. 新建和改名
    let home = desk.own_folder(cx).await?;
    desk.right_click(cx, Side::Remote, None, "down enter").await?;
    anyhow::ensure!(desk.answer_name(cx, "收件").await?.is_none(), "新建文件夹没成");
    anyhow::ensure!(desk.chosen(cx, Side::Remote) == ["收件"], "新建以后没有选中它");
    desk.right_click(cx, Side::Remote, None, "down enter").await?;
    for (bad, why) in [("", "名称没填"), ("a/b", copy::get().name_bad), ("收件", copy::get().name_taken)] {
        let said = desk.answer_name(cx, bad).await?;
        anyhow::ensure!(said.as_deref() == Some(why), "名字“{bad}”应该说“{why}”，说的是 {said:?}");
    }
    press(cx, "escape")?;
    pause(cx, 200).await;
    desk.right_click(cx, Side::Remote, Some("收件"), "down down down enter").await?;
    anyhow::ensure!(desk.answer_name(cx, "收件夹").await?.is_none(), "改名没成");
    let now = desk.names(cx, Side::Remote);
    anyhow::ensure!(
        now.contains(&"收件夹".into()) && !now.contains(&"收件".into()),
        "改名以后应该只剩新名字：{now:?}"
    );
    pass("files-make", "新建、改名都对；空名字、不能用的符号、重名都拦下了");

    // 3. 整个文件夹传上去，再传回来，一个字节都不能差
    desk.enter(cx, Side::Remote, "收件夹").await?;
    let inbox = desk.at(cx, Side::Remote);
    desk.click(cx, Side::Local, "web", none)?;
    desk.send(cx, Side::Local).await?;
    desk.sent(cx, 60).await?;
    anyhow::ensure!(desk.names(cx, Side::Remote) == ["web"], "传完以后服务器那边没有刷新");
    let back = room.join("back");
    fs::create_dir(&back)?;
    desk.go(cx, Side::Local, local(&back)).await?;
    desk.click(cx, Side::Remote, "web", none)?;
    desk.send(cx, Side::Remote).await?;
    desk.sent(cx, 60).await?;
    let (ours, theirs) = (tree(&web)?, tree(&back.join("web"))?);
    anyhow::ensure!(ours == theirs, "传一个来回以后不一样了：{} 个和 {} 个", ours.len(), theirs.len());
    let sum = desk.remote_checksum(cx, "收件夹/web/assets/119.bin").await?;
    anyhow::ensure!(sum == checksum(&web.join("assets/119.bin"))?, "服务器上的内容不对");
    // 服务器分大小写、本地磁盘不分：两个都要在，不能后一个盖掉前一个。
    desk.command(cx, "mkdir case; echo one > case/README; echo two > case/readme").await?;
    desk.go(cx, Side::Remote, home.clone()).await?;
    desk.click(cx, Side::Remote, "case", none)?;
    desk.send(cx, Side::Remote).await?;
    desk.sent(cx, 20).await?;
    let mut texts: Vec<_> = tree(&back.join("case"))?.into_values().flatten().collect();
    texts.sort();
    anyhow::ensure!(texts == [b"one\n", b"two\n"], "只差大小写的两个文件少了一个");
    // 刷新撞上用户要去别的文件夹：听用户的。
    desk.files.update_in(cx, |files, window, cx| {
        files.go(Side::Remote, Place::Remote("/etc".into()), window, cx);
        files.reveal(Side::Remote, home.join("case"), window, cx);
        assert!(!files.can_send(Side::Remote), "还没到新文件夹就能点下载");
    })?;
    pause(cx, 600).await;
    desk.settle(cx).await?;
    anyhow::ensure!(desk.at(cx, Side::Remote).shown() == "/etc", "刷新把用户拉回了原来的文件夹");
    // 只断传文件的通道，终端还连着：自己重开，不用重连。
    desk.command(cx, "pkill -f internal-sftp").await?;
    pause(cx, 1200).await;
    desk.go(cx, Side::Remote, inbox.clone()).await?;
    anyhow::ensure!(desk.trouble(cx, Side::Remote).is_none(), "通道断了以后看不了文件夹");
    desk.tidy(cx);
    desk.click(cx, Side::Local, "case", none)?;
    desk.send(cx, Side::Local).await?;
    desk.sent(cx, 20).await?;
    let went = desk.names(cx, Side::Remote);
    anyhow::ensure!(went == ["case", "web"], "通道断了以后传不了：{went:?}");
    pass("files-send", format!("{} 个文件和文件夹传上去再传回来，完全一样", ours.len()));

    // 4. 同名：先问再动
    desk.tidy(cx);
    desk.go(cx, Side::Local, local(&web)).await?;
    desk.go(cx, Side::Remote, inbox.join("web")).await?;
    let asked = |cx: &mut Cx| desk.files.read_with(cx, |files, _| files.questions.len());
    fill(&web.join("A.txt"), 5000, 99)?;
    desk.go(cx, Side::Local, local(&web)).await?;
    desk.click(cx, Side::Local, "A.txt", none)?;
    desk.send(cx, Side::Local).await?;
    wait(cx, "同名询问", 10, |cx| (asked(cx) == 1).then_some(())).await?;
    pause(cx, 200).await;
    let shown = app.update_in(cx, |app, _, cx| app.question_dialog(cx).is_some())?;
    anyhow::ensure!(shown, "同名询问没有弹出来");
    desk.files.update(cx, |files, cx| {
        let number = files.questions[0].number;
        files.answer(number, Answer::KeepBoth, cx);
        // 手快又点了一下，不能算数。
        files.answer(number, Answer::Overwrite, cx);
    });
    desk.sent(cx, 20).await?;
    let both = desk.names(cx, Side::Remote);
    anyhow::ensure!(both.iter().filter(|name| name.starts_with('A')).count() == 2, "“都保留”没有留下两个：{both:?}");
    let old = desk.remote_checksum(cx, "收件夹/web/A.txt").await?;
    anyhow::ensure!(old == checksum(&back.join("web/A.txt"))?, "“都保留”动了原来的文件");
    // 一次传三个，勾上“都这样处理”，只问一次。
    for name in ["b.txt", "说明 文档.txt"] {
        fill(&web.join(name), 700, 3)?;
    }
    desk.tidy(cx);
    desk.go(cx, Side::Local, local(&web)).await?;
    for (name, keys) in [("A.txt", none), ("b.txt", add), ("说明 文档.txt", add)] {
        desk.click(cx, Side::Local, name, keys)?;
    }
    desk.send(cx, Side::Local).await?;
    wait(cx, "同名询问", 10, |cx| (asked(cx) > 0).then_some(())).await?;
    desk.files.update(cx, |files, cx| {
        files.same_for_all = Some(files.questions[0].number);
        files.answer(files.questions[0].number, Answer::Overwrite, cx);
    });
    desk.sent(cx, 20).await?;
    let new = desk.remote_checksum(cx, "收件夹/web/A.txt").await?;
    anyhow::ensure!(new == checksum(&web.join("A.txt"))?, "“覆盖”没有换成新的");
    pass("files-same", "同名先问；都保留、覆盖都对；勾了“都这样处理”只问一次");

    // 5. 传到一半取消，服务器上什么都不留
    desk.tidy(cx);
    desk.go(cx, Side::Remote, inbox.clone()).await?;
    let large = room.join("large.bin");
    fs::File::create(&large)?.set_len(2048 * MB)?;
    desk.go(cx, Side::Local, local(&room)).await?;
    desk.click(cx, Side::Local, "large.bin", none)?;
    desk.send(cx, Side::Local).await?;
    moving(&desk, cx).await?;
    let start = Instant::now();
    desk.files.update(cx, |files, cx| files.remove(files.rows[0].id, cx));
    loop {
        let found = desk.ask_server(cx, &inbox).await?;
        if no_parts(&found).is_ok() {
            anyhow::ensure!(found.len() == 2, "取消以后多了东西：{found:?}");
            break;
        }
        anyhow::ensure!(start.elapsed().as_secs() < 10, "取消 10 秒了，半截文件还在");
        pause(cx, 50).await;
    }
    pass("files-cancel", format!("取消后 {} 毫秒，服务器上的半截文件就没了", start.elapsed().as_millis()));

    // 6. 传到一半断线：说清楚，不留看着完整的坏文件；重连后接着用，点重试能传完
    let large = fs::File::options().write(true).open(&large)?;
    large.set_len(160 * MB)?;
    drop(large);
    desk.go(cx, Side::Local, local(&room)).await?;
    desk.click(cx, Side::Local, "large.bin", none)?;
    desk.switch(cx, Tab::Terminal)?;
    pause(cx, 200).await;
    type_text(cx, "kill -9 $PPID")?;
    desk.files.update_in(cx, |files, window, cx| files.send(Side::Local, window, cx))?;
    moving(&desk, cx).await?;
    press(cx, "enter")?;
    wait(cx, "断线后停下来", 30, |cx| {
        desk.files.read_with(cx, |files, _| {
            matches!(files.rows[0].state, State::Failed { why: Trouble::Lost, .. }).then_some(())
        })
    })
    .await?;
    desk.switch(cx, Tab::Files)?;
    let again = connect(app, cx, host, password)?;
    connected(app, cx, again).await?;
    let (files, tab) = app.update(cx, |app, _| {
        let session = app.session(again).unwrap();
        (session.files.clone().unwrap(), session.tab)
    })?;
    anyhow::ensure!(files == desk.files && tab == Tab::Files, "重连以后没有接着用原来的文件管理");
    let desk = Desk { id: again, ..desk };
    desk.settle(cx).await?;
    let start = Instant::now();
    loop {
        let found = desk.ask_server(cx, &inbox).await?;
        anyhow::ensure!(!found.iter().any(|entry| entry.name == "large.bin"), "断线留下了一个看着完整的坏文件");
        if no_parts(&found).is_ok() {
            break;
        }
        anyhow::ensure!(start.elapsed().as_secs() < 10, "重连 10 秒了，半截文件还在");
        pause(cx, 50).await;
    }
    // 重试前文件变了（这里是变小了），传的应该是现在的样子。
    fs::File::options().write(true).open(room.join("large.bin"))?.set_len(12 * MB + 5)?;
    desk.files.update_in(cx, |files, window, cx| files.retry(files.rows[0].id, window, cx))?;
    desk.sent(cx, 200).await?;
    let sum = desk.remote_checksum(cx, "收件夹/large.bin").await?;
    anyhow::ensure!(sum == checksum(&room.join("large.bin"))?, "重试以后的文件不对");
    pass("files-drop", "断线说得清楚，没有留下坏文件；重连后半截文件自动清掉，重试传完了");

    // 7. 删除：服务器上的真删，本地的进废纸篓
    desk.go(cx, Side::Remote, inbox.clone()).await?;
    let doomed = format!("ssh-tool-selftest-{}.txt", std::process::id());
    fs::write(room.join(&doomed), "x")?;
    desk.go(cx, Side::Local, local(&room)).await?;
    for (side, name) in [(Side::Remote, "web"), (Side::Local, doomed.as_str())] {
        desk.right_click(cx, side, Some(name), "up enter").await?;
        let asking = app.update(cx, |app, _| {
            matches!(app.dialog, Some(Dialog::File(FileDialog::Delete { .. })))
        })?;
        anyhow::ensure!(asking, "删除前没有问");
        anyhow::ensure!(desk.names(cx, side).iter().any(|found| found == name), "还没确认就删了");
        app.update_in(cx, |app, window, cx| app.delete_files(window, cx))?;
        desk.settle(cx).await?;
        anyhow::ensure!(desk.trouble(cx, side).is_none(), "删完列不出来了");
        anyhow::ensure!(!desk.names(cx, side).iter().any(|found| found == name), "{name} 没删掉");
    }
    anyhow::ensure!(!room.join(&doomed).exists(), "本地的文件还在");
    // 自己放进去的自己清掉。系统不让程序动废纸篓的话，说一声。
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::home_dir() {
        let cleaned = fs::remove_file(home.join(".Trash").join(&doomed));
        println!("TRASHED {doomed} cleaned={cleaned:?}");
    }
    pass("files-delete", "先问再删；服务器上的整个文件夹没了，本地的移走了");
    Ok(())
}

/// 等第一行真的开始传。
async fn moving(desk: &Desk, cx: &mut Cx) -> anyhow::Result<()> {
    wait(cx, "开始传", 20, |cx| {
        desk.files.read_with(cx, |files, _| match &files.rows.first()?.state {
            State::Active => (files.rows[0].meter.done() > MB).then_some(Ok(())),
            State::Done(_) => Some(Err(anyhow::anyhow!("还没来得及动手就传完了"))),
            State::Failed { why, .. } => Some(Err(anyhow::anyhow!("没传成：{why:?}"))),
        })
    })
    .await?
}

/// 传 1 GB：两边校验码一致，传的时候界面不卡、终端照样能打字。
pub async fn big(app: &App_, cx: &mut Cx, id: usize) -> anyhow::Result<()> {
    let desk = Desk::open(app, cx, id).await?;
    let (from, back) = (desk.room.join("big.bin"), desk.room.join("back"));
    fs::create_dir_all(&back)?;
    let making = from.clone();
    cx.background_executor().spawn(async move { fill(&making, 1024 * MB, 5) }).await?;
    let summing = from.clone();
    let ours = cx.background_executor().spawn(async move { checksum(&summing) }).await?;
    desk.go(cx, Side::Local, local(&desk.room)).await?;
    desk.own_folder(cx).await?;

    for (side, label) in [(Side::Local, "上传"), (Side::Remote, "下载")] {
        desk.tidy(cx);
        desk.click(cx, side, "big.bin", Modifiers::default())?;
        desk.send(cx, side).await?;
        let start = Instant::now();
        moving(&desk, cx).await?;
        // 切到终端打字，看多久有回音。
        desk.switch(cx, Tab::Terminal)?;
        pause(cx, 100).await;
        let shared = desk.shared(cx)?;
        let (mut worst, mut echo) = (Duration::ZERO, Duration::ZERO);
        let mut turns = 0;
        loop {
            let going = |cx: &mut Cx| {
                desk.files.read_with(cx, |files, _| matches!(files.rows[0].state, State::Active))
            };
            if !going(cx) {
                break;
            }
            // 一半时间停在终端打字，一半时间看着进度条。
            turns += 1;
            if turns <= 8 {
                let typed = Instant::now();
                type_line(cx, &format!("echo {label}-$(({turns}+1000))"))?;
                let want = format!("{label}-{}", turns + 1000);
                let mut last = Instant::now();
                wait(cx, "传文件时终端的回音", 20, |_| {
                    worst = worst.max(last.elapsed());
                    last = Instant::now();
                    (count(&shared, &want) > 0).then_some(())
                })
                .await?;
                echo = echo.max(typed.elapsed());
            } else {
                if turns == 9 {
                    desk.switch(cx, Tab::Files)?;
                }
                let last = Instant::now();
                pause(cx, 30).await;
                worst = worst.max(last.elapsed());
            }
        }
        let took = start.elapsed();
        desk.switch(cx, Tab::Files)?;
        desk.sent(cx, 5).await?;
        let theirs = match side {
            Side::Local => desk.remote_checksum(cx, "big.bin").await?,
            Side::Remote => {
                let path = back.join("big.bin");
                cx.background_executor().spawn(async move { checksum(&path) }).await?
            }
        };
        anyhow::ensure!(ours == theirs, "{label}后校验码不一致：{ours} 和 {theirs}");
        let worst = worst.saturating_sub(Duration::from_millis(30)).as_millis();
        let line = format!(
            "{label} 1 GB 用了 {:.1} 秒（每秒 {:.0} MB），两边校验码一致；界面最长一次停顿 {worst} 毫秒，终端打一条命令最慢 {} 毫秒有回音",
            took.as_secs_f64(),
            1024. / took.as_secs_f64(),
            echo.as_millis(),
        );
        anyhow::ensure!(worst < 200, "界面卡了：{line}");
        anyhow::ensure!(echo < Duration::from_millis(1000), "传的时候终端太慢：{line}");
        anyhow::ensure!(turns > 9, "传得太快，没来得及测界面：{line}");
        pass(if side == Side::Local { "big-up" } else { "big-down" }, line);
        desk.go(cx, Side::Local, local(&back)).await?;
    }
    Ok(())
}

/// 摆好和草稿一样的文件，停在要拍的画面。
pub async fn pose(app: &App_, cx: &mut Cx, id: usize, hold: &str) -> anyhow::Result<()> {
    let site = store::data_dir().join("files/site");
    for folder in ["assets", "docs"] {
        fs::create_dir_all(site.join(folder))?;
    }
    let ago = |hours: u64| std::time::SystemTime::now() - Duration::from_secs(hours * 3600);
    for (index, (name, bytes)) in [
        ("release.zip", 48 * MB + 629_146),
        ("index.html", 8_397),
        ("app.conf", 2_150),
        ("logo.png", 36_864),
        ("backup.sh", 1_229),
        ("README.md", 3_482),
    ]
    .into_iter()
    .enumerate()
    {
        let path = site.join(name);
        fill(&path, bytes, bytes)?;
        fs::File::options().write(true).open(path)?.set_modified(ago(index as u64 * 31))?;
    }
    let view = app.update(cx, |app, _| app.session(id).unwrap().view.clone())?;
    let shared = view.read_with(cx, |view, _| view.shared().clone());
    wait(cx, "提示符", 10, |_| (count(&shared, "$") > 0).then_some(())).await?;
    type_line(
        cx,
        "mkdir -p site/assets site/logs-2026-11 site/releases locked && cd site && \
         head -c 2048 /dev/urandom > app.conf && head -c 1638 /dev/urandom > deploy.sh && \
         head -c 8192 /dev/urandom > index.html && truncate -s 96M old-site.tar.gz && \
         truncate -s 312M site-backup.tar.gz && touch -d '2026-12-10 09:12' app.conf && \
         touch -d '2026-11-28 03:00' old-site.tar.gz && chmod 500 ../locked && echo ready-$((1+1))",
    )?;
    wait(cx, "服务器上的文件摆好", 10, |_| (count(&shared, "ready-2") > 0).then_some(())).await?;
    let desk = Desk::open(app, cx, id).await?;
    desk.go(cx, Side::Local, local(&site)).await?;
    let (none, add) = (Modifiers::default(), cx.update(|_, cx| Modifiers::secondary_key(cx))?);
    let far = desk.at(cx, Side::Remote);
    match hold {
        "files" => {
            // 一行传完的、一行没权限的，再来两个大的正在传、一个排队。
            desk.own_folder(cx).await?;
            desk.click(cx, Side::Local, "backup.sh", none)?;
            desk.send(cx, Side::Local).await?;
            desk.sent(cx, 10).await?;
            desk.go(cx, Side::Remote, far.join("locked")).await?;
            desk.click(cx, Side::Local, "README.md", none)?;
            desk.send(cx, Side::Local).await?;
            wait(cx, "没权限", 10, |cx| {
                desk.files.read_with(cx, |files, _| {
                    matches!(files.rows[1].state, State::Failed { .. }).then_some(())
                })
            })
            .await?;
            desk.go(cx, Side::Remote, far.join("site")).await?;
            desk.click(cx, Side::Remote, "site-backup.tar.gz", none)?;
            desk.send(cx, Side::Remote).await?;
            // 一个一个点，先点的先传。
            for name in ["release.zip", "logo.png"] {
                desk.click(cx, Side::Local, name, none)?;
                desk.send(cx, Side::Local).await?;
            }
        }
        "files-menu" => {
            desk.go(cx, Side::Remote, far.join("site")).await?;
            let at = desk.spot(cx, Side::Remote, "old-site.tar.gz")?;
            mouse(cx, at, MouseButton::Right, 1, none)?;
        }
        "files-delete" => {
            desk.go(cx, Side::Remote, far.join("site")).await?;
            for (name, keys) in [("logs-2026-11", none), ("releases", add), ("old-site.tar.gz", add)] {
                desk.click(cx, Side::Remote, name, keys)?;
            }
            // 人的手没这么快：先让界面把刚才点的画出来，再按右键。
            pause(cx, 300).await;
            let at = desk.spot(cx, Side::Remote, "releases")?;
            mouse(cx, at, MouseButton::Right, 1, none)?;
            pause(cx, 300).await;
            press(cx, "up enter")?;
        }
        "files-same" => {
            desk.go(cx, Side::Remote, far.join("site")).await?;
            desk.click(cx, Side::Local, "app.conf", none)?;
            desk.send(cx, Side::Local).await?;
        }
        "files-name" => {
            desk.go(cx, Side::Remote, far.join("site")).await?;
            desk.right_click(cx, Side::Remote, Some("deploy.sh"), "down down down enter").await?;
        }
        "files-empty" => {
            desk.go(cx, Side::Remote, far.join("site").join("releases")).await?;
            desk.go(cx, Side::Local, local(site.join("没有这里"))).await?;
        }
        _ => {}
    }
    pause(cx, 500).await;
    Ok(())
}
