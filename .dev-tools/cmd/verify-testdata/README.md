> 归属：[开发工具总索引](../../README.md)

# `verify-testdata`：测试数据生成器端到端验收原子

在系统临时沙箱中黑盒驱动 `eucli-testdata`，核验同种子双次生成逐字节 SHA-256 确定性、防重增量追加不破坏旧批次、非法与受保护目标路径拒绝且零落盘、`clean` 标记守卫安全回收，以及运行前后源码树零污染。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-testdata --help`。
