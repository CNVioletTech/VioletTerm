# SSH Tool 自建端到端加密云同步服务端

单个 Rust 可执行文件 + 内嵌 SQLite，零外部数据库依赖，1C1G 轻量服务器即可运行。

服务端只保存：
- 账号邮箱与密码的 Argon2id 哈希
- 会话令牌的 SHA-256 哈希
- 客户端在本机用「同步主口令」加密后的密文仓库（服务端看不到明文，也无法恢复主口令）

## 快速启动

```bash
cd server
cargo build --release
LISTEN_ADDR=127.0.0.1:8787 DB_PATH=./data/sync.db ./target/release/ssh-tool-server
```

## 常用环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `LISTEN_ADDR` | `127.0.0.1:8787` | 监听地址（公网部署建议监听本机，前面挂 Caddy / Nginx HTTPS 反代） |
| `DB_PATH` | `./data/sync.db` | SQLite 数据库路径（自动开启 WAL 模式） |
| `ALLOW_REGISTER` | `true` | 是否允许注册新账号；自己建完账号后设为 `false` 即可关闭对外注册 |
| `INVITE_CODE` | 空 | 可选注册邀请码；设置后注册必须填写一致的邀请码 |
| `TRUST_PROXY` | `false` | 前面挂了反向代理时设为 `true`，按 `X-Forwarded-For` 做防爆破限流 |
| `SESSION_TTL_DAYS` | `30` | 登录会话有效期（1 ~ 365 天） |

## 推荐 HTTPS 反代（Caddy 示例）

```caddyfile
sync.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

配置好域名后，在客户端「个人中心」里填入 `https://sync.example.com` 即可注册登录与端到端加密同步。
