//! 新建和编辑连接：填表、检查、保存、测试连接；还有新建分组和给分组改名。

use super::{
    connect::{explain, login, resolve_proxy_target, target},
    proxy::ProxyModal,
    *,
};
use crate::{
    secret::Slot,
    store::{Auth, Protocol},
};
use gpui::{PathPromptOptions, ScrollHandle};
use gpui_component::{IndexPath, select::{SelectEvent, SelectState}};
use std::time::Instant;

pub(super) type Choice = Entity<SelectState<Vec<SharedString>>>;

pub(super) struct Form {
    /// 正在改的那台；新建时是空。
    old: Option<Host>,
    pub protocol: Protocol,
    pub name: Entity<InputState>,
    pub addr: Entity<InputState>,
    pub port: Entity<InputState>,
    pub group: Choice,
    pub user: Entity<InputState>,
    pub auth: Choice,
    pub proxy: Choice,
    pub proxy_ids: Vec<Option<u64>>,
    pub proxy_sub: Subscription,
    pub proxy_modal: Option<ProxyModal>,
    pub password: Entity<InputState>,
    pub key_file: Entity<InputState>,
    pub passphrase: Entity<InputState>,
    pub remember: bool,
    pub advanced: bool,
    pub scroll: ScrollHandle,
    pub test: Option<Test>,
    pub error: Option<SharedString>,
    _events: Vec<Subscription>,
}

impl Form {
    pub fn uses_key(&self, cx: &App) -> bool {
        self.auth.read(cx).selected_index(cx).is_some_and(|at| at.row == 1)
    }

    pub fn selected_proxy_id(&self, cx: &App) -> Option<u64> {
        let row = self.proxy.read(cx).selected_index(cx)?.row;
        self.proxy_ids.get(row).copied().flatten()
    }

    pub fn editing(&self) -> bool {
        self.old.is_some()
    }
}

/// 正在进行或刚做完的“测试连接”。弹窗一关就跟着停。
pub(super) struct Test {
    pub state: TestState,
    pub pending_key: Option<PendingKey>,
    pub server: String,
    /// 从什么时候开始算耗时。用户核对指纹花的时间不算。
    since: Instant,
    _events: Task<()>,
}

pub(super) enum TestState {
    Running,
    Passed(Duration),
    Failed(SharedString),
}

pub(super) struct AskGroup {
    /// 正在改名的分组；新建时是空。
    pub old: Option<String>,
    pub name: Entity<InputState>,
    pub error: Option<SharedString>,
    _enter: Subscription,
}

