> 归属：[仓库总入口](../README.md)

# 构建与测试

本仓库为单个 Rust Cargo 包（edition 2024，MSRV 与依赖以 `Cargo.toml` 为准），可独立编译服务端与客户端两个单二进制。

## 编译命令

> Linux 编译前需安装 OpenSSL 开发头与 `pkg-config`（Debian/Ubuntu：`sudo apt-get install -y libssl-dev pkg-config`）。

```bash
# 服务端
cargo build --locked --release --bin eucli-agent-scheduler

# 客户端 CLI（独立单二进制，不依赖运行中的服务端）
cargo build --locked --release --bin eucli-as
```

## 自动化测试与 CI

```bash
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

仓库通过 [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) 在 `windows-x86_64`、`linux-x86_64`、`linux-aarch64` 三平台上运行相同的格式、Clippy、全量测试与双二进制发布构建，并上传各平台编译产物。也可通过根目录 `eucli-run.json` 登记的 `ci-status` / `ci-watch`（30 秒安全间隔）查看云端 CI 状态。

<!-- edm-dep: Cargo.toml @ 63efe0343dbe -->
