#!/bin/bash
# 编译 macOS 输入注入辅助进程（Swift → binaries/p2ps-injector-<target>）。
# 供 tauri 的 beforeDevCommand / beforeBuildCommand 调用；只需 Command Line Tools。
# 源码 vendor 自 p2p-screen fecfcddbe948f0df4b9a264308f57700ff1dbeb3（native/injector），
# 协议与行为与上游保持一致（PROTOCOL.md 的注入部分）。
set -euo pipefail
cd "$(dirname "$0")/.."

# 只有 macOS 包带注入器（externalBin 写在 tauri.macos.conf.json 里）。
# Linux / Windows 的 CI 上没有 swiftc，也没有这个 sidecar：直接跳过。
if [ "$(uname -s)" != "Darwin" ]; then
  echo "非 macOS：跳过 p2ps-injector（只有 macOS 包带注入器）"
  exit 0
fi

# Tauri 在 beforeBuildCommand 里给出正在构建的目标三元组（交叉编 x86_64 包时
# 与宿主不同）；单独跑脚本时退回 rustc 的宿主三元组。
TRIPLE="${TAURI_ENV_TARGET_TRIPLE:-$(rustc -vV | awk '/^host:/{print $2}')}"
OUT="binaries/p2ps-injector-$TRIPLE"
SRC="native/injector/main.swift native/injector/Injector.swift native/injector/KeyMap.swift native/injector/SystemInfo.swift native/injector/Focus.swift"

# swiftc 的 -target：在 arm64 机器上交叉编 x86_64 包（CI 的 macos-latest）也能
# 产出对应架构的二进制。和 p2p-screen 的打包脚本用同一组部署目标（macOS 11）。
SWIFT_TARGET=""
case "$TRIPLE" in
  aarch64-apple-darwin) SWIFT_TARGET="arm64-apple-macos11.0" ;;
  x86_64-apple-darwin)  SWIFT_TARGET="x86_64-apple-macos11.0" ;;
esac
SWIFT_TARGET_ARGS=()
[ -n "$SWIFT_TARGET" ] && SWIFT_TARGET_ARGS=(-target "$SWIFT_TARGET")

mkdir -p binaries
# 源没变就不重编（beforeDevCommand 每次都会跑这里）。
if [ -f "$OUT" ] && [ -z "$(find $SRC "$0" -newer "$OUT" 2>/dev/null)" ]; then
  echo "injector 已是最新：$OUT"
  exit 0
fi
# shellcheck disable=SC2086
swiftc -O "${SWIFT_TARGET_ARGS[@]}" -o "$OUT" $SRC
echo "已编译 $OUT"
