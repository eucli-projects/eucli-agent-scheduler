# eucli-agent-scheduler

基于 Rust + ACP（[Agent Client Protocol](https://agentclientprotocol.com/)）的轻量纯 ACP Agent 调度服务器与配套命令行客户端 `eucli-as`（MIT 开源，单二进制零外部服务依赖）。

**职责边界**
- 负责：以纯 ACP 结构化 JSON-RPC 2.0（stdio）管理子进程与会话生命周期，通过 SQLite WAL 持久化事件流并提供 SSE 断点续传与权限审批控制；配套提供纯显式配置、JSON 输出的客户端 `eucli-as`。
- 不负责：终端抓屏、容器沙盒或代管外部 Agent 二进制安装；`eucli-as` 与服务端完全解耦，绝不读取服务端配置文件。

## 导航

| 文档 | 干嘛的 | 什么时候必读 |
| --- | --- | --- |
| [服务端说明](docs/server.md) | 环境变量优先级、Bearer 鉴权与密钥画像、`agents.toml` 三级覆盖与 HTTP/SSE 接口边界 | 部署、配置或接入调度服务端 API 时 |
| [客户端 CLI (`eucli-as`)](docs/cli.md) | 纯显式连接配置优先级、JSON/NDJSON 输出约定与命令入口 | 使用脚本或 AI 通过 `eucli-as` 调度会话时 |
| [构建与测试](docs/development.md) | 服务端与客户端编译命令、本地校验及云端 CI 入口 | 本地编译、调试或验证代码改动时 |
| [启动配置 (`launch/`)](launch/README.md) | 同机多实例隔离标识、数据目录与监听端口配置 | 本机多分支或同时运行多份服务端实例时 |
| [开发工具 (`.dev-tools/`)](.dev-tools/README.md) | 仓内分支适配器配置说明 | 调整开分支自动生成规则时 |
