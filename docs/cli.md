> 归属：[仓库总入口](../README.md)

# 客户端 CLI（`eucli-as`）

`eucli-as` 是与服务端同仓构建的独立单二进制客户端，面向脚本与 AI 调用。

**核心边界**
- **纯显式配置，零隐式扫描**：绝不读取或猜测任何服务端本地文件；`server` 与 `key` 均无内置默认值，缺失时直接以 `config_error`（退出码 `1`）快速失败（仅 `ping` 无需密钥）。
- **结构化输出**：除 `watch` 按行输出紧凑 NDJSON 外，其余命令均向 `stdout` 输出恰好一个 JSON 文档。

## 连接与鉴权优先级

1. 命令行全局参数：`--server <URL>` / `--key <KEY>`
2. 环境变量：`EUCLI_AS_SERVER` / `EUCLI_AS_KEY`
3. 本地配置：`eucli-as client set server <URL>` / `eucli-as client set key <KEY>`（默认落位于 `%APPDATA%\eucli-as\config.json` 或 `$XDG_CONFIG_HOME/eucli-as/config.json`，可用 `--config` / `EUCLI_AS_CONFIG` 覆盖）

## 命令分组与帮助

主要命令分组：`client` · `ping` · `agents` · `session`（`new / list / show / prompt / cancel / stop / events / watch`）· `permission`。  
完整子命令参数与选项以 `eucli-as --help` 及各子命令 `--help` 为准。

<!-- edm-dep: src/cli/mod.rs @ 63efe0343dbe -->
