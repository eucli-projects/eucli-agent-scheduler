> 归属：[开发工具总索引](../../README.md)

# `verify-static-lint`：Go 静态代码检查原子

针对 `.dev-tools` 及仓内 Go 模块顺序执行 `gofmt`、`go vet`、`golangci-lint config verify` 与 `golangci-lint run --allow-serial-runners`，守住编译类型与广义 Lint 规则基线。

## 读写与反证自测

- 按 `--golangci-lint-bin > GOLANGCI_LINT_BIN > PATH` 定位检查器，对源码仓纯只读。
- 自带隔离临时目录负向反证单测：构造违规样本验证 `forbidigo`（禁裸 `time.Sleep`）与基线规则确实红灯拦截。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-static-lint --help`。
