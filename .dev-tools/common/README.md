> 归属：[开发工具总索引](../README.md)

# `common/`：零依赖共享支撑底座

本目录存放 `.dev-tools/cmd/*` 共用的纯标准库 Go 基础包；仅允许 `.dev-tools/` 内部导入，严禁产品源码依赖。

## 包职责划分

| 子包 | 职责 |
| --- | --- |
| `toolutil` | `CLI > ENV > PATH` 外部工具定位、跨平台规范路径与 Windows 8.3/重解析点校验、原子落盘、流式 SHA-256、结构化诊断与排序、跨原子共享源码扫描与注释剥离辅助、超时错误类型、占位验证入口执行器（支持编号核查清单 `Checklist`）与通用基线模板提示原语（`BaselineNoticeSpec` / `PrintBaselineNotice`） |
| `localinst` | 隔离会话、按环境变量拆分哨兵目录、同时多端口预占与冲突占坑、跨平台整棵进程树终止（Windows JobObject + `taskkill /T /F` / Unix 进程组）、受控截断与行级限流、活动看门狗超时、工作区与禁止目录前后快照比对、预热多轮中位数/P95 及基线回归比对辅助（`BaselineSpec` / `CompareBaseline`） |
| `testdatagen` | 可插拔三层造数引擎（必备基底 + 主题原子 + 预设 + 冻结故障样本）、确定性 PCG 随机数与固定时钟、标记清单生命周期（全新/防重追加/重置/清理与失败回滚）、全量受保护路径守卫与目录指纹比对 |
| `ciroute` | 可注入测试的云端 CI 路由器（递归守卫、脏工作区/游离 HEAD/远端 SHA 核验、防重复派发等待、历史结果复用、重跑排除集、低频轮询与失败日志尾部摘录） |
| `actionrunner` | `eucli-run.json` 解析、环境变量调用栈防环与深度上限守卫、跨平台外壳执行与进程树取消联动 |
| `preview` | 可复用本地隔离预览原语（单行就绪 JSON 协议、原子 `ready-file` 写入、`stdin` EOF/`stop` 与系统信号监听、环境黑名单过滤） |
