> 归属：[开发工具总索引](../../README.md)

# `verify-lint-baseline`：多栈严格 Lint 配置通用基线与定制引导原子

采用「通用基线 + 高信息量模板提示」双形态：递归扫描仓库现存的 Rust（`Cargo.toml`，含多成员 Cargo workspace 继承不重复误报）、TypeScript（`tsconfig.json` 与对应 ESLint 配置）及 Python（`pyproject.toml`）严格 Lint 配置基线（`LINT-09` / `LINT-10` / `LINT-11`，不含对应语言的目录自动跳过，发现违规即时失败退出 `1`）；通用基线通过后输出多栈扩展与反偷懒门禁核查方向（支持 `--json`），引导下游按本仓实际技术栈补齐专属检查并定型摘牌。
