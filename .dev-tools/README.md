> 归属：[仓库总入口](../README.md)

# `.dev-tools`：开发工具、分支适配器与治理隔离区

本目录存放仓库级长期开发工具、分支适配器配置与独立纯标准库 Go 测试治理底座（零第三方依赖），与 Rust 产品源码及正式发版链路物理隔离。同级 `cmd/*` 工具禁止互相导入，公共能力沉淀在 [common/](common/README.md)。

## 分支适配器

- `adapter.toml`（契约 4）：供 `eucli-cf` 在开分支时读取，按模板 `launch/launch.example.json` 渲染生成当前分支专用的 `launch/launch.local.json`（不进 Git）。配置项语义见 [launch/README.md](../launch/README.md)。

## 底座模块与核心验证原子

| 模块 / 命令 | 干嘛的 | 什么时候用 |
| --- | --- | --- |
| [common/](common/README.md) | 零依赖公共底座（自隔离、进程树、造数引擎、CI 路由、动作调度与预览原语） | 新增或扩展验证原子与业务造数主题时 |
| [cmd/run-actions/](cmd/run-actions/README.md) | 跨平台读取 `eucli-run.json` 顺序编排薄封装动作 | 本地或云端 CI 触发组合验证入口时 |
| [cmd/ci-route/](cmd/ci-route/README.md) | 将重型验证默认路由到云端 CI（结束后自动归档日志）并保留离线本地兜底 | 触发 `verify-all` / `verify-instances` 时 |
| [cmd/ci-logs/](cmd/ci-logs/README.md) | 云端测试与发版运行日志本机 100 次滚动归档工具（`ci-logs-sync`） | 增量补拉最近 100 次云端日志与汇总索引用于定期复盘时 |
| [cmd/eucli-testdata/](cmd/eucli-testdata/README.md) | **推荐日常开发与排障使用**：测试数据即代码命令行工具（`list` / `generate` / `clean`） | 日常开发、联调、压测与复现缺陷外部目录注入隔离数据时 |
| [cmd/verify-doc-check/](cmd/verify-doc-check/README.md) | `edm` 严格一跳文档体检原子与双项负向反证 | 验证文档树零死链与一跳直达时 |
| [cmd/verify-secret-scan/](cmd/verify-secret-scan/README.md) | `gitleaks` 三模式脱敏密钥扫描原子与陷阱反证 | 验证工作区、暂存区与全历史零凭据泄露时 |
| [cmd/verify-static-lint/](cmd/verify-static-lint/README.md) | `gofmt` + `go vet` + `golangci-lint` 静态代码检查原子 | 验证 `.dev-tools` 编译、类型与广义 Lint 基线时 |
| [cmd/verify-ssot/](cmd/verify-ssot/README.md) | 跨清单版本一致性通用基线与单一事实源按仓定制引导原子 | 校验 `Cargo.toml` 等清单版本单一事实源并核查跨边界一致性时 |
| [cmd/verify-lint-baseline/](cmd/verify-lint-baseline/README.md) | 递归多栈严格 Lint 配置基线（含 Rust `LINT-09`）与定制引导原子 | 核对 `Cargo.toml` 严格 Clippy 配置与扩展覆盖时 |
| [cmd/verify-timeout-baseline/](cmd/verify-timeout-baseline/README.md) | 全仓硬编码超时基线（`AP-01`）与定制引导原子 | 拦截裸写硬编码超时字面量并核查超时与活性管理时 |
| [cmd/verify-test-system/](cmd/verify-test-system/README.md) | 测试与治理体系合规元自检原子（含 `CI-01`/`CI-02` 与 `SIZE-01`） | 校验仓库测试体系自身是否遵守全部硬规范时 |
| [cmd/verify-isolation/](cmd/verify-isolation/README.md) | 自隔离会话、并发、锁/端口冲突与进程树清零验收原子 | 校验隔离底座与零污染承诺时 |
| [cmd/verify-testdata/](cmd/verify-testdata/README.md) | 造数目录与确定性/增量/守卫/回收验收及模板基线定制引导原子（含 `--static` 快检与 `--json`） | 校验测试数据生成器契约并在快检/全检中提醒接入真实业务造数主题时 |
| [cmd/verify-repro-build/](cmd/verify-repro-build/README.md) | 双目录独立缓存逐字节 SHA-256 可复现构建验收原子 | 校验构建参数可复现性与工作区零污染时 |
| [cmd/verify-benchmark/](cmd/verify-benchmark/README.md) | 预热多轮中位数/P95 与基线回归性能验收原子 | 验证绝对耗时上限或防止性能静默退化时 |

## 本仓保留的按仓定制占位入口

已裁剪不适用于纯 Rust 调度服务端/CLI 的占位（`verify-extension-install`、`verify-frontend-governance`、`verify-visual-tokens`），保留以下 7 颗与本仓业务形态匹配的占位入口，通过 `verify-placeholders` 接入 `verify-instances-local`（均支持 `--json`）：

| 占位入口 | 对应场景 |
| --- | --- |
| [cmd/verify-functional/](cmd/verify-functional/README.md) | 调度会话与协议功能正确性及属性/回归验证 |
| [cmd/verify-service-auth/](cmd/verify-service-auth/README.md) | 调度服务端冷启动与 Bearer 鉴权访问隔离 |
| [cmd/verify-data-migration/](cmd/verify-data-migration/README.md) | SQLite WAL、服务画像与客户端配置持久化迁移与恢复 |
| [cmd/verify-subprocess-safety/](cmd/verify-subprocess-safety/README.md) | ACP Agent 子进程输出限流与进程树安全终止 |
| [cmd/verify-security-policy/](cmd/verify-security-policy/README.md) | 权限审批策略与安全边界判定验证 |
| [cmd/verify-build-cache/](cmd/verify-build-cache/README.md) | Rust Cargo 与 Go 工具链云端构建缓存配置与互通 |
| [cmd/verify-path-centralization/](cmd/verify-path-centralization/README.md) | 服务端/客户端配置与数据路径函数化归口（去硬拼接） |

## 自测

```text
go -C .dev-tools test -count=1 ./...
```

<!-- edm-dep: .dev-tools/adapter.toml @ a9dd9f2776a9 -->
