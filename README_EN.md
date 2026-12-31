# VioletTerm

> **[中文](README.md) | English**

A cross-platform, open-source desktop terminal and server manager built natively with **Rust + GPUI** for **macOS (Apple Silicon & Intel)**, **Windows**, and **Linux (Wayland / X11)**. Powered by native GPU rendering (zero Electron / zero WebView), it starts fast, idles at **~70–85 MB** RAM (~25–30 MB private memory in Windows Task Manager), and ships out of the box with **SSH, SFTP, Telnet, Serial/COM, and RDP** support, inline **Zmodem (`rz`/`sz`) & `trzsz`** transfers, multi-tab command broadcast & live synchronized input, agentless Linux monitoring, built-in port forwarding, an offline-first AI ops assistant, and an optional self-hosted end-to-end encrypted cloud sync server.

[![CI](https://github.com/CNVioletTech/VioletTerm/actions/workflows/ci.yml/badge.svg)](https://github.com/CNVioletTech/VioletTerm/actions/workflows/ci.yml)
[![License: GPL-3.0](https://img.shields.io/badge/License-GPL--3.0-blue.svg)](LICENSE)
![Version](https://img.shields.io/badge/Version-1.5.0-2563eb.svg)
![Rust](https://img.shields.io/badge/Rust-Edition%202024-orange.svg)
![Platform](https://img.shields.io/badge/Platform-macOS%20%7C%20Windows%20%7C%20Linux-informational.svg)

---

## Screenshots

| Home & Multi-Protocol Hosts (macOS) | Deep Sea Dark Terminal & AI Ops Assistant |
| :---: | :---: |
| ![Home and multi-protocol hosts](docs/screenshots/home.png) | ![Dark terminal and AI ops assistant](docs/screenshots/terminal-ai-dark.png) |

| Account Center & E2EE Cloud Sync | Cloud AI Quota & Model Settings (Windows) |
| :---: | :---: |
| ![Account center and E2EE cloud sync](docs/screenshots/account-sync.png) | ![Windows cloud AI quota and settings](docs/screenshots/windows.png) |

| Agentless Real-Time Linux Monitoring (CPU / Memory / Network / Disk) | Multi-Tab Command Broadcast & Live Sync Keys |
| :---: | :---: |
| ![Real-time server monitoring](docs/screenshots/monitor.png) | ![Multi-tab broadcast and live sync keys](docs/screenshots/multi-exec.png) |

---

## Key Features

### Multi-Protocol Connections & Host Management
- **5 Remote Protocols + Local Terminal**:
  - **SSH**: Password, Ed25519 / ECDSA / RSA private keys, passphrase-protected keys, local **SSH Agent** (`SSH_AUTH_SOCK` on macOS/Unix; `openssh-ssh-agent` named pipe & Pageant on Windows) with opt-in isolated `ForwardAgent`, multi-round **2FA / `keyboard-interactive`** prompt modal + optional OS-keychain **TOTP** (RFC 6238) autofill, visual multi-hop **`ProxyJump` chains** (cycle/depth checks + per-hop host-key verification), and scrollback-preserving **in-place reconnect** (`Enter` or exponential backoff) with configurable keepalive.
  - **Standalone SFTP**: Jump straight into the dual-pane file manager for storage-only nodes.
  - **Telnet**: Full RFC 854 / 1073 / 1091 / 1143 negotiation for routers, switches, and network gear.
  - **Serial / Console**: Native macOS/Linux `termios` and Windows Overlapped COM support with configurable baud rate, data bits, parity, stop bits, and flow control.
  - **RDP Remote Desktop**: X.224 reachability probe plus native client launch (Microsoft Windows App on macOS; `mstsc.exe` with Win32 DPAPI credential encryption on Windows; Remmina or FreeRDP on Linux).
  - **Local Terminal**: Built-in macOS/Linux PTY and Windows ConPTY tabs.
- **Host Management, Migration & Backup**: Nested host groups, inline rename/delete, instant search, recent connections, and pre-connect reachability checks; one-click migration from **OpenSSH (safe `Include` & `ProxyJump` expansion), FinalShell, Xshell (`.xsh`), MobaXterm (`.mxtsessions`), and standard CSV** with deduplication and OS keychain storage for imported secrets; plus local end-to-end encrypted backup and restore (`.vtbak`). Upgrading from legacy `ssh-tool` automatically migrates data directories and keychain entries without deleting the old folder.
- **Proxy Support**: Built-in **SOCKS5** and **HTTP CONNECT** proxy tunneling for SSH, SFTP, and Telnet connections.

### GPU-Accelerated Terminal, Dual-Pane SFTP & Agentless Monitoring
- **Fast Native Terminal**: Built on `alacritty_terminal` and GPUI with IME candidate-box cursor tracking, smooth 100k-line output scrolling, history search, live font scaling, copy-on-select, right-click context menu (Copy / Paste / Select All / Find / Clear), write-only **OSC 52** remote clipboard (1 MB cap, toggleable), and `⌘`/`Ctrl`+click URL opening (`http://`/`https://`).
- **Free Split Panes & Enhanced Tabs**: Horizontal and vertical binary split layout up to **4 panes per tab** with draggable dividers (`15%–85%`, double-click to reset) and directional focus shortcuts. Same-host SSH splits reuse the existing `Arc<Link>` channel instantaneously (automatically falling back on `MaxSessions 1`), while cross-host or local splits integrate seamlessly with pane-level Multi-Exec. Tabs support drag-to-reorder plus right-click actions (Clone, Split, 6 color markers, Lock against accidental close, and Close Others/Right skipping locked tabs).
- **Inline Ghost Text, Regex Log Highlighting & Session Logging**: Local-only `0600` `history.json` (never cloud-synced) learns only echoed safe commands with dual no-echo/secret zero-leak guards; press `→`/`End` to accept the full suggestion or `Alt+→` word-by-word (`Tab` stays reserved for the remote shell; never auto-executes). Includes linear-time bounded-DFA (`256 KiB`) viewport regex log highlighting (one-click toolbar toggle, paused in `ALT_SCREEN`) and opt-in ANSI-stripping timestamped session logging (`0700`/`0600`, `50 MiB` rotation).
- **Grouped Quick Commands & `{{var=default}}` Templates**: Organize snippets into groups with quick filter pills; templates with `{{var=default}}` open a live-preview parameter modal (preserving literal Docker `{{.ID}}`) and **only insert into the prompt—never auto-execute**, with fullscreen TUI (`vim`, `top`, etc.) protection.
- **Multi-Tab Execution (Batch Command Bar & Live Sync Keys)**: Toggle the bottom batch command bar with `⌘⇧B` (macOS) / `Ctrl+Shift+B` (Windows / Linux) across SSH, local terminal, Telnet, and Serial tabs, with Fill & Run actions, `↑`/`↓` command history, group quick-select, split-pane select-all, and optional live keyboard sync; defaults to only the active connected tab on open, keeps state in memory only, automatically skips disconnected and full-screen (`vim`/`top`) tabs, and filters dangerous control characters.
- **Dual-Pane SFTP, Inline Editing & Drag-and-Drop**: Side-by-side local/remote browsing with permission columns & `chmod` modal, symlink `readlink` & broken-link badges, new empty file, copy full path, hidden-file toggle, local/remote bookmarks, and **OSC 7 Follow Terminal**. Includes a **2 MiB built-in editor**, external editor live save-back (`0700`/`0600` temp files with conflict protection), OS drag-in & dual-pane drag-drop transfers, and automatic `.part` cleanup on cancel or disconnect.
- **Inline Terminal `rz`/`sz` (Zmodem) & `trzsz`**: Pure-Rust Zmodem and `trzsz` (`trz`/`tsz`) transfers across SSH, Telnet, local PTY, and Serial sessions with `0600` `.part` non-overwriting writes, drag-to-terminal 3-action menu, download folder settings, and live progress card.
- **Agentless & On-Demand Deep Monitoring**: The Overview tab reuses a single 3-second channel to show CPU, memory + **Swap**, **SSH RTT** latency, a multi-NIC dropdown with 5-minute history, and `/proc/diskstats` total & per-disk read/write I/O. Four-segment switching (**Overview | Procs & Ports | Docker | NVIDIA GPU**) runs zero background probes until opened and stops immediately on switch, disconnect, or absence: GNU/BusyBox `ps` + `ss`/`netstat` with a `SIGTERM`/`SIGKILL` modal (blocking `PID <= 1` and `> i32::MAX`), Docker container cards with semantic colorized logs, start/stop/restart & isolated `docker exec` split terminal (channel-level SSH Agent forwarding disabled, and link-level disabled on standalone connections), and `nvidia-smi` multi-GPU temperature, power, utilization, VRAM & compute processes.

### Built-In Port Forwarding
- Supports **Local (`-L`)**, **Remote (`-R`)**, and **Dynamic SOCKS5 (`-D`)** forwarding implemented directly over `russh` + `tokio`.
- Automatically establishes background SSH tunnels without opening a terminal tab, tracks active connections in real time, copies equivalent `ssh` commands in one click, and confirms before closing active tunnels on app exit.

### AI Ops Assistant (3 Modes)
- **Local Guide (Default, 100% Offline)**: Built-in troubleshooting playbooks across 10 common Linux categories (disk, CPU/memory, ports, logs, Docker, SSH permissions, etc.)—no network or API key required.
- **Custom Model**: Works with DeepSeek, OpenAI, Qwen, local Ollama, or any OpenAI-compatible SSE endpoint. API keys are stored exclusively in the OS keychain.
- **Cloud AI Quota**: Sign in to your self-hosted sync server to share model quotas across devices without distributing raw API keys; per-request atomic deduction with automatic refund on upstream errors.
- **Strict Safety Boundaries**: AI suggestions only offer **Copy** and **Insert into Terminal**—never auto-run. "Attach Host Context" is strictly off by default and never sends passwords, private keys, or keychain entries.

### Account Center & Self-Hosted E2EE Cloud Sync (Optional)
- **100% Offline Capable**: Every local terminal, file transfer, forwarding, monitoring, and local AI feature works completely offline without signing in.
- **Zero-Knowledge Encryption**: Sync payloads are encrypted locally with your Sync Master Passphrase via **Argon2id + AES-256-GCM** before upload; the server stores only ciphertext and can never recover your passphrase.
- **Conflict Resolution & Backups**: Three-way smart merge, keep local, or use remote—with automatic `0600` local snapshots in `sync-backups/` before overwriting. Credential vault sync is opt-in and off by default.

### Themes, Localization, Host Keys & Updates
- Four built-in themes (**Cloud White**, **Warm Sand**, **Deep Sea**, **Mint Night**) with system light/dark auto-switching and top-bar quick toggle.
- Built-in **English** and **Simplified Chinese** localization (follows your OS language by default) with live preview and instant switching in **Preferences**—no restart required. Includes bilingual offline AI playbooks, `Accept-Language` server responses, and a bilingual Windows installer.
- **Fingerprint Manager & Safe Update Checker**: Manage saved `known_hosts` keys directly in Preferences (search & remove reinstalled host keys) and check GitHub Releases via a hardened, redirect-disabled HTTP client (64 KiB cap + strict URL whitelist).

---

## Security Design

- **OS Keychain Isolation**: Host passwords, key passphrases, TOTP secrets, proxy passwords, AI API keys, and sync tokens live in macOS Keychain, Windows Credential Manager, or Linux Secret Service (`oo7`)—never written in plaintext to JSON config files.
- **MITM Protection**: First connections require explicit server host-key fingerprint verification stored in an isolated `known_hosts` (verified independently for every jump hop); changed fingerprints immediately abort before credentials are sent.
- **Hardened HTTP Clients**: AI, cloud sync, and update-checker HTTP clients disable HTTP redirects (`Policy::none()`) and enforce strict timeouts, URL whitelists, and response size caps.
- **Memory Zeroization**: Derived E2EE keys, sync tokens, and secret payloads use `zeroize` to wipe memory on lock or exit.

---

## Download & Install

Grab the latest prebuilt binaries from **[GitHub Releases](https://github.com/CNVioletTech/VioletTerm/releases/latest)**:

- **macOS (Apple Silicon & Intel, macOS 14+)**: Download `VioletTerm-*-arm64.dmg` or `VioletTerm-*-x64.dmg` and drag **VioletTerm** into `/Applications`. As a personal open-source build without Apple notarization, if Gatekeeper blocks the first launch, allow it under **System Settings → Privacy & Security → Open Anyway**, or run:
  ```bash
  xattr -cr "/Applications/VioletTerm.app"
  ```
- **Windows (x64)**: Available as a per-user installer (`-setup.exe`, no admin privileges needed) or portable archive (`-portable.zip`). If Windows SmartScreen appears, click **More info → Run anyway**, or build directly from source.
- **Linux (Wayland / X11)**: Available as `.deb` and `.tar.gz` archives (`x86_64` built in CI; `arm64`/`x86_64` via `scripts/package-linux.sh`). Use `gnome-keyring` or `kwallet` for Secret Service storage; add your user to `dialout` (or `uucp`) and re-login for serial port access.

---

## Building from Source

### Prerequisites
- **Rust**: Latest stable toolchain (Edition 2024)
- **macOS**: macOS 14+ (Apple Silicon / Intel)
- **Linux**: Ubuntu 24.04+ / Debian 12+ (Wayland / X11, with `libxkbcommon`, `libxcb`, `libwayland`, `libvulkan1`)
- **Windows**: Windows 10 / 11 (`x86_64`), GNU toolchain (`x86_64-pc-windows-gnu`) + MinGW-w64 `windres`; [NSIS 3](https://nsis.sourceforge.io/) if building the installer

> Note: `.cargo/config.toml` sets the default build target directory to `../../../Library/Caches/ssh-tool-target` to keep multi-GB build artifacts out of synced folders on macOS. Override with `CARGO_TARGET_DIR=target` as needed.

### macOS Build & `.dmg` Packaging

```bash
# 1. Run unit tests
cargo test

# 2. Build release binary and assemble VioletTerm.app
cargo build --release
./scripts/bundle-mac.sh release

# 3. Package release .dmg (use TARGET=x86_64-apple-darwin for Intel Macs)
./scripts/package-mac.sh
```

### Linux Build & Packaging (`.deb` + `.tar.gz`)

```bash
# Ubuntu / Debian dependencies
sudo apt-get install -y pkg-config binutils libxkbcommon-dev libxkbcommon-x11-dev \
  libxcb1-dev libxcb-render0-dev libxcb-shape0-dev libxcb-xfixes0-dev \
  libwayland-dev libfontconfig1-dev libvulkan-dev openssh-sftp-server dpkg-dev

# Run unit tests and build .deb + .tar.gz
CARGO_TARGET_DIR=target cargo test --locked
CARGO_TARGET_DIR=target ./scripts/package-linux.sh
```

### Windows Build & Packaging

Windows builds use precompiled HLSL shaders with the GNU toolchain (scripts in [`scripts/windows/`](scripts/windows/)):

```powershell
# 1. Precompile GPUI HLSL shaders using system d3dcompiler_47.dll
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\compile-shaders.ps1 `
  <path-to-gpui-shaders.hlsl> C:\ssh-tool-build\shaders

# 2. Run unit tests
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\build.ps1 -Cargo 'test'

# 3. Build release and package setup.exe + portable.zip
powershell -NoProfile -ExecutionPolicy Bypass -File scripts\windows\package.ps1
```

---

## Self-Hosted Sync & Cloud AI Server

This repository includes a standalone lightweight server in [`server/`](server/)—a single Rust binary (~5.9 MB) with embedded SQLite WAL, zero external database dependencies, and Docker support:

```bash
cd server
cargo test
cargo build --release

# Start the server (omit AI_UPSTREAM_URL to run cloud sync only)
LISTEN_ADDR=127.0.0.1:8787 \
DB_PATH=./data/sync.db \
AI_UPSTREAM_URL=https://api.deepseek.com/v1 \
AI_UPSTREAM_KEY=sk-your-key \
AI_MODELS=deepseek-chat,deepseek-reasoner \
./target/release/violetterm-server

# Inspect and manage per-account Cloud AI quotas via CLI
./target/release/violetterm-server quota list --db ./data/sync.db
./target/release/violetterm-server quota set ops@example.com 500 --db ./data/sync.db
```

See **[server/README.md](server/README.md)** and **[server/Dockerfile](server/Dockerfile)** for full environment variables, Caddy HTTPS reverse proxy setup, and container deployment.

---

## Repository Structure

```text
violetterm/
├── src/                # Desktop client source (Rust + GPUI)
│   ├── app/            # Main UI, split panes & tabs (tabs.rs), multi-exec broadcast, import/backup, SFTP, monitor, forwarding, AI & account views
│   ├── term_assist.rs  # Local 0600 Ghost Text history, bounded-DFA log highlight, ANSI-stripping session log & {{var=default}} templates
│   ├── ssh.rs          # SSH sessions, multi-hop ProxyJump, SSH Agent/ForwardAgent, 2FA & host-key verification
│   ├── agent.rs        # Cross-platform local SSH Agent client (Unix socket / Windows named pipe & Pageant)
│   ├── totp.rs         # Pure-Rust RFC 6238 TOTP generator (ring::hmac, OS keychain only)
│   ├── ssh_config.rs   # OpenSSH config parser with safe Include & ProxyJump expansion
│   ├── migrate.rs      # Multi-app migration (OpenSSH / FinalShell / Xshell / MobaXterm / CSV)
│   ├── backup.rs       # Local E2EE backup & restore (.vtbak, Argon2id + AES-256-GCM)
│   ├── update.rs       # Hardened GitHub Releases update checker (no redirects, URL whitelist)
│   ├── files.rs        # Dual-pane local & SFTP file browser (perms/symlinks/bookmarks/OSC 7)
│   ├── editor.rs       # Built-in 2 MiB editor & external editor 0700/0600 save-back
│   ├── transfer.rs     # Batch & recursive directory transfer engine
│   ├── zmodem.rs       # Pure-Rust Zmodem (rz/sz) protocol state machine
│   ├── trzsz.rs        # Pure-Rust trzsz (trz/tsz) protocol implementation
│   ├── term_transfer.rs # Terminal stream router & safe .part writer
│   ├── trash.rs        # Cross-platform Trash (macOS / Windows / FreeDesktop Trash v1.0)
│   ├── monitor.rs      # Agentless Linux system metrics collector & parser
│   ├── forward.rs      # Built-in -L / -R / -D port forwarding & SOCKS5
│   ├── proxy.rs        # SOCKS5 / HTTP CONNECT proxy tunneling
│   ├── pty.rs          # Local terminal (macOS / Linux PTY / Windows ConPTY)
│   ├── telnet.rs       # Telnet RFC protocol state machine
│   ├── serial.rs       # Cross-platform Serial / Console I/O
│   ├── rdp.rs          # RDP X.224 probe & native client launcher
│   ├── ai.rs           # Local ops guide, OpenAI SSE & Cloud AI quota stream parser
│   ├── sync_crypto.rs  # Argon2id + AES-256-GCM E2EE & three-way smart merge
│   ├── sync.rs         # Cloud sync & Cloud AI HTTP client
│   ├── secret.rs       # Cross-platform OS keychain wrapper (Keychain / CredMgr / Linux oo7)
│   ├── i18n.rs         # OS locale detection & live English / Simplified Chinese switching
│   └── store.rs        # Host, group, snippet & settings persistence + legacy dir migration
├── server/             # Standalone self-hosted E2EE sync & AI relay server (Rust + SQLite)
├── assets/             # App icons (.icns / .ico), Linux desktop entry/icon & Windows resources
├── scripts/            # macOS, Linux & Windows build, packaging & automated verification scripts
└── docs/screenshots/   # README preview screenshots
```

---

## Community & Acknowledgements

Thanks to the **[LINUX DO](https://linux.do)** open-source community for early feedback and testing. Feel free to open an Issue or Pull Request!

---

## License

Released under the **[GNU General Public License v3.0 (GPL-3.0-only)](LICENSE)**.
