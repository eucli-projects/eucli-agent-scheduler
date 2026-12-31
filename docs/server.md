> 归属：[仓库总入口](../README.md)

# 服务端说明（`eucli-agent-scheduler`）

默认监听 `127.0.0.1:9380`，数据目录默认锚定于 `<可执行文件所在目录>/data`（与 FastWindow v5 `service-app` 安装目录 `<apps>/eucli-agent-scheduler/package/data/` 一致，覆盖式更新不会触碰 `data/`；其内存放 `scheduler.db`、`service-profile.json`、`attachments/`、`plugins/` 与 `plugins-data/`）。

## FastWindow v5 托管身份与就绪信号

- **应用清单**：根目录 `fw-app.json` 声明 `type: "service-app"`、`id: "eucli-agent-scheduler"`、`package.windowsExecutable: "eucli-agent-scheduler.exe"`、`package.icon: "assets/icon.svg"`、`service.ready: { type: "log", match: "is ready", timeoutSeconds: 30 }` 与 `service.stop: { type: "terminate" }`，版本号统一以 `Cargo.toml` 为唯一事实源。
- **就绪判定契约**：服务端仅在 TCP 端口真正绑定成功后输出包含 `is ready` 的标准就绪行（`eucli-agent-scheduler v<version> is ready — listening on http://<addr>`）；端口占用或配置损坏时快速失败且绝不输出该标记。
- **版本探测**：`eucli-agent-scheduler --version` 输出 `eucli-agent-scheduler <version>` 后直接退出（退出码 `0`），不触碰数据目录。

## 配置优先级

- **常规参数**：`EUCLI_AGENT_SCHEDULER_*` 环境变量 > 程序旁边的 `launch.local.json`（见 [launch/README.md](../launch/README.md)） > 内置默认值。完整环境变量清单（含商店索引源、下载白名单、心跳与交互超时、附件体积上限）与校验规则以 `src/config.rs` 为准。
- **监听端口与访问密钥**：显式环境变量（`EUCLI_AGENT_SCHEDULER_PORT` / `EUCLI_AGENT_SCHEDULER_API_KEY`） > `launch.local.json`（仅端口） > `<data_dir>/service-profile.json` > 内置默认值（`9380` 与首次自动生成的 64 位随机十六进制密钥）。

## 鉴权、多密钥分权与并发边界

- `GET /health` 免鉴权；所有 `/v1/*` 路由强制要求 Bearer 鉴权（支持请求头 `Authorization: Bearer <key>` 或查询参数 `?token=<key>` 适配浏览器 SSE）。
- **标准服务画像与主密钥（`<data_dir>/service-profile.json`）**：采用 FastWindow 宿主统一契约 `{"port": 9380, "key": "<key>"}`（Unix 下权限 `0600`），可由 FastWindow 宿主直接查看与修改并在重启后生效；若检测到旧版 `api_key` 字段，启动时自动读旧写新迁移为 `key`；若文件 JSON 损坏或端口/密钥非法则直接快速失败，绝不静默覆写。主密钥拥有无限制全权。
- **多密钥 RBAC 分权与资源隔离**：支持通过 `/v1/keys` 签发独立客户端密钥（前缀 `eas_`，仅在创建时一次性返回明文，SQLite 内只持久化 SHA-256 哈希与展示前缀）。每个子密钥可组合声明作用域（`own_sessions` 默认、`all_sessions`、`manage_plugins`、`manage_keys`）与可选插件白名单（`allowed_plugins`）；会话与工作流均记录 `owner_key_id`，非 `all_sessions` 密钥严格隔离仅访问自有资源，吊销后立即以 `401` 拒绝。
- **无人工并发上限**：服务端已移除人为会话与工作流节点并发配额限制，多会话与就绪 DAG 节点均自由并发执行，由宿主机与上游承载能力自然决定。
- **本地桌面与环回 CORS 边界**：最外层中间件仅对可信本地来源（`http(s)://tauri.localhost`、`tauri://localhost` 与 `localhost` / `127.0.0.1` / `[::1]` 任意端口）自动放行 `OPTIONS` 预检并附加 `Access-Control-Allow-Origin`（覆盖正常响应、SSE 流与 `4xx`/`5xx` 错误体），严格拦截外网不可信来源的跨域预检。

