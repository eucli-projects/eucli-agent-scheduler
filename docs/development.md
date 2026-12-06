> 归属：[文档总索引](README.md)

# 构建与测试

本仓库为单个 Rust Cargo 包（edition 2024，MSRV 与依赖以 `Cargo.toml` 为准），可独立编译服务端与客户端两个单二进制。

## 编译命令

```powershell
# 服务端
cargo build --locked --release --bin eucli-agent-scheduler

# 客户端 CLI（独立单二进制，不依赖运行中的服务端）
cargo build --locked --release --bin eucli-as
```

## 自动化测试

```powershell
cargo test --locked
```

<!-- edm-dep: Cargo.toml @ 63efe0343dbe -->
