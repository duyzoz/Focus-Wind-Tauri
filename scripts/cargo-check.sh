#!/usr/bin/env bash
# cargo check with the local sysroot (see README — the base image cannot
# apt-install the stock -dev packages, so pkg-config points at .sysroot/).
set -euo pipefail
cd "$(dirname "$0")/.."

SYSROOT="$PWD/.sysroot"
export PKG_CONFIG_SYSROOT_DIR="$SYSROOT"
export PKG_CONFIG_PATH="$SYSROOT/usr/lib/x86_64-linux-gnu/pkgconfig:$SYSROOT/usr/share/pkgconfig:$SYSROOT/usr/lib/pkgconfig"
export PATH="$HOME/.cargo/bin:$PATH"

exec cargo check --manifest-path src-tauri/Cargo.toml "$@"