impl AppView {
    pub(super) fn choice(
        items: Vec<SharedString>,
        selected: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Choice {
        cx.new(|cx| SelectState::new(items, Some(IndexPath::new(selected)), window, cx))
    }

    /// 不给主机就是新建。
    pub(super) fn open_form(
        &mut self,
        old: Option<Host>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let groups: Vec<SharedString> =
            self.hosts.groups().into_iter().map(|(name, _)| name.into()).collect();
        // 新建时，正在看哪个分组就默认放进哪个分组。
        let group = match (&old, &self.filter) {
            (Some(host), _) => host.group.clone(),
            (None, Filter::Group(name)) => name.clone(),
            _ => DEFAULT_GROUP.into(),
        };
        let group = groups.iter().position(|name| *name == group).unwrap_or(0);
        let get = |read: fn(&Host) -> String| old.as_ref().map(read).unwrap_or_default();
        let key = get(|host| match &host.auth {
            Auth::Key(path) => path.clone(),
            Auth::Password => String::new(),
        });
        let port = old.as_ref().map_or(22, |host| host.port).to_string();
        let protocol = old.as_ref().map_or(Protocol::Ssh, |host| host.protocol);
        let (proxy_labels, proxy_ids) = self.proxy_options();
        let proxy_selected = old
            .as_ref()
            .and_then(|host| host.proxy_id)
            .and_then(|pid| proxy_ids.iter().position(|id| *id == Some(pid)))
            .unwrap_or(0);
        let proxy = Self::choice(proxy_labels, proxy_selected, window, cx);
        let proxy_sub = cx.subscribe(&proxy, |this, _, _: &SelectEvent<_>, cx| this.drop_test(cx));
        let has_proxy = proxy_selected > 0;
        let form = Form {
            protocol,
            name: Self::input("给它起个名字", &get(|h| h.name.clone()), false, window, cx),
            addr: Self::input("IP 或域名，比如 example.com", &get(|h| h.addr.clone()), false, window, cx),
            port: Self::input("22", &port, false, window, cx),
            group: Self::choice(groups, group, window, cx),
            user: Self::input("登录用的用户名", &get(|h| h.user.clone()), false, window, cx),
            auth: Self::choice(
                vec!["密码".into(), "密钥文件".into()],
                !key.is_empty() as usize,
                window,
                cx,
            ),
            proxy,
            proxy_ids,
            proxy_sub,
            proxy_modal: None,
            password: Self::input("登录密码", "", true, window, cx),
            passphrase: Self::input("没设口令就空着", "", true, window, cx),
            remember: old.as_ref().is_none_or(|host| host.remember),
            advanced: !key.is_empty() || has_proxy,
            scroll: ScrollHandle::new(),
            key_file: Self::input("私钥文件的位置", &key, false, window, cx),
            test: None,
            error: None,
            old,
            _events: Vec::new(),
        };
        let inputs = [
            &form.name, &form.addr, &form.port, &form.user, &form.password, &form.key_file,
            &form.passphrase,
        ];
        let mut _events: Vec<_> = inputs
            .into_iter()
            .map(|input| {
                cx.subscribe_in(input, window, |this, _, event: &InputEvent, window, cx| {
                    match event {
                        InputEvent::PressEnter { .. } => this.submit_form(true, window, cx),
                        // 改过以后，刚才的测试结果就不算数了。
                        InputEvent::Change => this.drop_test(cx),
                        _ => {}
                    }
                })
            })
            .collect();
        _events.push(cx.subscribe(&form.auth, |this, _, _: &SelectEvent<_>, cx| this.drop_test(cx)));
        self.unlocking = None;
        form.name.update(cx, |input, cx| input.focus(window, cx));
        self.dialog = Some(Dialog::Form(Form { _events, ..form }));
        cx.notify();
    }

    pub(super) fn drop_test(&mut self, cx: &mut Context<Self>) {
        if let Some(Dialog::Form(form)) = &mut self.dialog {
            form.test = None;
            cx.notify();
        }
    }

    pub(super) fn edit_form(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut Form)) {
        if let Some(Dialog::Form(form)) = &mut self.dialog {
            edit(form);
            cx.notify();
        }
    }

