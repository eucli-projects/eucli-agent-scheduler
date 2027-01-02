# eucli-agent-scheduler

基于 Rust 与自研中央插件协议的轻量多 Agent 调度服务器与配套命令行客户端 `eucli-as`（MIT 开源，FastWindow v5 `service-app`，双二进制物理拆离、零外部运行服务依赖）。

**职责边界**
- **微内核调度中心**：核心服务器彻底不内置具体 Agent 或第三方协议（如 ACP、各家私有 CLI/SDK），仅通过标准化的子进程管道中央插件协议托管外部独立插件，统一负责无人工并发上限的会话生命周期、多密钥 RBAC 分权与资源隔离、声明式 JSON 工作流 DAG 调度、历史恢复、多模态图片附件、运行中插话、权限审批、表单提问、SQLite WAL 持久化、SSE 断点续传与静态插件商店激活流水线。
- **解耦薄客户端**：`eucli-as` 为独立单二进制客户端，仅通过显式配置的 HTTP/SSE 契约调用服务端，绝不读取服务端本机文件，也不在后台拉起服务端进程。
- **明确不负责**：容器沙盒、终端抓屏或代管外部 Agent 自身运行时安装；具体 Agent 的适配、怪癖与协议翻译全部下沉至独立零共享的外部插件。

## 导航

### 一、产品与开发文档

| 文档 | 干嘛的 | 什么时候必读 |
| --- | --- | --- |
| [中央插件协议规范](docs/plugin-protocol.md) | 独立进程插件清单、托管策略、前置数据迁移与 NDJSON 控制通道唯一契约 | 开发、调试外部 Agent 适配插件或核对中央协议消息时 |
| [插件商店与激活流水线](docs/plugin-store.md) | 离线 ZIP 导入、静态 JSON 索引直读校验、原子切换与崩溃回滚规则 | 接入插件商店索引、排查安装/更新回滚或导入校验时 |
| [服务端说明](docs/server.md) | FastWindow `service-app` 托管身份、配置优先级、主/子多密钥 RBAC 鉴权、无人工并发上限与全量 HTTP/SSE 接口 | 部署、配置、签发子密钥或通过 REST/SSE 接入调度服务端时 |
| [声明式 JSON 工作流](docs/workflows.md) | 声明式 DAG 模型、Agent/程序两类节点、可选中英文 `{{占位符}}`、默认拦截与白名单、强校验及工作流 HTTP/SSE 路由 | 编排多节点 Agent 与本机程序流水线或排查工作流校验/占位符规则时 |
| [客户端 CLI (`eucli-as`)](docs/cli.md) | 纯显式连接配置、JSON/NDJSON 输出约定、`guide` 指南与密钥/插件/会话/工作流命令分组 | 使用脚本或 AI 通过 `eucli-as` 管理密钥、插件、会话与工作流时 |
| [数据存储与版本化迁移](docs/data-migration.md) | SQLite WAL 架构版本检查、旧版自动备份迁移（`v1 → v2 → v3`）与插件数据自治边界 | 升级既有数据目录或演进本体持久化结构时 |
| [构建与测试](docs/development.md) | 双二进制编译、统一测试与治理门禁及三平台云端 CI 入口 | 本地编译、调试或验证代码改动时 |
| [启动配置 (`launch/`)](launch/README.md) | 同机多实例隔离标识、数据目录与监听端口配置 | 本机多分支或同时运行多份服务端实例时 |

### 二、开发工具与治理底座（[开发工具总索引](.dev-tools/README.md)）

