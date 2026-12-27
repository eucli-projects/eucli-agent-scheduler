> 归属：[开发工具总索引](../../README.md)

# `verify-isolation`：自隔离与进程树安全验收原子

编译并运行隔离临时探针进程，黑盒验证 `common/localinst` 的五项硬不变量：同机双实例并发零串扰、同数据目录锁冲突拒绝、端口冲突显式拒绝、配置优先级与未命中目录零创建、停机后孙进程树彻底清零及哨兵主目录/源码树/空工作目录零污染。

## 调用方式

完整参数见 `go -C .dev-tools run ./cmd/verify-isolation --help`。
