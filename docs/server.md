> 归属：[仓库总入口](../README.md)

# 服务端说明（`eucli-agent-scheduler`）

默认监听 `127.0.0.1:9380`，数据目录默认锚定于 `<可执行文件所在目录>/data`（`package/` 形态取上一级 `data`，存放 `scheduler.db`、`service-profile.json`、`attachments/`、`plugins/` 与 `plugins-data/`）。

## 配置优先级

`EUCLI_AGENT_SCHEDULER_*` 环境变量 > 程序旁边的 `launch.local.json`（见 [launch/README.md](../launch/README.md)） > 内置默认值。完整环境变量清单（含商店索引源、下载白名单、心跳与交互超时、附件体积上限）与校验规则以 `src/config.rs` 为准。

## 鉴权与密钥画像

- `GET /health` 免鉴权；所有 `/v1/*` 路由强制要求 Bearer 鉴权（支持请求头 `Authorization: Bearer <key>` 或查询参数 `?token=<key>` 适配浏览器 SSE）。
- 密钥加载优先级：显式 `EUCLI_AGENT_SCHEDULER_API_KEY`（写入画像） > 复用 `<data_dir>/service-profile.json` 中已有 `api_key` > 随机生成 64 位十六进制密钥并原子写入画像（Unix 下权限 `0600`）。

## HTTP / SSE 接口全景

- **健康探活**：`GET /health`
- **插件与静态商店**：
  - `GET /v1/plugins`、`GET /v1/plugins/{id}`（支持 `?probe_options=true&cwd=...`）
  - `PUT /v1/plugins/{id}/enable`、`PUT /v1/plugins/{id}/disable`、`PUT /v1/plugins/{id}/config`
  - `POST /v1/plugins/import`（原始 ZIP 或 Base64）、`POST /v1/plugins/{id}/install`、`POST /v1/plugins/{id}/update`、`POST /v1/plugins/{id}/cancel`、`GET /v1/plugins/{id}/install-state`、`DELETE /v1/plugins/{id}`
  - `GET /v1/store/plugins`
- **会话调度与交互**：
  - `POST /v1/sessions`、`GET /v1/sessions`、`GET /v1/sessions/{id}`、`DELETE /v1/sessions/{id}`
  - `POST /v1/sessions/{id}/resume`（历史会话恢复，校验插件 `resume` 能力位）
  - `POST /v1/sessions/{id}/prompts`（支持纯文本与多模态图片/资源内容块，图片校验插件 `multimodalImage` 能力位）
  - `POST /v1/sessions/{id}/steer`（运行中插话，校验插件 `steering` 能力位）
  - `POST /v1/sessions/{id}/cancel`
  - `POST /v1/sessions/{id}/permissions/{req_id}`（危险操作权限审批）
  - `POST /v1/sessions/{id}/elicitations/{req_id}`（结构化表单提问提交/取消）
  - `GET /v1/sessions/{id}/events`、`GET /v1/sessions/{id}/stream`（SSE 实时流，支持 `?after_seq=` 与 `Last-Event-ID` 断点续传）

精确请求/响应结构与错误码定义以 `src/api/mod.rs`、`src/api/plugins.rs` 与 `src/api/sessions.rs` 为准。
