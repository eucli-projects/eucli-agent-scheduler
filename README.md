# eucli-agent-scheduler

基于 Rust + ACP（Agent Client Protocol）的轻量 Agent 调度服务器，专注进程与会话生命周期管理、实时进度流查询与权限审批控制。

## 设计原则

- **纯 ACP 主线**：基于 `agent-client-protocol` 官方 Rust SDK，结构化 JSON-RPC 通信，不引入沙盒与终端抓屏。
- **MIT 开源**：代码克制简洁，便于长期自主维护。
- **多实例隔离**：支持通过环境变量/参数注入监听端口、数据目录与实例身份后缀，非法身份后缀拒绝启动，符合 `eucli-cf`（`contract = 3`）规范。

## 开发与验证

在 `eucli-cf` 开发空间内按标准工作流使用：

- `eucli-cf instance start` / `eucli-cf instance stop`：启停隔离调试实例（健康检查端点 `GET /health`）
- `eucli-cf verify`：执行正式构建、运行中实例冒烟检查与单元测试

