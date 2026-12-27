> 归属：[开发工具总索引](../../README.md)

# `verify-benchmark`：性能基准验证原子

基于 `common/localinst` 的预热 + 多轮采样统计（中位数与 P95），将连续耗时指标收敛为确定性的通过/失败门禁，防止单次抖动误判或长期性能静默退化。

## 工作模式与能力

- **内置确定性自基准（默认）**：未传 `--cmd` 时，在隔离临时目录内对核心文件指纹与受控缓冲执行预热加多轮采样，并核验源码树与哨兵目录零污染；
- **外部命令基准（`--cmd`）**：通过 `actionrunner.RunShell` 跨平台执行任意技术栈的基准命令，任一预热或采样轮次非零退出即快速失败；
- **双重门禁**：支持绝对耗时上限（`--max-median` / `--max-p95`）与基线回归比对（`--baseline` + `--max-regression`），并可通过 `--write-baseline` 原子落盘参考基线。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-benchmark --help`；支持 `--json` 结构化输出。
