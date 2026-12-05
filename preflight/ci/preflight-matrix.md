# Grain 双平台 CI 骨架（P0 前置）

当前仓库还没有 Grain Rust 工程；本文件定义 CI 应有的**矩阵与门禁**，等 workspace/Cargo.toml 落地后把 `working-directory` 指向它即可。

## 矩阵

| Job | Runner | Target | 说明 |
|---|---|---|---|
| `windows-native` | `windows-2025`（或 windows-11） | `x86_64-pc-windows-gnu`（或 msvc） | 原生构建 + `cargo test` + e2e；安装 mingw-w64 或 VS Build Tools |
| `windows-cross-smoke` | `ubuntu-22.04` | `x86_64-pc-windows-gnu` | `apt install mingw-w64`；交叉产物冒烟（不能替代原生） |
| `linux-gnu` | `ubuntu-22.04` | `x86_64-unknown-linux-gnu` | 全量单元/集成/e2e（数据目录必须在 ext4，不能在 `/mnt`） |
| `linux-musl` | `ubuntu-22.04` | `x86_64-unknown-linux-musl` | `apt install musl-tools`；静态产物冒烟 |

## 门禁

```bash
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo build --release --locked
# 之后按 P0 验收补：MCP e2e、崩溃注入、platform probes、bench
```

## 本地冒烟

- Windows（pwsh 7）：`pwsh -File preflight/ci/windows-smoke.ps1`
- Linux（WSL 或 Ubuntu）：`bash preflight/ci/linux-smoke.sh`

两个脚本只检查工具链/三目标/最小程序，不触碰用户数据。
