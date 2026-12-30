> 归属：[仓库总入口](../README.md)

# 客户端 CLI（`eucli-as`）

`eucli-as` 是与服务端同仓构建的独立单二进制薄客户端，面向脚本与 AI 编排调用。

**核心边界**
- **纯显式配置，零隐式扫描**：绝不读取或猜测任何服务端本地文件，绝不后台拉起服务端进程；`server` 与 `key` 均无内置默认值，缺失时直接以 `config_error`（退出码 `1`）快速失败（`ping` 无需密钥，`client` 与 `guide` 纯本地离线执行）。
- **结构化输出与退出码**：`--help` 与 `guide`（可选 `--json`）输出可读文档；流式监听命令（`session watch`、`workflow run --watch`、`workflow create --watch`、`workflow run-watch`）按行输出紧凑 NDJSON；其余命令向 `stdout` 输出恰好一个 JSON 文档，错误统一以结构化 JSON（含服务端返回的 `errors` 校验明细）写往 `stderr`。退出码约定：`0` 成功、`1` 参数/配置/网络/服务端错误、`2` 等待中的会话轮次或工作流运行失败/取消/超时。

## 连接与鉴权优先级

1. 命令行全局参数：`--server <URL>` / `--key <KEY>`
2. 环境变量：`EUCLI_AS_SERVER` / `EUCLI_AS_KEY`
3. 本地配置：`eucli-as client set server <URL>` / `eucli-as client set key <KEY>`（默认落位于 `%APPDATA%\eucli-as\config.json` 或 `$XDG_CONFIG_HOME/eucli-as/config.json`，可用 `--config` / `EUCLI_AS_CONFIG` 覆盖）

## 命令分组与帮助

- **连接、探活与指南**：`client`（`set / show / path`）· `ping` · `guide`（无参列主题目录，传主题按需读，涵盖 `overview / key / workflow / plugin / session`）
- **多密钥管理**：`key`（`create / list / get / revoke`）
- **声明式工作流**：`workflow` / `wf`（`create / replace / list / get / delete / validate / edit / node set-agent|set-program|remove / run / runs / run-get / run-cancel / run-watch`，详见 [声明式 JSON 工作流](workflows.md)）
- **插件与商店**：`plugin`（`list / show / enable / disable / config / import / install / update / cancel / install-state / remove`）· `store`（`list`）
- **会话与交互**：`session`（`new / list / show / update / resume / prompt / steer / cancel / stop / events / watch`）· `permission`（`approve / deny`）· `elicitation`（`submit / cancel`）

完整子命令参数与选项以 `eucli-as --help` 及各子命令 `--help` 为准，专题概念与实操范例执行 `eucli-as guide [TOPIC]`。
