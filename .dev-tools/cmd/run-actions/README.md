> 归属：[开发工具总索引](../../README.md)

# `run-actions`：跨平台统一动作执行器

按动作名读取仓库根 [eucli-run.json](../../../eucli-run.json) 并支持顺序或有界并行执行，消除平台专属脚本分叉，支持任意层级的薄封装自由叠层。

## 定位与禁区

- **负责**：解析字符串与对象形态的动作条目、启动前预检未知动作与循环引用、支持顺序执行或 `--parallel` / `--max-jobs` 有界并发（独立缓冲输出防日志交错、任一失败立即终止全部兄弟子进程树并原样透传首个非零退出码）。
- **绝不负责**：直接导入或耦合任何 `verify-*` 验证原子代码包，也不在调度器内夹带业务验证逻辑。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/run-actions --help`；常用入口：

```text
go -C .dev-tools run ./cmd/run-actions --root .. --list
go -C .dev-tools run ./cmd/run-actions --root .. verify-fast
go -C .dev-tools run ./cmd/run-actions --root .. --parallel --max-jobs 4 atom-doc-check atom-secret-scan
```