| 模块 / 工具 | 干嘛的 | 什么时候翻阅 |
| --- | --- | --- |
| [共享支撑底座 (`common/`)](.dev-tools/common/README.md) | 零依赖公共支撑：自隔离会话、进程树回收、哨兵目录、零污染守卫、造数引擎、CI 路由与预览原语 | 扩展新验证原子、接入业务造数主题或编写隔离实机工具时 |
| [跨平台动作执行器 (`run-actions`)](.dev-tools/cmd/run-actions/README.md) | 读取 `eucli-run.json` 顺序编排薄封装动作，防循环依赖并跨平台透传退出码 | 维护组合验证入口或排查动作串行调度时 |
| [云端 CI 路由器 (`ci-route`)](.dev-tools/cmd/ci-route/README.md) | 将 `verify-all` / `verify-instances` 默认路由到 GitHub Actions 云端 CI（跑完自动归档日志）并保留 `*-local` 兜底 | 调整云端验证路由、排查未推送拦截或离线兜底时 |
| [云端日志滚动档案 (`ci-logs`)](.dev-tools/cmd/ci-logs/README.md) | 增量拉取最近 100 次云端测试与发版完整日志、作业耗时与汇总索引，自适应单仓/多分支空间落点并自带局部忽略 | 定期复盘云端耗时瓶颈、偶发抖动与历史失败根因时 |
| [测试数据生成器 (`eucli-testdata`)](.dev-tools/cmd/eucli-testdata/README.md) | **推荐日常开发与排障首选**：测试数据即代码（必备基底 + 主题原子 + 预设 + 冻结故障样本），外部目录注入与安全回收 | 日常开发、联调、压测、复现缺陷生成隔离数据或扩展业务主题时 |

### 三、独立验证原子

| 验证原子 | 干嘛的 | 覆盖边界 |
| --- | --- | --- |
| [静态文档体检 (`verify-doc-check`)](.dev-tools/cmd/verify-doc-check/README.md) | 封装无状态 `edm` 执行严格文档与一跳直达门禁 | 死链、野文档、一跳深度超限、依赖锚点与临时目录双项负向反证 |
| [静态密钥扫描 (`verify-secret-scan`)](.dev-tools/cmd/verify-secret-scan/README.md) | 封装 `gitleaks` 执行工作区/暂存区/全量历史脱敏扫描 | `.gitleaks.toml` 官方规则继承校验与运行时合成陷阱负向反证 |
| [静态代码检查 (`verify-static-lint`)](.dev-tools/cmd/verify-static-lint/README.md) | 统一执行 `gofmt`、`go vet` 与 `golangci-lint`（含配置核验与串行锁保护） | `.dev-tools` Go 模块的编译/类型/广义 Lint 规则门禁 |
| [单一事实源基线 (`verify-ssot`)](.dev-tools/cmd/verify-ssot/README.md) | 通用基线 + 模板提示：自动核对现存根清单版本一致性并输出单一事实源核查方向 | 多清单版本漂移/畸形清单拦截与 `template_baseline` 定制引导 |
| [多栈 Lint 配置基线 (`verify-lint-baseline`)](.dev-tools/cmd/verify-lint-baseline/README.md) | 通用基线 + 模板提示：递归扫描并核对 `Cargo.toml` 等严格 Lint 基线（`LINT-09`） | Rust Clippy 反敷衍与复杂度基线核验及定制引导 |
| [硬编码超时反模式基线 (`verify-timeout-baseline`)](.dev-tools/cmd/verify-timeout-baseline/README.md) | 通用基线 + 模板提示：全仓扫描非测试 Go 与 JS/TS 硬编码超时（`AP-01`） | 硬编码超时字面量拦截与跨语言超时定制引导 |
| [测试体系元自检 (`verify-test-system`)](.dev-tools/cmd/verify-test-system/README.md) | 校验仓库测试与治理体系自身是否遵守全部技术栈无关硬性规范 | 导入隔离、配置基线、`CI-01`/`CI-02`、单文件上限 `SIZE-01`、模板印记与洁净度 |
| [隔离与进程树自检 (`verify-isolation`)](.dev-tools/cmd/verify-isolation/README.md) | 以真实独立探针二进制验证多实例隔离与零污染契约 | 并发端口/数据隔离、锁与端口冲突拒绝、参数优先级、孙进程清零与零污染 |
| [测试数据基线与端到端验收 (`verify-testdata`)](.dev-tools/cmd/verify-testdata/README.md) | 通用基线 + 模板提示：校验 `eucli-testdata` 目录与全生命周期确定性契约，并提醒日常推荐用法及按仓接入业务主题 | `--static` 快速目录核验与模板提示接入 `verify-static`，全套确定性/防重追加/路径守卫/安全回收与零污染黑盒验收接入 `verify-instances-local` |
| [可复现构建验收 (`verify-repro-build`)](.dev-tools/cmd/verify-repro-build/README.md) | 双独立临时目录与独立缓存下核验产物逐字节一致 | Go 静态可复现编译、通用命令产物/归档差异定位与工作区零污染 |
| [性能基准验收 (`verify-benchmark`)](.dev-tools/cmd/verify-benchmark/README.md) | 预热加多轮采样的中位数/P95 性能门禁原子 | 内置自基准与外部命令基准、绝对阈值与基线 JSON 回归退化双重门禁 |

