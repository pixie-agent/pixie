#!/bin/bash
# 编译 macOS 输入注入辅助进程（Swift → binaries/p2ps-injector-<target>）。
# 供 tauri 的 beforeDevCommand / beforeBuildCommand 调用；只需 Command Line Tools。
# 源码 vendor 自 p2p-screen fecfcddbe948f0df4b9a264308f57700ff1dbeb3（native/injector），
# 协议与行为与上游保持一致（PROTOCOL.md 的注入部分）。
set -euo pipefail
cd "$(dirname "$0")/.."

TRIPLE="$(rustc -vV | awk '/^host:/{print $2}')"
OUT="binaries/p2ps-injector-$TRIPLE"
SRC="native/injector/main.swift native/injector/Injector.swift native/injector/KeyMap.swift native/injector/SystemInfo.swift native/injector/Focus.swift"

mkdir -p binaries
# 源没变就不重编（beforeDevCommand 每次都会跑这里）。
if [ -f "$OUT" ] && [ -z "$(find $SRC -newer "$OUT" 2>/dev/null)" ]; then
  echo "injector 已是最新：$OUT"
  exit 0
fi
# shellcheck disable=SC2086
swiftc -O -o "$OUT" $SRC
echo "已编译 $OUT"
