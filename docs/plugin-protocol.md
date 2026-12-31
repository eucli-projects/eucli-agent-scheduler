> 归属：[仓库总入口](../README.md)

# 中央插件协议规范（`protocolVersion = 1`）

本文档是 `eucli-agent-scheduler` 宿主与外部独立 Agent 适配插件之间的中央协议唯一事实源。调度核心不内置任何具体 Agent 或第三方协议（如 ACP、各家私有 CLI/SDK），所有外部适配逻辑与怪癖一律收敛到独立进程插件中。

---

## 一、定位与隔离边界

- **独立进程与零共享底座**：每个插件均为独立可执行程序（支持任意语言实现），与调度器核心及其他插件**零共享代码底座**。
- **单向协议契约**：控制通道固定使用 `protocolVersion = 1`；版本不一致在握手或帧解析阶段立即快速失败，不做静默兼容。
- **双层物理存储隔离**：
  - **程序与版本目录**：`<data_dir>/plugins/<plugin_id>/versions/<version>/` 与原子切换记录 `current.json`。
  - **自治数据目录**：`<data_dir>/plugins-data/<plugin_id>/`，宿主仅托管启停与覆盖配置 `state.json`，插件自身运行态数据落于 `runtime/`（作为 `--data-migration` 与 `hello.dataDirectory` 的作用根）。
- **故障隔离防坍塌**：单个插件清单损坏、版本不兼容或二进制缺失时，宿主将其隔离标记为 `unavailable` 并保留明确诊断原因，绝不影响启动或其他健康插件。

---

## 二、插件包清单与托管策略

插件包根目录必须包含 `manifest.json`、`config.json` 与对应目标平台的二进制文件（路径严格受限于插件根目录内，禁止绝对路径与 `..` 穿越）：

- **清单关键字段（`manifest.json`）**：`protocolVersion`（`1`）、`id`（`^[a-z0-9][a-z0-9._-]{0,63}$`）、`name`、`description`、`version`（SemVer）、`schedulerCompatibility`（逗号分隔的 SemVer 兼容范围，如 `>=0.2.0, <1.0.0`）、`hosting`、`binaries`（按 `os` / `arch` 声明）、`capabilities`、可选 `configSchema`。
- **能力声明位（`capabilities`）**：`resume`（历史会话恢复）、`multimodalImage`（多模态图片输入）、`steering`（运行中插话）、`elicitation`（表单提问）、`configOptions`（动态选项）、`commands`、`plan`、`usage`。宿主在派发对应操作前严格校验能力位，未声明一律快速失败。
- **托管策略（`hosting`）**：
  - `resident: true` + `start: "boot"`：随服务端启动立即拉起常驻进程，异常退出按 `restart`（`on-failure` / `never`）处理。
  - `resident: true` + `start: "lazy"`：首次会话或探测调用时按需拉起并复用常驻进程。
  - `resident: false`（仅允许 `start: "lazy"`）：每次会话独立拉起短进程，会话结束后优雅停机回收。
  - `stopTimeoutMs`（`1..=60000`）：优雅停机等待上限，超时强杀。

---

## 三、前置数据迁移（`--data-migration`）

在插件激活切换前以及拉起进程前，宿主以独立短进程执行：

```text
<plugin-binary> --data-migration <plugin-data-dir>
```

插件须在标准输出返回单行 JSON：`{"status":"success","migrationState":"data-unchanged"|"migrated","error":null}`。非零退出码、非法 JSON、`status != "success"` 或 `migrationState` 为 `recovered`/未知值时，一律阻断激活与启动。

---

## 四、stdio 按行 JSON 控制通道（NDJSON）

宿主独占插件子进程的 `stdin` 与 `stdout`（人类可读日志必须输出至 `stderr`）。每行承载一条完整 JSON 信封，禁止内嵌裸换行符，且始终携带 `protocolVersion: 1` 与 `type`：

### 1. 生命周期与探活

| 方向 | `type` | 职责 |
| --- | --- | --- |
| 宿主 → 插件 | `hello` | 启动首包：下发 `pluginId`、`hostVersion`、`dataDirectory` 与校验合并后的 `pluginConfig` |
| 插件 → 宿主 | `ready` | 握手应答：回传 `pluginId`、生效 `capabilities` 与可选默认 `options` 目录 |
| 宿主 ↔ 插件 | `ping` / `pong` | 周期存活心跳（携带递增 `sequence`），超时判死并触发故障隔离/重启 |
| 宿主 → 插件 | `stop` | 优雅停机；插件回传 `stopped` 后退出，超时由宿主强杀 |
| 插件 → 宿主 | `processes_updated` | 增量推送插件当前托管的底层 Agent 进程清单（区分 `shared` / `session` 进程、PID、命令、工作目录与关联会话） |
| 宿主 ↔ 插件 | `process_stop` / `process_stopped` | 由操作者定点停止指定 `processId` 的受管子进程，插件回报停止结果或错误 |

### 2. 会话、多模态、插话与交互

| 方向 | `type` | 职责 |
| --- | --- | --- |
| 宿主 ↔ 插件 | `session_options` / `session_options_result` | 按工作目录动态查询可用选项目录（模型、推理强度、模式与插件自定义项） |
| 宿主 ↔ 插件 | `session_open` / `session_opened` | 新建（`mode: "new"`）或恢复历史会话（`mode: "resume"` + `externalSessionId`），透传 `options`、`env` 与权限策略 |
| 宿主 ↔ 插件 | `session_update` / `session_updated` | 活跃会话运行期热更新 `options` 与可选 `permissionPolicy`，回传生效 `appliedOptions`、刷新后 `options` 目录或失败 `error` |
| 宿主 ↔ 插件 | `session_close` / `session_closed` | 释放单会话句柄，不销毁插件侧持久化历史 |
| 宿主 → 插件 | `prompt` | 提交结构化内容块（`text`、`image` Base64 与 `resource`）；回合流式推进期间不设短总超时，结束后由插件回报 `turn_completed` |
| 宿主 ↔ 插件 | `steer` / `steer_ack` | 运行中插话（需 `capabilities.steering == true`），回报 `injected` / `queued` / `rejected` |
| 宿主 → 插件 | `cancel` | 中断运行中回合或指定请求 |
| 插件 → 宿主 | `event` | 结构化流式事件（文本/思考增量、工具启停与输出、计划、用量、选项变更、通知与错误） |
| 插件 ↔ 宿主 | `permission_request` / `permission_response` | 危险操作权限审批往返（受会话权限策略与超时约束） |
| 插件 ↔ 宿主 | `elicitation_request` / `elicitation_response` | 结构化表单提问与用户提交/取消（受表单字段校验与超时约束） |

精确线格式类型定义以 `src/plugin/protocol.rs` 与 `src/plugin/manifest.rs` 为唯一代码事实源。
