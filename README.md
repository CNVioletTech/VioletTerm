# 紫薇终端（VioletTerm）

> **中文 | [English](README_EN.md)**

基于 **Rust + GPUI** 打造的跨平台开源桌面终端与服务器管理工具，支持 **macOS（Apple Silicon / Intel）**、**Windows** 与 **Linux（Wayland / X11）**。原生 GPU 渲染、启动迅速、空闲内存约 **70–85 MB**，开箱支持 **SSH / SFTP / Telnet / 串口 / RDP** 五种协议、终端内联 **Zmodem（`rz`/`sz`）与 `trzsz`**、多标签群发与同步键盘、实时主机监控、内置端口转发、AI 运维助手以及可选自建端到端加密云同步。

[![CI](https://github.com/CNVioletTech/VioletTerm/actions/workflows/ci.yml/badge.svg)](https://github.com/CNVioletTech/VioletTerm/actions/workflows/ci.yml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue.svg)](LICENSE)
![Version](https://img.shields.io/badge/Version-1.5.0-2563eb.svg)
![Rust](https://img.shields.io/badge/Rust-Edition%202024-orange.svg)
![Platform](https://img.shields.io/badge/Platform-macOS%20%7C%20Windows%20%7C%20Linux-informational.svg)

---

## 界面预览

| 首页与多协议管理（macOS） | 深海蓝终端与 AI 运维助手 |
| :---: | :---: |
| ![首页与五协议管理](docs/screenshots/home.png) | ![深海蓝终端与 AI 助手](docs/screenshots/terminal-ai-dark.png) |

| 个人中心与端到端加密云同步 | 云端 AI 额度与模型设置（Windows） |
| :---: | :---: |
| ![个人中心与云同步](docs/screenshots/account-sync.png) | ![Windows 云端 AI 额度](docs/screenshots/windows.png) |

| 免 Agent 服务器实时监控（CPU / 内存 / 网络 / 磁盘） | 多标签群发命令与实时同步键盘 |
| :---: | :---: |
| ![服务器实时监控](docs/screenshots/monitor.png) | ![多标签群发命令与同步键盘](docs/screenshots/multi-exec.png) |

---

## 核心功能

### 多协议连接与主机管理
- **五种远程协议 + 本机终端**：支持 **SSH**（密码、Ed25519 / ECDSA / RSA 私钥、带口令密钥、本机 **SSH Agent** 以及多轮 **2FA / `keyboard-interactive`** 交互弹窗与可选钥匙串 **TOTP** 自动填码）、**SFTP 独立连接**、**Telnet**（RFC 854 / 1073 / 1091 / 1143）、**串口 / Console**（macOS/Linux `termios` 与 Windows Overlapped COM，可配波特率、数据位、校验位、停止位与流控）、**RDP 远程桌面**（X.224 探活并联动 Microsoft Windows App / `mstsc.exe` / Remmina & FreeRDP）以及 **本机终端**（macOS/Linux PTY / Windows ConPTY）。
- **可视化跳板机与连接管理**：支持 SSH / SFTP 可视化多级 **`ProxyJump` 跳板机链**（自动防环、限 8 跳、每跳独立核对服务器指纹，终端/SFTP/监控/转发共用）、默认关闭且隔离中间跳板的 **`ForwardAgent`**、闪断保留滚屏历史并支持 **`Enter` 或指数退避原地重连**（可配 Keepalive 心跳间隔）。主机分组、原地改名/删除分组、关键词搜索、最近连接、连接前测试连通性；支持从 **OpenSSH（安全 `Include` 与 `ProxyJump` 展开） / FinalShell / Xshell（`.xsh`） / MobaXterm（`.mxtsessions`） / 标准 CSV** 一键导入并自动去重，导入密码仅写入系统钥匙串；同时支持本地端到端加密备份与恢复（`.vtbak`）。从旧版 `ssh-tool` 升级时启动自动无损迁移数据目录与钥匙串条目（保留原目录不删）。
- **代理支持**：内置 **SOCKS5** 与 **HTTP CONNECT** 代理隧道，可直接用于 SSH、SFTP 与 Telnet 连接。

### 高速终端、SFTP 文件管理与系统监控
- **GPU 加速终端**：基于 `alacritty_terminal` 与 GPUI 渲染，支持中文输入法候选框跟随光标、大流量输出流畅不卡顿、终端历史查找、字号实时缩放、选中即复制、终端右键菜单（复制/粘贴/全选/查找/清屏）、只写 **OSC 52** 远端剪贴板（1 MB 上限，可开关）及 `⌘`/`Ctrl`+点击打开 `http://`/`https://` 网址。
- **自由分屏窗格与标签页增强**：单标签内支持左右 / 上下二叉自由分屏（上限 **4 个窗格**），分隔线支持拖拽调整比例（`15%–85%`，双击复位）、方向键切换焦点；同机 SSH 默认复用同一连接通道（`Arc<Link>`）秒开免重登（遇 `MaxSessions 1` 自动回退独立连接），也支持从分屏菜单或左栏主机树把其他主机/本地终端分到同一标签并联动多执行对比。顶部标签支持拖拽排序、右键菜单（克隆、分屏、6 色标记、锁定防误关、关闭其他/右侧自动跳过已锁）。
- **行内历史补全（Ghost Text）、正则日志高亮与会话日志**：客户端本地 `0600` `history.json`（不进云同步）仅学习已回显安全命令行，内置双重无回显/敏感词防漏护栏；行尾浅灰提示按 `→`/`End` 整条采纳、`Alt+→` 逐词采纳（保留 `Tab` 原样交给远端 Shell，绝不自动回车）。内置线性时间有界 DFA（`256 KiB`）可视区日志正则高亮（工具栏一键开关，全屏程序自动暂停）与默认关闭的去 ANSI 带时间戳会话日志录制（`0700`/`0600` 异步落盘，`50 MiB` 自动轮转）。
- **分组快捷命令与 `{{变量=默认值}}` 模板**：自定义常用运维命令并支持按分组筛选；含 `{{变量=默认值}}` 占位符的命令点击弹出参数填写与实时预览框（保留 Docker `{{.ID}}` 字面量），**仅填入终端命令行，绝不自动运行**；检测到 `vim`/`top` 等全屏程序运行中自动拦截防误触。
- **多标签多执行（群发命令栏 + 实时同步键盘）**：按 `⌘⇧B`（macOS）/ `Ctrl+Shift+B`（Windows / Linux）展开底部群发命令栏，覆盖 SSH、本机终端、Telnet 与串口标签页，支持「填入」与「同时执行」、`↑`/`↓` 历史记录、按分组快选、分屏全选及可选实时同步键盘；展开默认仅勾选当前已连接标签页、状态仅存内存不落盘，自动跳过已断开及 `vim`/`top` 等全屏程序标签页并过滤危险控制字符。
- **双栏 SFTP 文件管理、在线直改与拖拽**：本地/远端分栏浏览、权限列与 `chmod` 弹窗、符号链接 `readlink` 识别与失效提示、新建空文件、复制完整路径、隐藏文件开关、本地/远端常用目录书签及 **OSC 7 跟随终端目录**；内置 **2 MiB 轻量编辑器**，支持唤起外部编辑器（`0700`/`0600` 临时文件 + 远端冲突保护自动回传），并支持系统文件管理器拖入与双栏互相拖拽传输；关闭标签或退出软件时若有传输未完成会二次确认，取消传输自动清理远端 `.part` 半截文件。
- **终端内联 `rz`/`sz`（Zmodem）与 `trzsz`**：纯 Rust 实现 Zmodem 与 `trzsz`（`trz`/`tsz`）流式传输，覆盖 SSH、Telnet、本机终端与串口会话；支持 `0600` `.part` 防覆盖落盘、拖拽文件到终端快速上传/插入路径/下载目录配置与实时进度卡片。
- **免 Agent 实时与按需深度监控**：概览页复用单条长连接每 3 秒采集 CPU、内存与 **Swap**、**SSH RTT** 延迟、多网卡下拉切换（保留 5 分钟曲线）及 `/proc/diskstats` 整盘/单盘实时读写速率。顶栏提供 **`概览 | 进程与端口 | Docker 容器 | NVIDIA GPU`** 四段切换——深层子页签仅在可见且选中时按需采集，切走、断开或探测不到即刻停表：支持 GNU/BusyBox `ps` 与 `ss`/`netstat` 端口反查及 `SIGTERM`/`SIGKILL` 确认弹窗（严防误杀 `PID <= 1` 或越界 PID）、Docker 容器卡片/语义彩色日志/启停重启与一键打开隔离 `docker exec` 分屏终端（该 exec 通道不向容器转发 SSH Agent；独立建连亦在连接层禁用），以及 `nvidia-smi` 多卡温度、功耗、核心利用率、显存与计算进程监控。

### 内置端口转发
- 支持 **本地转发（`-L`）**、**远程转发（`-R`）** 与 **动态 SOCKS5 代理（`-D`）**。
- 支持无终端后台自动建立 SSH 隧道、实时查看活跃连接数、一键复制等效 `ssh` 命令，退出软件前自动提示并安全关闭活跃转发。

### AI 运维助手（三种模式自由切换）
- **本地指南（默认，完全离线）**：内置 10 类常见 Linux 排障命令（磁盘、CPU/内存、端口、日志、Docker、SSH 权限等），不联网、无需 API Key。
- **自定义模型**：支持 DeepSeek、OpenAI、通义千问、本机 Ollama 等任意 OpenAI 兼容流式（SSE）接口，API Key 仅存入系统钥匙串（Keychain / Windows 凭据管理器），绝不落盘。
- **云端 AI 额度**：登录自建服务端后免填 API Key 直接使用，按次原子扣减额度、上游报错自动退还，并在抽屉、首页和个人中心实时同步剩余次数与 Token 消耗。
- **安全边界**：所有 AI 建议命令均只提供「复制」与「填入终端」，绝不自动回车；「附带主机概况」严格默认关闭，开启后也仅发送系统类型与你主动选中的终端片段。

### 个人中心与端到端加密云同步（可选自建）
- **完全可选**：不登录、断网时，全部本地终端与运维功能 100% 正常可用。
- **端到端零知识加密**：配置同步前先在本机用用户自定义的「同步主口令」经 **Argon2id + AES-256-GCM** 加密，服务端只保存密文，看不到明文也无法找回主口令。
- **跨设备冲突处理**：支持三向智能合并、以本机为准或以云端为准；覆盖本机数据前自动在本地 `sync-backups/` 生成备份。默认仅同步主机/分组/快捷命令/代理/转发与偏好设置，密码库同步默认关闭、可按需开启。

### 外观、多语言、指纹管理与检查更新
- 内置 **云雾白、暖砂杏、深海蓝、薄荷夜** 四套主题，支持跟随系统深浅色自动切换与顶栏快捷切换。
- 原生支持 **简体中文** 与 **English** 双语界面，默认跟随系统语言，可在「偏好设置」顶部免重启实时预览与切换；离线 AI 指南、自建服务端提示与 Windows 安装向导均同步双语。
- **可视化指纹管理与安全检查更新**：偏好设置内置 `known_hosts` 指纹列表（搜索与一键移除旧指纹），并提供禁重定向、限流 64 KiB、严格 URL 白名单校验的 GitHub Releases 版本检查。

---

## 安全设计要点

- **凭据隔离**：主机密码、私钥口令、TOTP 密钥、代理密码、AI API Key 与同步令牌统一存于系统钥匙串（macOS Keychain / Windows Credential Manager / Linux Secret Service `oo7`），明文绝不写入 JSON 配置文件。
- **防中间人攻击**：首次连接强制核对服务器公钥指纹并写入独立 `known_hosts`（多级跳板机逐跳独立核对）；指纹变化时直接拦截连接，绝不发送密码。
- **网络防重定向**：AI 接口、云同步与检查更新 HTTP 客户端默认禁用自动重定向（`Policy::none()`），并严格限制响应体大小、链接白名单与超时时间。
- **内存清零**：端到端加密派生密钥、同步令牌与同步密钥载荷均使用 `zeroize` 在锁定或退出时自动覆写内存。

---

## 下载安装

前往 **[GitHub Releases](https://github.com/CNVioletTech/VioletTerm/releases/latest)** 下载对应平台安装包：

- **macOS（Apple Silicon / Intel，macOS 14+）**：分别提供 `VioletTerm-*-arm64.dmg` 与 `VioletTerm-*-x64.dmg`，打开后拖入「应用程序」。个人开源构建暂未含 Apple 公证，如首次打开提示无法验证，可在「系统设置 → 隐私与安全性」点「仍要打开」，或在终端执行：
  ```bash
  xattr -cr "/Applications/VioletTerm.app"
  ```
- **Windows（x64）**：提供免管理员安装版（`-setup.exe`）与解压即用便携版（`-portable.zip`）。如遇 SmartScreen 提示，点击「更多信息 → 仍要运行」即可，或拉取源码自行编译。
- **Linux（Wayland / X11）**：提供 `.deb` 安装包与 `.tar.gz` 便携归档（CI 发布 `x86_64` 包，也可按下方脚本在 `arm64` / `x86_64` 本机打包）。推荐使用 `gnome-keyring` / `kwallet` 提供 Secret Service 钥匙串，串口访问需将当前用户加入 `dialout`（或 `uucp`）组后重新登录。

---

## 从源码编译与打包

### 环境要求
- **Rust**：最新 stable 工具链（Edition 2024）
- **macOS**：macOS 14+（Apple Silicon / Intel）
- **Linux**：Ubuntu 24.04+ / Debian 12+（Wayland / X11，需 `libxkbcommon`、`libxcb`、`libwayland`、`libvulkan1`）
- **Windows**：Windows 10 / 11（x86_64），GNU 工具链（`x86_64-pc-windows-gnu`）+ MinGW-w64 `windres`；如需制作安装包另需 [NSIS 3](https://nsis.sourceforge.io/)

> 说明：仓库根目录的 `.cargo/config.toml` 默认将构建目录指向 `../../../Library/Caches/ssh-tool-target`（避免在 macOS 同步目录中产生数 GB 编译产物）。在其他路径或系统编译时，可通过环境变量 `CARGO_TARGET_DIR=target` 覆盖，或直接按需调整 `.cargo/config.toml`。

### macOS 编译与打包 `.dmg`

```bash
# 1. 运行单元测试
cargo test

# 2. 编译发布版并打包为 VioletTerm.app
cargo build --release
./scripts/bundle-mac.sh release

# 3. 打包正式版 .dmg（自动校验不含测试代码并验证签名）
./scripts/package-mac.sh
```

生成的 `.dmg` 默认位于 `${CARGO_TARGET_DIR:-~/Library/Caches/ssh-tool-target}/dist/VioletTerm-1.5.0-{arm64,x64}.dmg`（交叉打包 Intel 版可执行 `TARGET=x86_64-apple-darwin ./scripts/package-mac.sh`）。

### Linux 编译与打包（`.deb` + `.tar.gz`）

```bash
# Ubuntu / Debian 开发依赖
sudo apt-get install -y pkg-config binutils libxkbcommon-dev libxkbcommon-x11-dev \
  libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libwayland-dev libfontconfig1-dev libvulkan-dev openssh-sftp-server dpkg-dev

# 运行单元测试并打包 .deb 与 .tar.gz（Linux 下建议显式指定 CARGO_TARGET_DIR=target）
CARGO_TARGET_DIR=target cargo test --locked
CARGO_TARGET_DIR=target ./scripts/package-linux.sh
```

### Windows 编译与打包

Windows 使用预编译 HLSL 着色器 + GNU 工具链构建（脚本位于 [`scripts/windows/`](scripts/windows/)）：

```powershell
# 1. 首次编译前预编译 GPUI HLSL 着色器（使用系统自带 d3dcompiler_47.dll）
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\compile-shaders.ps1 `
  <path-to-gpui-shaders.hlsl> C:\ssh-tool-build\shaders

# 2. 运行单元测试
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\build.ps1 -Cargo 'test'

# 3. 编译正式版并生成 setup.exe 安装包与 portable.zip 便携包
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\package.ps1
```

---

## 自建云同步与云端 AI 服务端

仓库自带独立轻量服务端 [`server/`](server/)（单 Rust 可执行文件 + 内嵌 SQLite WAL，零外部数据库依赖，支持 Docker 部署），同时提供端到端加密云同步与可选云端 AI 额度中转：

```bash
cd server
cargo test
cargo build --release

# 启动服务端（不填 AI_UPSTREAM_URL 则仅开启云同步）
LISTEN_ADDR=127.0.0.1:8787 \
DB_PATH=./data/sync.db \
AI_UPSTREAM_URL=https://api.deepseek.com/v1 \
AI_UPSTREAM_KEY=sk-your-key \
AI_MODELS=deepseek-chat,deepseek-reasoner \
./target/release/violetterm-server

# 管理员命令行查看与调整账号云端 AI 额度
./target/release/violetterm-server quota list --db ./data/sync.db
./target/release/violetterm-server quota set ops@example.com 500 --db ./data/sync.db
```

完整环境变量、Caddy HTTPS 反代示例与容器部署请查看 **[server/README.md](server/README.md)** 与 **[server/Dockerfile](server/Dockerfile)**。

---

## 目录结构

```text
violetterm/
├── src/                # 桌面客户端源码（Rust + GPUI）
│   ├── app/            # 主界面、自由分屏与标签（tabs.rs）、多执行群发/同步键盘、导入与备份、SFTP/监控/转发/AI/个人中心交互与视图
│   ├── term_assist.rs  # Ghost Text 历史补全（0600 本机）、有界正则日志高亮、去 ANSI 会话日志落盘与 {{变量=默认值}} 模板解析
│   ├── ssh.rs          # SSH 会话、多级 ProxyJump、SSH Agent/ForwardAgent、2FA 与指纹管理
│   ├── agent.rs        # 跨平台本机 SSH Agent 连接（Unix Socket / Windows 命名管道与 Pageant）
│   ├── totp.rs         # 纯 Rust RFC 6238 TOTP 动态验证码（ring::hmac，仅存系统钥匙串）
│   ├── ssh_config.rs   # OpenSSH config 解析与安全 Include / ProxyJump 展开
│   ├── migrate.rs      # 多软件一键搬家（OpenSSH / FinalShell / Xshell / MobaXterm / CSV）
│   ├── backup.rs       # 本地端到端加密备份与恢复（.vtbak，Argon2id + AES-256-GCM）
│   ├── update.rs       # 禁重定向且带链接白名单的 GitHub Releases 安全检查更新
│   ├── files.rs        # SFTP 远端与本地文件浏览（权限/符号链接/书签/跟随终端）
│   ├── editor.rs       # 内置 2 MiB 轻量编辑器与外部编辑器 0700/0600 自动回传
│   ├── transfer.rs     # 批量与目录传输引擎
│   ├── zmodem.rs       # 纯 Rust Zmodem（rz/sz）协议状态机
│   ├── trzsz.rs        # 纯 Rust trzsz（trz/tsz）协议实现
│   ├── term_transfer.rs # 终端流分流器与防覆盖 .part 落盘
│   ├── trash.rs        # 跨平台回收站（macOS / Windows / FreeDesktop Trash v1.0）
│   ├── monitor.rs      # 免 Agent Linux 监控采集与解析
│   ├── forward.rs      # 内置 -L / -R / -D 端口转发与 SOCKS5
│   ├── proxy.rs        # SOCKS5 / HTTP CONNECT 代理隧道
│   ├── pty.rs          # 本机终端（macOS / Linux PTY / Windows ConPTY）
│   ├── telnet.rs       # Telnet 协议状态机
│   ├── serial.rs       # 跨平台串口 / Console I/O
│   ├── rdp.rs          # RDP X.224 探活与原生客户端启动
│   ├── ai.rs           # 本地排障指南、OpenAI SSE 客户端与云端额度流式解析
│   ├── sync_crypto.rs  # Argon2id + AES-256-GCM 端到端加密与三向智能合并
│   ├── sync.rs         # 云同步与云端 AI 额度 HTTP 客户端
│   ├── secret.rs       # 跨平台系统钥匙串封装（Keychain / CredMgr / Linux oo7）
│   ├── i18n.rs         # 系统语言检测与简体中文 / English 实时热切换
│   └── store.rs        # 主机、分组、快捷命令、设置持久化、清洗与旧目录无损迁移
├── server/             # 独立自建同步与云端 AI 中转服务端（Rust + SQLite）
├── assets/             # 应用图标（.icns / .ico）、Linux 桌面入口/图标与 Windows 资源文件
├── scripts/            # macOS、Linux 与 Windows 编译、打包和自动验收脚本
└── docs/screenshots/   # README 界面预览图
```

---

## 社区与致谢

感谢 **[LINUX DO](https://linux.do)** 开源技术社区及各位佬友的关注、测试与建议。欢迎前往社区交流或在本仓库提交 Issue / PR。

---

## 开源协议

本项目采用 **[GNU General Public License v3.0 (GPL-3.0-only)](LICENSE)** 协议开源。
