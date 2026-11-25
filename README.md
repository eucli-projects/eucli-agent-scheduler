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

## 客户端 CLI（`eucli-as`）

`eucli-as` 是与服务端同仓库构建的轻量命令行客户端：每条命令向 stdout 输出**恰好一个 JSON 文档**（`watch` 例外，按行输出紧凑 NDJSON），诊断与错误统一封装，适合脚本与 AI 直接调用。

### 编译

```bash
# 独立单二进制，不依赖运行中的服务端
cargo build --locked --release --bin eucli-as
./target/release/eucli-as --help

# 在 eucli-cf 开发空间内隔离构建（产物写入运行区，不污染工作树）
eucli-cf exec -- cargo build --locked --bin eucli-as
```

### 连接与鉴权优先级

服务地址与 API Key 按以下顺序解析，先命中者生效：

1. 命令行：`--server <URL>` / `--key <KEY>`
2. 环境变量：`EUCLI_AS_SERVER` / `EUCLI_AS_KEY`（密钥还接受 `EUCLI_AGENT_SCHEDULER_API_KEY`）
3. 本地配置：`eucli-as client set server|key|profile`
4. 服务端生成的 `service-profile.json`（`--profile`，同时提供 `port` 与 `api_key`）
5. 内置默认：`http://127.0.0.1:9380`（API Key 无默认值，缺失时鉴权接口会提前报错）

- profile 路径优先级：`--profile` > `EUCLI_AS_PROFILE` > 本地配置中的 `profile_path` > 自动发现（`EUCLI_AGENT_SCHEDULER_DATA_DIR`、`EUCLI_CF_DATA_ROOT` 或当前目录 `.eucli-agent-scheduler-data/` 下的 `service-profile.json`）。
- 本地配置文件默认位于 `%APPDATA%\eucli-as\config.json`（Windows）或 `$XDG_CONFIG_HOME/eucli-as/config.json`、`~/.config/eucli-as/config.json`（Unix）；可用 `--config` 或 `EUCLI_AS_CONFIG` 覆盖。
- 全局选项 `--config`、`--server`、`--key`、`--profile`、`--pretty` 可放在子命令前后；`--pretty` 仅影响单 JSON 输出，`watch` 始终为紧凑 NDJSON。

### 命令速查表

| 命令 | 说明 |
| --- | --- |
| `client set server <URL>` / `client set key <KEY>` / `client set profile <PATH>` | 写入本地配置（不访问网络） |
| `client show` | 展示本地配置，API Key 自动脱敏 |
| `ping` | 健康检查（`GET /health`，无需鉴权） |
| `agents` | 列出已注册 Agent 及其可用性 |
| `session new --agent <ID> --cwd <PATH> [--name <NAME>] [--model <MODEL>] [--effort <EFFORT>] [--mode <MODE>] [--policy manual\|auto_approve\|auto_approve_reads\|auto_deny] [--idle-ttl <SECS>] [--env KEY=VALUE]...` | 创建会话 |
| `session list [--state starting\|idle\|running\|waiting_permission\|stopping\|stopped\|error]` | 列出会话，可按状态过滤 |
| `session show <ID>` | 会话记录、进度快照与排队提示词数 |
| `session stop <ID> [--purge]` | 停止会话；`--purge` 同时删除其持久化事件 |
| `prompt <ID> <TEXT> [--no-queue] [--wait] [--timeout <SECS>]` | 提交提示词（默认排队；`--no-queue` 在忙碌时直接报错）；`--wait` 阻塞至本回合结束（默认超时 300s） |
| `watch <ID> [--after-seq <N>] [--until-idle] [--timeout <SECS>]` | 以 NDJSON 流式输出事件；`--until-idle` 在回合终止时退出 |
| `cancel <ID>` | 取消当前运行中的回合 |
| `approve <ID> <REQ_ID> [--option <OPTION_ID>]` / `deny <ID> <REQ_ID> [--option <OPTION_ID>]` | 允许 / 拒绝待审批的权限请求 |
| `events <ID> [--after-seq <N>] [--limit <N>] [--raw]` | 查询持久化事件（默认 200 条，`--raw` 附带原始 ACP 载荷） |

### AI 调用示例

```bash
# 服务端启动时生成 service-profile.json（含端口与密钥），也可用 client set / 环境变量连接
PROFILE=.eucli-agent-scheduler-data/service-profile.json

# 1. 确认服务与 Agent 就绪
eucli-as --profile "$PROFILE" ping
eucli-as --profile "$PROFILE" agents

# 2. 创建会话（mock-acp 为内置测试 Agent，换成实际已注册的 Agent 即可；jq 仅用于取出会话 ID）
SID=$(eucli-as --profile "$PROFILE" session new --agent mock-acp --cwd "$PWD" | jq -r .record.id)

# 3. 发任务：--wait 阻塞到本回合结束，并返回 turn / stop_reason / usage
eucli-as --profile "$PROFILE" prompt "$SID" "总结当前目录的改动" --wait --timeout 120

#    也可以先入队，再用 watch 跟随 NDJSON 事件流（--until-idle 在回合结束或失败时退出）
eucli-as --profile "$PROFILE" prompt "$SID" "继续"
eucli-as --profile "$PROFILE" watch "$SID" --until-idle

# 4. 查看输出与事件
eucli-as --profile "$PROFILE" session show "$SID"
eucli-as --profile "$PROFILE" events "$SID" --limit 50

# 5. 处理审批、取消与停止
eucli-as --profile "$PROFILE" approve "$SID" "$REQ_ID"
eucli-as --profile "$PROFILE" cancel "$SID"
eucli-as --profile "$PROFILE" session stop "$SID" --purge
```

### 输出与退出码

- 成功：stdout 输出单个 JSON 对象；失败：stdout 输出 `{"status":"failed","code":"...","reason":"..."}`。
- `watch` 每条事件输出一行紧凑 JSON（NDJSON）。
- 退出码：`0` 成功；`1` 参数、配置、传输或服务端错误；`2` `prompt --wait` / `watch` 的回合失败、会话异常终止或等待超时。

## `eucli-cf` 开发与验证

在 `eucli-cf` 开发空间内按标准工作流使用（构建与测试产物隔离至运行区，不污染工作树）：

- `eucli-cf exec -- cargo clippy --all-targets --locked -- -D warnings`：静态检查
- `eucli-cf exec -- cargo test --locked`：运行单元测试与集成 / E2E 测试
- `eucli-cf instance start` / `eucli-cf instance stop`：启停隔离调试实例（自动生成含 `mock-acp` 的临时 `agents.toml`）
- `eucli-cf verify`：执行正式构建（含 `eucli-agent-scheduler`、`eucli-as` 与 `mock_acp_agent`）、运行中实例 `/health`、`/v1/agents` 鉴权以及 `eucli-as`（`ping` / `agents`）CLI 冒烟检查，并运行全套 `cargo test --locked`