## HTTP / SSE 接口全景

- **健康探活**：`GET /health`
- **多密钥管理**（需 `manage_keys` 或主密钥）：
  - `POST /v1/keys`、`GET /v1/keys`、`GET /v1/keys/{id}`、`DELETE /v1/keys/{id}`（吊销）
- **插件、进程监控与静态商店**（写操作需 `manage_plugins` 或主密钥）：
  - `GET /v1/plugins`、`GET /v1/plugins/{id}`（支持 `?probe_options=true&cwd=...`；`PluginSummary` 在插件声明时同步透出 `config_schema` 与 `default_config`）
  - `GET /v1/processes`（返回两层运行中插件宿主进程与插件上报受管 Agent 进程清单、按进程子树聚合的实时 OS 内存占用、可选 `child_process_count` 后代进程计数与跨进程去重汇总；插件宿主内存自动排除已上报受管 Agent 子树，避免重复统计）
  - `PUT /v1/plugins/{id}/enable`、`PUT /v1/plugins/{id}/disable`、`PUT /v1/plugins/{id}/config`
  - `POST /v1/plugins/{id}/stop`（优雅关闭该插件下活跃会话并停止插件宿主进程，保持 `enabled: true` 供下次按需拉起）、`POST /v1/plugins/{id}/processes/stop`（向运行中插件宿主下发定点停进程指令）
  - `POST /v1/plugins/import`（原始 ZIP 或 Base64）、`POST /v1/plugins/{id}/install`、`POST /v1/plugins/{id}/update`、`POST /v1/plugins/{id}/cancel`、`GET /v1/plugins/{id}/install-state`、`DELETE /v1/plugins/{id}`
  - `GET /v1/store/plugins`
- **会话调度与交互**（需 `own_sessions` 或 `all_sessions`）：
  - `POST /v1/sessions`（默认 `idle_ttl_secs = 0` 永不因空闲自动停机，仍支持显式传入正整数启用空闲 TTL）、`GET /v1/sessions`、`GET /v1/sessions/{id}`、`PATCH /v1/sessions/{id}`（会话选项与权限策略热更新/停机持久化更新）、`DELETE /v1/sessions/{id}`
  - `POST /v1/sessions/{id}/resume`（历史会话恢复，校验插件 `resume` 能力位）
  - `POST /v1/sessions/{id}/prompts`（支持纯文本与多模态图片/资源内容块，图片校验插件 `multimodalImage` 能力位；若目标会话处于 `stopped` 或 `error` 且插件支持 `resume`，自动透明恢复后再投递）
  - `POST /v1/sessions/{id}/steer`（运行中插话，校验插件 `steering` 能力位）
  - `POST /v1/sessions/{id}/cancel`
  - `POST /v1/sessions/{id}/permissions/{req_id}`（危险操作权限审批）
  - `POST /v1/sessions/{id}/elicitations/{req_id}`（结构化表单提问提交/取消）
  - `GET /v1/sessions/{id}/events`、`GET /v1/sessions/{id}/stream`（SSE 实时流，支持 `?after_seq=` 与 `Last-Event-ID` 断点续传）
- **声明式 JSON 工作流调度**（需 `own_sessions` 或 `all_sessions`，详见 [声明式 JSON 工作流](workflows.md)）：
  - `POST /v1/workflows`、`GET /v1/workflows`、`GET /v1/workflows/{id}`、`PUT /v1/workflows/{id}`、`PATCH /v1/workflows/{id}`、`DELETE /v1/workflows/{id}`
  - `POST /v1/workflows/{id}/validate`
  - `POST /v1/workflows/{id}/runs`、`GET /v1/workflows/{id}/runs`
  - `GET /v1/workflow-runs/{run_id}`、`POST /v1/workflow-runs/{run_id}/cancel`、`GET /v1/workflow-runs/{run_id}/stream`（SSE 实时流，支持 `?after_seq=` 与 `Last-Event-ID` 断点续传）

精确请求/响应结构与错误码定义以 `src/api/mod.rs`、`src/api/keys.rs`、`src/api/plugins.rs`、`src/api/processes.rs`、`src/api/sessions.rs` 与 `src/api/workflows.rs` 为准。

<!-- edm-dep: fw-app.json @ 591b3c814221 -->
