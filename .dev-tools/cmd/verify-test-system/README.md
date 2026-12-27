> 归属：[开发工具总索引](../../README.md)

# `verify-test-system`：测试与治理体系合规元自检原子

专门检查仓库自身的测试与治理体系是否遵守全部确定性硬规范，防止底座在下游演进或改造中退化走样。

## 覆盖维度

- 导入与物理隔离（产品禁引工具、`.dev-tools/` 与仓根 `tools/`/`plugins/` 同级子目录禁互引、工具禁引宿主内部包、编排器禁直引原子包）；
- 原子独立性、自测存在性、密钥脱敏、`edm` 三级定位与 `eucli-run.json` 分层路由；
- `.golangci.yml` v2（守护 Go `.dev-tools` 与仓内 Go 模块）、`.gitleaks.toml`、`.gitattributes`、`eucli-templates.json` 模板版本印记与 `.github/workflows/*.yml` 合规性（含 `CI-01` 并发组区分 `github.event_name`、`CI-02` 禁止功能分支 `push` 与 `pull_request` 双触发）；
- 跨语言单文件行数上限门禁 `SIZE-01`（生产代码 `<= 1000` 行、测试代码 `<= 1500` 行，自动跳过生成文件、非代码资产与构建缓存目录）；
- 文档一跳直达与命名隔离、零 AI 污染文件、零硬编码宿主机路径、零已提交数据库夹具与造数确定性约束。

> 注：技术栈边界受限的静态检查已拆分为平级「通用基线 + 模板提示」原子：`verify-lint-baseline`（多栈 Lint 配置 `LINT-09/10/11`）与 `verify-timeout-baseline`（防硬编码超时 `AP-01`）。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-test-system --help`；每条规则均配有隔离临时目录负向反证单测。
