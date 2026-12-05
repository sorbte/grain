#!/usr/bin/env bash
# Grain CI: Linux native toolchain + gnu/musl smoke (run in WSL or Ubuntu).
# With --full: also run the product workspace gates (fmt/clippy/test/release).
# Linux data directories must live on ext4; never use /mnt/* (drvfs).
set -euo pipefail
FULL=0
if [[ "${1:-}" == "--full" || "${FULL:-0}" == "1" ]]; then FULL=1; fi
WORK="$(mktemp -d /tmp/grain-linux-smoke-XXXX)"
trap 'rm -rf "$WORK"' EXIT

echo "rustc: $(rustc --version)"
echo "cargo: $(cargo --version)"
echo "host: $(rustc -vV | sed -n 's/^host: //p')"
echo "targets:"; rustup target list --installed 2>/dev/null || true

cat > "$WORK/hello.rs" <<'RS'
fn main() { println!("grain linux smoke ok"); }
RS

rustc -O "$WORK/hello.rs" -o "$WORK/hello-gnu"
"$WORK/hello-gnu"

if rustup target list --installed 2>/dev/null | grep -qx x86_64-unknown-linux-musl; then
  rustc --target x86_64-unknown-linux-musl -O "$WORK/hello.rs" -o "$WORK/hello-musl"
  "$WORK/hello-musl"
  file "$WORK/hello-musl" || true
else
  echo "SKIP musl: target not installed" >&2
fi

if [[ "$FULL" == "1" ]]; then
  ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
  # Refuse to run product tests from a drvfs mount: inotify/flock/SQLite are not reliable there.
  case "$ROOT" in
    /mnt/*) echo "ERROR: repo is on /mnt/* (drvfs); copy it to ext4 before running --full" >&2; exit 2 ;;
  esac
  cd "$ROOT"
  echo '=== cargo fmt --all --check ==='
  cargo fmt --all --check
  echo '=== cargo clippy --workspace --all-targets -- -D warnings ==='
  cargo clippy --workspace --all-targets -- -D warnings
  echo '=== cargo test --workspace --all-targets ==='
  cargo test --workspace --all-targets
  echo '=== cargo build --workspace --release --locked ==='
  cargo build --workspace --release --locked
fi

echo "linux-smoke: OK"
