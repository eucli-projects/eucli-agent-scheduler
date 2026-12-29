> 归属：[仓库总入口](../README.md)

# 声明式 JSON 工作流调度（Workflows）

`eucli-agent-scheduler` 内置面向自动化与脚本编排的声明式 JSON DAG 工作流引擎，支持将外部 Agent 插件会话与任意本机程序混编为有向无环图，以全量预检、严格占位符契约与实时 SSE 监控可靠执行。

## 核心模型与并发语义

- **有向无环图（DAG）**：工作流由唯一 `id` 标识的节点集合构成，通过 `depends_on` 声明上游依赖；拓扑就绪的节点立即并行扇出，**不设人为节点并发上限**。
- **按密钥归属隔离**：每个工作流及其运行记录持久化 `owner_key_id`；持有 `own_sessions` 作用域的客户端密钥仅可读写自身名下工作流与运行，主密钥与 `all_sessions` 密钥可跨归属管理。
- **全量导入与增量直编**：支持整份 JSON 声明导入（`POST`）或整表替换（`PUT`），亦支持通过 `PATCH` 原子微调名称、描述、白名单或按节点增改删（`add_nodes` / `update_nodes` / `upsert_nodes` / `remove_node_ids`），无需手工重写整个文件。
- **崩溃与取消收敛**：取消运行或删除工作流时，会同步中止在途 Agent 会话并回收在途程序节点的整棵子进程树；服务端重启后自动将上次异常残留的运行标记为 `failed`。

## 两类节点

| 节点类型 (`kind`) | 执行方式 | 关键字段与能力 |
| --- | --- | --- |
| **`agent`** | 托管已安装插件创建隔离会话并执行单轮提示 | `plugin_id`、`cwd`、`prompt`、可选多模态 `blocks`、`options`、`permission_policy`、`env`；输出取该轮最终助手文本 |
| **`program`** | 直接派生本机可执行程序/脚本进程 | `command`、`args`、`cwd`、可选 UTF-8 `stdin`、`env`；零退出码视为成功，输出取 `stdout` 全文，取消时跨平台终止整棵进程树 |

## 全局中英文 `{{名称}}` 占位符与白名单

- **显式注册（Opt-In）**：仅当节点声明 `register_output_as: "<名称>"` 时，其完成后的输出才会注册为全局占位符 `{{<名称>}}`；未声明者绝不隐式暴露。名称支持中文、英文、数字及常规符号（禁止空白与 `{` / `}`），工作流内不可重名。
- **严格祖先可达**：节点仅可引用其严格上游祖先（直接或传递依赖）所注册的占位符，禁止引用兄弟、下游或自身输出。
- **单遍非递归原样替换**：渲染器对 `prompt`、文本 `blocks`、`args`、`stdin` 与 `env` 值执行单遍左至右精确替换——原样贴入上游输出，不追加包装文本，也不对替换结果二次展开，避免上游文本意外包含 `{{...}}` 引发注入或连环替换。
- **默认拦截 + 白名单绕过**：任何未注册或语法畸形的 `{{...}}` 默认拦截报错（防止拼写错误静默放行）。若业务正文确需保留字面双花括号（如模板语法示例），可在工作流级或节点级 `literal_placeholder_allowlist` 中显式登记对应 token（写 `token` 或 `{{token}}` 均可）以原样透传。

## 运行前全量强校验

触发 `POST /v1/workflows/{id}/validate` 或启动运行 `POST /v1/workflows/{id}/runs` 前，引擎会在**单遍扫描内收集全部违规项**并一次性返回结构化 `errors` 数组，绝不带病起跑：

- **图与定义校验**：非空节点集、唯一非空节点 ID、无自依赖/未知依赖/环路、合法且不重复的占位符注册名与白名单项。
- **输入与占位符校验**：所有引用均已注册且位于严格上游祖先、无畸形 `{{...}}`；`program` 命令非空；`agent` 节点必须具备非空 `prompt` 或有效输入 `blocks`（且渲染占位符后仍不能为空，杜绝空输入起跑）。
- **运行态前置校验**：所有节点 `cwd` 必须存在且为目录；所有 `agent` 节点涉及的插件须已安装、已启用且处于 `ready` 状态，且调用方 API Key 允许使用该插件；若含图片 `blocks`，同步校验插件 `multimodalImage` 能力位。

## HTTP / SSE 路由

| 方法与路径 | 用途 |
| --- | --- |
| `POST /v1/workflows` · `GET /v1/workflows` | 创建声明式工作流 / 列出当前密钥可见的工作流 |
| `GET /v1/workflows/{id}` · `PUT /v1/workflows/{id}` | 查询工作流定义 / 整表替换定义 |
| `PATCH /v1/workflows/{id}` · `DELETE /v1/workflows/{id}` | 增量修补元数据、白名单与节点 / 删除工作流 |
| `POST /v1/workflows/{id}/validate` | 执行完整静态 + 运行态前置校验，返回 `{ valid, errors }` |
| `POST /v1/workflows/{id}/runs` · `GET /v1/workflows/{id}/runs` | 强校验并启动运行（失败返回 `400` / `403` 及 `errors`）/ 列出运行记录 |
| `GET /v1/workflow-runs/{run_id}` · `POST /v1/workflow-runs/{run_id}/cancel` | 查询运行及各节点明细与占位符快照 / 取消在途运行 |
| `GET /v1/workflow-runs/{run_id}/stream` | 实时 SSE 事件流（支持 `?after_seq=` 与 `Last-Event-ID` 断点续传） |

精确 JSON 结构、事件变体与错误码以 `src/workflow/model.rs`、`src/workflow/placeholder.rs`、`src/workflow/validator.rs` 与 `src/api/workflows.rs` 为准；命令行用法见 [客户端 CLI (`eucli-as`)](cli.md) 或执行 `eucli-as guide workflow`。
