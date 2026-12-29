> 归属：[仓库总入口](../README.md)

# 构建与测试

本仓库为单个 Rust Cargo 包（edition 2024，MSRV、依赖与严格 Clippy 基线以 `Cargo.toml` 为准），可独立编译服务端与客户端两个单二进制，并叠加 `eucli-test-base@0.8.0` 纯 Go 测试与代码治理底座（位于 `.dev-tools/`）。

## 编译命令

> Linux 编译前需安装 OpenSSL 开发头与 `pkg-config`（Debian/Ubuntu：`sudo apt-get install -y libssl-dev pkg-config`）。

```bash
# 服务端
cargo build --locked --release --bin eucli-agent-scheduler

# 客户端 CLI（独立单二进制，不依赖运行中的服务端）
cargo build --locked --release --bin eucli-as
```

## 自动化测试、治理门禁与 CI

```bash
# 仅运行 Rust 格式、Clippy 与单测/集成测试
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked

# 运行统一快速验证（Rust 静态/单测 + .dev-tools 静态治理、元自检、密钥与文档门禁）
go -C .dev-tools run ./cmd/run-actions --root .. verify-fast

# 运行离线全量验收（含隔离探针、造数、可复现构建、基准与定制占位）
go -C .dev-tools run ./cmd/run-actions --root .. verify-all-local
```

仓库通过 [`.github/workflows/ci.yml`](../.github/workflows/ci.yml) 在 `windows-x86_64`、`linux-x86_64`、`linux-aarch64` 三平台上运行统一 `verify-all-local` 验收、Linux Go 竞态检测与双二进制发布构建，并上传各平台编译产物；纯文档改动则由 [`.github/workflows/doc-check.yml`](../.github/workflows/doc-check.yml) 独立守护；发版由手动触发的 [`.github/workflows/release-app.yml`](../.github/workflows/release-app.yml)（FastWindow `service-app`）与 [`.github/workflows/release-cli.yml`](../.github/workflows/release-cli.yml)（`eucli-as` 三平台 CLI）分别委托云端领域发布工作流完成。也可通过根目录 `eucli-run.json` 登记的 `verify-all`（默认经 `ci-route` 路由至云端 CI）、`ci-status` / `ci-watch` 查看云端 CI 状态。

<!-- edm-dep: Cargo.toml @ 60fa535c3f7f -->
