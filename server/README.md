# 紫薇终端（VioletTerm）自建端到端加密云同步与云端 AI 服务端

单个 Rust 可执行文件 + 内嵌 SQLite，零外部数据库依赖，1C1G 轻量服务器即可运行。

服务端负责两件事：
1. **端到端加密云同步**：只保存密码的 Argon2id 哈希、会话令牌的 SHA-256 哈希，以及客户端在本机用「同步主口令」加密后的密文仓库（服务端看不到明文，也无法恢复主口令）。
2. **可选云端 AI 额度中转**：管理员在服务端统一配置上游 OpenAI 兼容模型（DeepSeek / 通义千问 / OpenAI / 本机 Ollama 等），客户端登录后无需在每台电脑重复填 API Key 即可使用，按账号次数扣减额度并记录 Token 消耗明细。

## 快速启动

```bash
cd server
cargo build --release
LISTEN_ADDR=127.0.0.1:8787 \
DB_PATH=./data/sync.db \
AI_UPSTREAM_URL=https://api.deepseek.com/v1 \
AI_UPSTREAM_KEY=sk-your-key \
AI_MODELS=deepseek-chat,deepseek-reasoner \
./target/release/violetterm-server
```

如果不配 `AI_UPSTREAM_URL`，服务端照常提供账号与端到端加密云同步，云端 AI 中转默认关闭。

## 常用环境变量

| 变量 | 默认值 | 说明 |
|---|---|---|
| `LISTEN_ADDR` | `127.0.0.1:8787` | 监听地址（公网部署建议监听本机，前面挂 Caddy / Nginx HTTPS 反代） |
| `DB_PATH` | `./data/sync.db` | SQLite 数据库路径（自动开启 WAL 模式与 `0600` 权限） |
| `ALLOW_REGISTER` | `true` | 是否允许注册新账号；自己建完账号后设为 `false` 即可关闭对外注册 |
| `INVITE_CODE` | 空 | 可选注册邀请码；设置后注册必须填写一致的邀请码 |
| `TRUST_PROXY` | `false` | 前面挂了反向代理时设为 `true`，按 `X-Forwarded-For` 做防爆破限流 |
| `SESSION_TTL_DAYS` | `30` | 登录会话有效期（1 ~ 365 天） |
| `AI_UPSTREAM_URL` | 空 | 可选上游 OpenAI 兼容接口地址（如 `https://api.deepseek.com/v1`） |
| `AI_UPSTREAM_KEY` | 空 | 上游模型 API Key（本机 Ollama 可留空，绝不回传客户端或写日志） |
| `AI_MODELS` | `deepseek-chat` | 逗号分隔的允许模型白名单，第一项为默认模型 |
| `AI_DEFAULT_QUOTA` | `200` | 新注册账号默认赠送的 AI 请求次数额度 |
| `AI_RATE_LIMIT_PER_MIN` | `20` | 单账号每分钟最大云端 AI 请求次数 |

## 管理员额度命令行（CLI）

服务端进程运行中也可以直接执行（SQLite WAL 模式支持并发读写）：

```bash
# 查看全部账号的剩余额度与累计 Token 消耗
./violetterm-server quota list --db ./data/sync.db

# 给指定账号设置总额度为 500 次
./violetterm-server quota set ops@example.com 500 --db ./data/sync.db

# 给指定账号增加 100 次（支持负数扣减）
./violetterm-server quota add ops@example.com 100 --db ./data/sync.db

# 清零指定账号的已用次数
./violetterm-server quota reset ops@example.com --db ./data/sync.db
```

## 推荐 HTTPS 反代（Caddy 示例）

```caddyfile
sync.example.com {
    reverse_proxy 127.0.0.1:8787
}
```

配置好域名后，在客户端「个人中心」里填入 `https://sync.example.com` 即可同时使用端到端加密云同步与云端 AI 额度。
