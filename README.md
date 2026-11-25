# eucli-agent-scheduler

基于 Rust + ACP（[Agent Client Protocol](https://agentclientprotocol.com/)）的轻量纯 ACP Agent 调度服务器，专注子进程与会话生命周期管理、SQLite WAL 事件持久化、SSE 实时进度流与权限审批控制。

## 核心特性

- **纯 ACP 主线**：基于 `agent-client-protocol` 官方 Rust SDK，使用结构化 JSON-RPC 2.0（stdio）通信，不引入沙盒或终端抓屏。
- **MIT 开源**：结构克制清晰，零外部运行服务依赖，单二进制部署。
- **SQLite WAL 持久化**：会话状态与事件流（严格递增 `seq`）写入 `<data_dir>/scheduler.db`，支持断线重放（`?after_seq=` / `Last-Event-ID`）。
- **默认开启 Bearer 鉴权**：除 `GET /health` 外所有 `/v1/*` 接口强制校验 Bearer Token。
- **多实例隔离**：支持通过环境变量注入监听地址、端口、数据目录与实例后缀，符合 `eucli-cf`（`contract = 3`）规范。

## 快速构建与运行

```bash
# 使用 eucli-cf 隔离构建（推荐，不污染工作树 target/）
eucli-cf exec -- cargo build --locked --bin eucli-agent-scheduler

# 直接运行（如需同时启动内置测试用 mock_acp_agent，可一并构建）
eucli-cf exec -- cargo run --locked --bin eucli-agent-scheduler
```

若在独立环境使用标准 Cargo 构建运行：

```bash
cargo build --locked --release --bin eucli-agent-scheduler
./target/release/eucli-agent-scheduler
```

服务启动后默认监听 `127.0.0.1:9380`，数据目录默认 `.eucli-agent-scheduler-data`。

## 环境变量配置

| 环境变量 | 回退变量 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `EUCLI_AGENT_SCHEDULER_HOST` | — | `127.0.0.1` | HTTP 监听主机地址 |
| `EUCLI_AGENT_SCHEDULER_PORT` | `EUCLI_CF_PORT_BASE` | `9380` | HTTP 监听端口（`1..=65535`） |
| `EUCLI_AGENT_SCHEDULER_DATA_DIR` | `EUCLI_CF_DATA_ROOT` | `.eucli-agent-scheduler-data` | 数据目录（存放 `scheduler.db`、`service-profile.json` 等） |
| `EUCLI_AGENT_SCHEDULER_INSTANCE_SUFFIX` | `EUCLI_CF_INSTANCE_SUFFIX` | 无 | 实例身份后缀（须匹配 `^[A-Za-z0-9][A-Za-z0-9._-]*$`，非法值拒绝启动） |
| `EUCLI_AGENT_SCHEDULER_API_KEY` | — | 自动生成 | 显式覆盖 Bearer API Key（留空则自动生成或复用） |
| `EUCLI_AGENT_SCHEDULER_MAX_SESSIONS` | — | `16` | 最大并发活跃会话数（正整数 `>= 1`） |
| `EUCLI_AGENT_SCHEDULER_IDLE_TTL_SECS` | — | `1800` | 默认空闲会话回收 TTL（秒，正整数 `>= 1`） |
| `EUCLI_AGENT_SCHEDULER_PERMISSION_TIMEOUT_SECS` | — | `300` | 默认权限请求等待超时（秒，正整数 `>= 1`） |
| `EUCLI_AGENT_SCHEDULER_AGENTS_FILE` | — | 无 | 额外的 `agents.toml` 覆盖文件路径 |

## 鉴权机制

- `GET /health` 免鉴权；所有 `/v1/*` 路由均受鉴权中间件保护。
- 客户端可通过以下任一方式传递 Token：
  - 请求头：`Authorization: Bearer <api_key>`
  - 查询参数：`?token=<api_key>`（适用于浏览器 `EventSource` 等无法自定义请求头的 SSE 客户端）
- 密钥加载与持久化优先级（`AuthConfig::load_or_init`）：
  1. 若设置了非空 `EUCLI_AGENT_SCHEDULER_API_KEY`，使用该密钥并将其写入 `<data_dir>/service-profile.json`；
  2. 否则若 `<data_dir>/service-profile.json` 已存在且含非空 `api_key`，则复用既有密钥（并在 `port` 或 `instance_suffix` 变化时更新文件）；
  3. 否则通过操作系统安全随机数生成 64 位十六进制密钥，原子写入 `<data_dir>/service-profile.json`（Unix 下权限为 `0600`）。

## `agents.toml` 自定义与覆盖

服务器内置了常见 ACP Agent 定义（根目录 `agents.toml`），运行时按以下顺序进行表级合并覆盖（后加载项字段覆盖先加载项）：

1. 编译期内置 `agents.toml`
2. `<data_dir>/agents.toml`（若存在）
3. `EUCLI_AGENT_SCHEDULER_AGENTS_FILE` 指定文件（若已配置且存在）

示例（覆盖已有 Agent 或新增自定义 ACP Agent）：

```toml
[agents.codex]
command = ["/usr/local/bin/codex-acp"]

[agents.my-agent]
kind = "acp"
command = ["my-agent-acp", "--stdio"]
```

## v1 REST & SSE API 速查表

| 方法与路径 | 鉴权 | 说明 |
| --- | --- | --- |
| `GET /health` | 否 | 健康检查，返回 `status`、`service`、`version`、`instance_suffix`、`active_sessions` |
| `GET /v1/agents` | 是 | 列出所有已注册 Agent 及可执行文件探测结果（`available` / `resolved_path`） |
| `POST /v1/sessions` | 是 | 创建并启动新会话（`agent`、`cwd`，可选 `model`、`effort`、`mode`、`permission_policy`、`idle_ttl_secs`、`env`），返回 `201` |
| `GET /v1/sessions` | 是 | 列出会话（可选 `?state=starting\|idle\|running\|waiting_permission\|stopping\|stopped\|error`） |
| `GET /v1/sessions/{id}` | 是 | 获取会话记录、`ProgressSnapshot` 快照与排队提示词数 |
| `POST /v1/sessions/{id}/prompts` | 是 | 提交用户提示词（`{"prompt": "...", "queue": true}`），返回 `202` |
| `POST /v1/sessions/{id}/cancel` | 是 | 取消当前运行中的回合 |
| `POST /v1/sessions/{id}/permissions/{req_id}` | 是 | 响应待审批权限请求（`{"decision": "allow"\|"deny"}` 或 `{"allow": true\|false, "option_id": "..."}`） |
| `GET /v1/sessions/{id}/events` | 是 | 分页查询持久化事件（`?after_seq=0&limit=200&include_raw=false`） |
| `GET /v1/sessions/{id}/stream` | 是 | 订阅 SSE 实时事件流（支持 `?after_seq=` 或 `Last-Event-ID` 断点续传） |
| `DELETE /v1/sessions/{id}` | 是 | 停止会话；附加 `?purge=true` 时同时从 SQLite 彻底删除会话与事件 |

## `eucli-cf` 开发与验证

在 `eucli-cf` 开发空间内按标准工作流使用（构建与测试产物隔离至运行区，不污染工作树）：

- `eucli-cf exec -- cargo clippy --all-targets --locked -- -D warnings`：静态检查
- `eucli-cf exec -- cargo test --locked`：运行单元测试与集成 / E2E 测试
- `eucli-cf instance start` / `eucli-cf instance stop`：启停隔离调试实例（自动生成含 `mock-acp` 的临时 `agents.toml`）
- `eucli-cf verify`：执行正式构建（含 `eucli-agent-scheduler` 与 `mock_acp_agent`）、运行中实例 `/health` 与 `/v1/agents` 鉴权冒烟检查以及全套 `cargo test --locked`