    /// 读出填好的主机和密码（或口令）。没填对就说哪里不对。
    fn read_form(&self, form: &Form, cx: &App) -> Result<(Host, String), &'static str> {
        let read = |input: &Entity<InputState>| input.read(cx).value().trim().to_string();
        let or = |text: String, other: &str| if text.is_empty() { other.to_string() } else { text };
        let addr = crate::store::normalize_addr(&read(&form.addr));
        if addr.is_empty() || addr.chars().any(|c| c.is_whitespace() || c.is_control()) {
            return Err("服务器地址没填对");
        }
        let port = read(&form.port).parse::<u16>().ok().filter(|port| *port > 0);
        let port = port.ok_or("端口要填 1 到 65535 的数字")?;
        let user = read(&form.user);
        if user.is_empty() {
            return Err("用户名没填");
        }
        let (auth, secret) = if form.uses_key(cx) {
            let path = read(&form.key_file);
            if path.is_empty() {
                return Err("密钥文件没选");
            }
            (Auth::Key(path), &form.passphrase)
        } else {
            (Auth::Password, &form.password)
        };
        let group = form.group.read(cx).selected_value().map(|name| name.to_string());
        let host = Host {
            id: form.old.as_ref().map_or(0, |old| old.id),
            name: or(read(&form.name), &addr),
            addr,
            port,
            user,
            group: group.unwrap_or_else(|| DEFAULT_GROUP.into()),
            protocol: form.protocol,
            proxy_id: form.selected_proxy_id(cx),
            auth,
            remember: form.remember,
            last: form.old.as_ref().and_then(|old| old.last),
        };
        Ok((host, secret.read(cx).value().to_string()))
    }

    pub(super) fn submit_form(&mut self, connect: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Form(form)) = &self.dialog else {
            return;
        };
        if form.proxy_modal.is_some() {
            return;
        }
        let old = form.old.clone();
        let read = self.read_form(form, cx).map_err(String::from);
        let saved = read.and_then(|(host, secret)| {
            let same_slot = old.as_ref().is_some_and(|old| {
                old.remember && host.remember && Slot::of(old) == Slot::of(&host)
            });
            if connect && secret.is_empty() && host.auth == Auth::Password && !same_slot {
                return Err("密码没填".into());
            }
            if let Some(why) = &self.broken {
                return Err(format!("现在不能保存：{why}"));
            }
            let host = self.hosts.put(host).map_err(|err| format!("没存下来：{err}"))?;
            Ok((host, secret))
        });
        let (host, secret) = match saved {
            Ok(saved) => saved,
            Err(problem) => return self.edit_form(cx, |form| form.error = Some(problem.into())),
        };
        self.dialog = None;
        let endpoint_changed = old.as_ref().is_some_and(|old| {
            old.protocol != host.protocol
                || old.addr != host.addr
                || old.port != host.port
                || old.user != host.user
                || old.proxy_id != host.proxy_id
        });
        if host.protocol == Protocol::Sftp || endpoint_changed {
            self.stop_forwards_for_host(host.id, cx);
        }
        // 改了地址、用户名或者不再记住：旧的那份密码没用了。
        if let Some(old) = old.filter(|old| old.remember)
            && (!host.remember || Slot::of(&old) != Slot::of(&host))
        {
            self.forget(Slot::of(&old), window, cx);
        }
        match (connect, secret.is_empty()) {
            (true, true) => self.start(host, window, cx),
            (true, false) => {
                let keep = host.remember.then(|| secret.clone());
                let login = login(&host, secret);
                self.connect(host, login, keep, window, cx);
            }
            (false, empty) => {
                if host.remember && !empty {
                    self.keep(Slot::of(&host), secret, window, cx);
                }
                self.show(self.active, window, cx);
            }
        }
        cx.notify();
    }

    pub(super) fn choose_key_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let chosen = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(paths))) = chosen.await else {
                return;
            };
            let Some(path) = paths.first().map(|path| path.display().to_string()) else {
                return;
            };
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(Dialog::Form(form)) = &this.dialog {
                    let input = form.key_file.clone();
                    input.update(cx, |input, cx| input.set_value(path, window, cx));
                    this.drop_test(cx);
                }
            });
        })
        .detach();
    }

    /// 用表里现在填的内容试一次，不保存。编辑时密码空着，就用钥匙串里那份。
    pub(super) fn run_test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Form(form)) = &self.dialog else {
            return;
        };
        if form.proxy_modal.is_some() {
            return;
        }
        let (host, secret) = match self.read_form(form, cx) {
            Ok(read) => read,
            Err(why) => return self.edit_form(cx, |form| form.error = Some(why.into())),
        };
        let slot = form
            .old
            .as_ref()
            .filter(|old| secret.is_empty() && old.remember)
            .map(Slot::of)
            .filter(|slot| *slot == Slot::of(&host));
        if secret.is_empty() && slot.is_none() && host.auth == Auth::Password {
            return self.edit_form(cx, |form| form.error = Some("密码没填".into()));
        }
        let proxy_cfg = host.proxy_id.and_then(|pid| self.hosts.proxy(pid).cloned());
        let reading = cx.background_executor().spawn(async move {
            let secret = slot.and_then(|slot| slot.read().ok().flatten()).unwrap_or(secret);
            let proxy = resolve_proxy_target(proxy_cfg);
            (secret, proxy)
        });
        let known = self.known.clone();
        let server = format!("{}:{}", host.addr, host.port);
        let _events = cx.spawn_in(window, async move |this, cx| {
            let (secret, proxy) = reading.await;
            let proxy = match proxy {
                Ok(proxy) => proxy,
                Err(why) => {
                    let (title, detail) = explain(&why);
                    let _ = this.update(cx, |this, cx| {
                        this.edit_form(cx, |form| {
                            if let Some(test) = &mut form.test {
                                test.pending_key = None;
                                test.state = TestState::Failed(format!("{title}：{detail}").into());
                                form.scroll.scroll_to_bottom();
                            }
                        })
                    });
                    return;
                }
            };
            let login = login(&host, secret);
            // 读钥匙串时系统可能弹窗，等用户点“允许”的时间不算。
            let _ = this.update(cx, |this, cx| {
                this.edit_form(cx, |form| {
                    form.test.iter_mut().for_each(|test| test.since = Instant::now())
                })
            });
            let (events, mut events_rx) = ui_mpsc::unbounded();
            ssh::test(host.protocol, target(&host, proxy), login, known, events);
            while let Some(event) = events_rx.next().await {
                let alive = this.update(cx, |this, cx| {
                    this.edit_form(cx, |form| {
                        let Some(test) = &mut form.test else { return };
                        match event {
                            Event::ConfirmKey(pending) => test.pending_key = Some(pending),
                            Event::Connected(_) => test.state = TestState::Passed(test.since.elapsed()),
                            Event::Failed(why) => {
                                let (title, detail) = explain(&why);
                                test.pending_key = None;
                                test.state = TestState::Failed(format!("{title}：{detail}").into());
                                // 原因可能有好几行，滚下去才看得全。
                                form.scroll.scroll_to_bottom();
                            }
                            Event::Closed | Event::Wakeup | Event::LocalStarted(_) => {}
                        }
                    })
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        self.edit_form(cx, |form| {
            form.error = None;
            form.test = Some(Test {
                state: TestState::Running,
                pending_key: None,
                server,
                since: Instant::now(),
                _events,
            });
        });
    }

    pub(super) fn answer_test_key(&mut self, trust: bool, cx: &mut Context<Self>) {
        self.edit_form(cx, |form| {
            if let Some(test) = &mut form.test
                && let Some(pending) = test.pending_key.take()
            {
                test.since = Instant::now();
                let _ = pending.reply.send(trust);
            }
        });
    }

    /// 不给旧名字就是新建分组。
    pub(super) fn ask_group(
        &mut self,
        old: Option<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let name = Self::input("分组名称", old.as_deref().unwrap_or(""), false, window, cx);
        name.update(cx, |input, cx| {
            input.focus(window, cx);
            input.select_all(window, cx);
        });
        let _enter = cx.subscribe_in(&name, window, |this, _, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. }) {
                this.submit_group(window, cx);
            }
        });
        self.dialog = Some(Dialog::Group(AskGroup { old, name, error: None, _enter }));
        cx.notify();
    }

    pub(super) fn submit_group(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(Dialog::Group(ask)) = &mut self.dialog else {
            return;
        };
        let name = ask.name.read(cx).value().trim().to_string();
        let old = ask.old.clone();
        let problem = if name.is_empty() {
            Some("名称没填".to_string())
        } else if old.as_ref() == Some(&name) {
            None
        } else if let Some(why) = &self.broken {
            Some(format!("现在不能保存：{why}"))
        } else {
            let done = match &old {
                Some(old) => self.hosts.rename_group(old, &name),
                None => self.hosts.add_group(&name),
            };
            match done {
                Ok(true) => None,
                Ok(false) => Some("已经有同名的分组".to_string()),
                Err(err) => Some(format!("没存下来：{err}")),
            }
        };
        match problem {
            Some(problem) => ask.error = Some(problem.into()),
            None => {
                match old {
                    // 改名：正在看的、展开着的都跟着换成新名字。
                    Some(old) => {
                        if self.unfolded.remove(&old) {
                            self.unfolded.insert(name.clone());
                        }
                        if self.filter == Filter::Group(old) {
                            self.filter = Filter::Group(name);
                        }
                    }
                    None => self.filter = Filter::Group(name),
                }
                self.close_dialog(window, cx);
            }
        }
        cx.notify();
    }
}