### 四、本仓按仓定制占位入口

| 占位入口 | 对应场景 | 处理方式 |
| --- | --- | --- |
| [功能正确性 (`verify-functional`)](.dev-tools/cmd/verify-functional/README.md) | 调度会话与协议契约、异常分支、历史回归与属性/模糊测试 | 运行查看指引；就地替换为真实验证 |
| [服务启动与鉴权 (`verify-service-auth`)](.dev-tools/cmd/verify-service-auth/README.md) | 调度服务端冷启动与 Bearer 鉴权访问隔离 | 运行查看指引；就地替换为真实验证 |
| [数据迁移与恢复 (`verify-data-migration`)](.dev-tools/cmd/verify-data-migration/README.md) | SQLite WAL、服务画像与客户端配置跨版本升级与故障恢复 | 运行查看指引；就地替换为真实验证 |
| [子进程安全与进程树 (`verify-subprocess-safety`)](.dev-tools/cmd/verify-subprocess-safety/README.md) | 外部插件子进程输出限流与整棵进程树清理 | 运行查看指引；就地替换为真实验证 |
| [安全策略判定 (`verify-security-policy`)](.dev-tools/cmd/verify-security-policy/README.md) | 权限审批策略与安全边界判定 | 运行查看指引；就地替换为真实验证 |
| [云端构建缓存互通 (`verify-build-cache`)](.dev-tools/cmd/verify-build-cache/README.md) | Rust Cargo 与 Go 工具链云端构建缓存策略核对 | 运行查看指引；就地落实后摘除占位 |
| [路径与文件名函数化归口 (`verify-path-centralization`)](.dev-tools/cmd/verify-path-centralization/README.md) | 服务端/客户端配置与数据路径收口（去硬拼接） | 运行查看指引；就地替换为真实验证 |

## 发布（Release）

- **FastWindow 服务端商店应用（默认云端发布）**：由根目录 `fw-app.json`（`type: "service-app"`，`versionSource: "Cargo.toml"`）声明身份，手动触发 [`.github/workflows/release-app.yml`](.github/workflows/release-app.yml)（调用 `eucli-projects/fast-window-release-workflows/.github/workflows/release-fw-app.yml@main`），发布至本仓 GitHub Releases 并自动更新 `eucli-projects/fast-window-plugins-download`：

  ```bash
  gh workflow run release-app.yml -f dry_run=true   # 预演（不上传、不写远端索引）
  gh workflow run release-app.yml                   # 正式发布
  ```

- **`eucli-as` 命令行客户端（默认云端发布）**：由 `.eucli-cli-release/eucli-cli.json`（`versionSource: "Cargo.toml"`）声明三平台产物，手动触发 [`.github/workflows/release-cli.yml`](.github/workflows/release-cli.yml)（调用 `eucli-projects/eucli-cli-release-workflows/.github/workflows/release-cli.yml@main`），发布至本仓 GitHub Releases 并自动更新 `eucli-projects/eucli-cli-release`：

  ```bash
  gh workflow run release-cli.yml -f dry_run=true   # 预演（不上传、不写远端索引）
  gh workflow run release-cli.yml                   # 正式发布
  ```

- **可选本地离线预演**：按需通过 `node <fast-window-release-workflows>/bin/fw-release.mjs app --core <release-workflows> ... --dry-run` 或 `node <eucli-cli-release-workflows>/bin/cli-release.mjs --core <release-workflows> ... --dry-run` 进行本地校验。
