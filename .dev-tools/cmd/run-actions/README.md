> 归属：[开发工具总索引](../../README.md)

# `run-actions`：跨平台统一动作执行器

按动作名读取仓库根 [eucli-run.json](../../../eucli-run.json) 并顺序执行，消除平台专属脚本分叉，支持任意层级的薄封装自由叠层。

## 定位与禁区

- **负责**：解析字符串与对象形态的动作条目、跨平台执行命令并原样透传首个非零退出码、通过 `EUCLI_RUN_ACTION_STACK` 拦截循环引用与超深嵌套、超时或取消时终止整棵子进程树。
- **绝不负责**：直接导入或耦合任何 `verify-*` 验证原子代码包，也不在调度器内夹带业务验证逻辑。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/run-actions --help`；常用入口：

```text
go -C .dev-tools run ./cmd/run-actions --root .. --list
go -C .dev-tools run ./cmd/run-actions --root .. verify-fast
```
