> 归属：[开发工具总索引](../../README.md)

# `verify-secret-scan`：静态密钥扫描原子

基于仓根 `.gitleaks.toml` 封装 `gitleaks` 执行工作区（`dir`）、暂存区（`staged`）与全量提交历史（`git`）扫描，全程强制 `--redact` 脱敏并核验配置显式继承官方默认规则集。

## 读写与反证自测

- 按 `--gitleaks-bin > GITLEAKS_BIN > PATH` 定位扫描器，对源码仓纯只读。
- 自带隔离临时目录负向反证单测：运行时拼接高置信度合成陷阱凭据，使用仓根同一份 `.gitleaks.toml` 驱动真实 `gitleaks` 断言非零退出、命中规则且输出与报告均无明文泄露。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-secret-scan --help`。
