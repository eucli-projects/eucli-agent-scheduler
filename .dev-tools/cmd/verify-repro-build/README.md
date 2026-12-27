> 归属：[开发工具总索引](../../README.md)

# `verify-repro-build`：构建可复现性验收原子

支持两种可复现构建验收模式，均在两处独立临时输出目录与独立缓存中双次执行并核验源码树零污染：

- **默认 Go 二进制模式**：以 `CGO_ENABLED=0 -trimpath -buildvcs=false -ldflags="-s -w -buildid="` 编译两次，核验产物 SHA-256 逐字节一致并运行健康探针。
- **通用命令模式（`--build-cmd` + `--output`）**：通过 `--out-dir-env`（默认 `EUCLI_REPRO_OUT_DIR`）向任意语言构建命令注入两处隔离输出目录，校验常规文件或 `.zip`/`.tar.gz` 归档的流式 SHA-256，漂移时输出归档逐项内容、元数据、顺序及容器头差异。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-repro-build --help`。
