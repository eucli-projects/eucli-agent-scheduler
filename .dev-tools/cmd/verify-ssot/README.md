> 归属：[开发工具总索引](../../README.md)

# `verify-ssot`：单一事实源通用基线与定制引导原子

采用「通用基线 + 高信息量模板提示」双形态：先自动核对仓库现存根清单的版本号一致性（覆盖 `eucli-templates.json`、`version.json`、`release.json`、`package.json`、`src-tauri/tauri.conf*.json`、`Cargo.toml`、`pyproject.toml`，不存在的文件自动跳过，畸形清单与版本漂移即时失败退出 `1`）；通用基线通过后输出五类单一事实源按仓核查方向（支持 `--json`），引导下游按本仓结构补齐专属校验并定型摘牌。
