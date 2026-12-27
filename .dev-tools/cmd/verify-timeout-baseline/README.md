> 归属：[开发工具总索引](../../README.md)

# `verify-timeout-baseline`：防一刀切硬编码超时通用基线与定制引导原子

采用「通用基线 + 高信息量模板提示」双形态：无需根 `tsconfig.json` 前置条件，直接全仓扫描非测试 Go 与 JS/TS 源码中的一刀切硬编码超时字面量（`AP-01`：`http.Client.Timeout`、`context.WithTimeout`、`context.WithTimeoutCause` 与 `AbortSignal.timeout`，发现违规即时失败退出 `1`）；通用基线通过后输出跨语言超时拦截、分级命名预算与长任务活性管理核查方向（支持 `--json`），引导下游按本仓实际技术栈补齐专属检查并定型摘牌。
