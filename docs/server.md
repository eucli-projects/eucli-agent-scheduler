> 归属：[仓库总入口](../README.md)

# 服务端说明（`eucli-agent-scheduler`）

默认监听 `127.0.0.1:9380`，数据目录默认为 `<可执行文件所在目录>/data`（`package/` 形态取上一级 `data`，存放 `scheduler.db` 与 `service-profile.json`）。

## 配置优先级

`EUCLI_AGENT_SCHEDULER_*` 环境变量 > 程序旁边的 `launch.local.json`（见 [launch/README.md](../launch/README.md)） > 内置默认值。完整环境变量清单与校验规则以 `src/config.rs` 为准。

## 鉴权与密钥画像

- `GET /health` 免鉴权；所有 `/v1/*` 路由强制要求 Bearer 鉴权（支持请求头 `Authorization: Bearer <key>` 或查询参数 `?token=<key>` 适配浏览器 SSE）。
- 密钥加载优先级：显式 `EUCLI_AGENT_SCHEDULER_API_KEY`（写入画像） > 复用 `<data_dir>/service-profile.json` 中已有 `api_key` > 随机生成 64 位十六进制密钥并原子写入画像（Unix 下权限 `0600`）。

## `agents.toml` 三级表级覆盖

按以下顺序合并覆盖（后者字段覆盖前者）：

1. 编译期内置根目录 `agents.toml`
2. `<data_dir>/agents.toml`（若存在）
3. `EUCLI_AGENT_SCHEDULER_AGENTS_FILE` 指定文件（若已配置且存在）

## HTTP / SSE 接口边界

- 健康检查：`GET /health`
- Agent 探测：`GET /v1/agents`
- 会话与回合控制：`/v1/sessions`（创建、列表、详情、提交提示词、取消、停止/清理）
- 权限审批：`POST /v1/sessions/{id}/permissions/{req_id}`
- 事件查询与实时流：`GET /v1/sessions/{id}/events` 与 `GET /v1/sessions/{id}/stream`（SSE，支持 `?after_seq=` / `Last-Event-ID` 断点续传）

精确请求/响应字段定义以 `src/api.rs` 为准。

<!-- edm-dep: src/config.rs @ 34a722218ae6 -->
<!-- edm-dep: src/auth.rs @ 34a722218ae6 -->
<!-- edm-dep: src/api.rs @ f0613205b23d -->
<!-- edm-dep: agents.toml @ a499a0396a84 -->
