#!/bin/bash
# 构建静态 libvpx.a（VP8 编解码库，libvpx-native-sys 链接它），产物进
# third_party/libvpx/{include,lib}（gitignore 的缓存目录），arm64 + x86_64
# 源码构建后 lipo 合并为 universal——路径与 cargo target 无关，两个 macOS
# target（aarch64/x86_64-apple-darwin）都链接同一份 .a。
#
# 触发方式（两处都接了）：
#   1) tauri 的 beforeDevCommand / beforeBuildCommand（与 build-injector.sh 并列）；
#   2) src-tauri/build.rs 兜底：绕过 tauri 直接 cargo build/test 时，产物缺失自动补建。
#
# 只在 macOS 需要：远程桌面宿主仅 macOS 走 VP8（webrtc.rs 的 HOST_VIDEO_MIME
# 按 cfg 分派），libvpx-native-sys 也只声明在 cfg(target_os = "macos") 下。
# x86_64 的汇编需要 nasm（brew install nasm；release.yml 已带这一步）——缺失时
# 明确报错，不做静默降级。
set -euo pipefail
# 固定 C locale：Apple bash 3.2 在 UTF-8 locale 下会把「$var」后面紧邻的多字节
# 字符（如全角括号）当作变量名的一部分，set -u 直接报 "arch（: unbound variable"
# 杀死脚本（GitHub runner 是 UTF-8 locale，本机无 locale 时复现不了）。
# 同时子进程（configure/make/clang）只输出 ASCII 日志，行为不受影响。
export LC_ALL=C
cd "$(dirname "$0")/.."

if [ "$(uname -s)" != "Darwin" ]; then
  echo "非 macOS：跳过 libvpx 静态库构建"
  exit 0
fi

# 固定版本 + 官方发布桶的 sha256。换版本时三处同步改：这里的 VERSION/SHA256、
# .cargo/config.toml 的 VPX_VERSION（决定用哪份预生成 FFI 绑定）。
LIBVPX_VERSION="1.15.0"
LIBVPX_SHA256="74360e13d4c42af1a9de82d99a4031437f44fe50b095abe9cd8431103d365f46"
# 网络受限时可用 LIBVPX_DOWNLOAD_URL 指向镜像（内容必须与 sha256 匹配）。
LIBVPX_URL="${LIBVPX_DOWNLOAD_URL:-https://storage.googleapis.com/downloads.webmproject.org/releases/webm/libvpx-${LIBVPX_VERSION}.tar.gz}"

ROOT="$(pwd)"
OUT_DIR="$ROOT/third_party/libvpx"
STATIC_A="$OUT_DIR/lib/libvpx.a"
MARKER="$OUT_DIR/VERSION"

# 已有合格产物就跳过（beforeDevCommand 每次都会跑这里）：
# .a 存在、版本一致、且确实是 universal 双架构。
valid_artifact() {
  [ -f "$STATIC_A" ] || return 1
  [ -f "$MARKER" ] && [ "$(cat "$MARKER")" = "$LIBVPX_VERSION" ] || return 1
  lipo -info "$STATIC_A" 2>/dev/null | grep -q x86_64 || return 1
  lipo -info "$STATIC_A" 2>/dev/null | grep -q arm64
}

if valid_artifact; then
  echo "libvpx 静态库已就绪：$STATIC_A"
  exit 0
fi

# 汇编器前置检查：x86_64 的 .asm 必须有 nasm 或 yasm，缺了就明确失败。
if ! command -v nasm >/dev/null 2>&1 && ! command -v yasm >/dev/null 2>&1; then
  echo "错误：构建 x86_64 libvpx 需要 nasm 或 yasm。" >&2
  echo "  本机安装：brew install nasm   （CI 的 release.yml 已带这一步）" >&2
  exit 1
fi

# 简单目录锁：tauri 流程里 beforeBuildCommand 与 cargo build 是先后关系，
# 只有同时手动跑两个 cargo 时才会竞争。
mkdir -p "$OUT_DIR"
LOCK="$OUT_DIR/.lock"
acquired=""
for _ in $(seq 1 120); do
  if mkdir "$LOCK" 2>/dev/null; then acquired=1; break; fi
  sleep 2
done
if [ -z "$acquired" ]; then
  echo "错误：拿不到构建锁 $LOCK —— 另一个构建在跑？确认卡死可 rm -rf $LOCK" >&2
  exit 1
fi

WORK=$(mktemp -d "$OUT_DIR/build.XXXXXX")
# EXIT trap 首行先取回退出码再清理：若清理命令本身成功，否则它会把脚本的
# 失败退出码覆盖成 0（v1.1.19 CI 上就因这个让 tauri 误以为脚本成功了）。
trap 'rc=$?; rm -rf "$WORK" 2>/dev/null; rmdir "$LOCK" 2>/dev/null; exit $rc' EXIT

echo "下载 libvpx $LIBVPX_VERSION ..."
curl -fSL --retry 3 -o "$WORK/src.tar.gz" "$LIBVPX_URL"
echo "$LIBVPX_SHA256  $WORK/src.tar.gz" | shasum -a 256 -c - >/dev/null
echo "sha256 校验通过"
SRC="$WORK/libvpx-$LIBVPX_VERSION"
tar -C "$WORK" -xzf "$WORK/src.tar.gz"

# 只开 VP8 编解码（宿主只需要 VP8 软编码），关掉示例/工具/文档减小体积。
# darwin2x 的 target 名让 configure 自己加 -arch；这里再显式给定 CC/CFLAGS
# 以覆盖宿主默认（CI 的 arm64 机器要交叉编出 x86_64 的 .a）。
# -mmacosx-version-min 对齐 tauri.conf.json 的 minimumSystemVersion（10.15），
# 否则 clang 用 SDK 默认值，会随 CI 的 SDK 版本漂移；arm64 上 clang 自动抬到 11.0。
MINVER="-mmacosx-version-min=10.15"
build_arch() {
  local arch=$1 vpx_target=$2
  echo "构建 $arch: --target=$vpx_target ..."
  mkdir -p "$WORK/b-$arch"
  (
    cd "$WORK/b-$arch"
    CC=clang CXX=clang++ CFLAGS="-arch $arch $MINVER" CXXFLAGS="-arch $arch $MINVER" \
      LDFLAGS="-arch $arch $MINVER" \
      "$SRC/configure" \
        --target="$vpx_target" \
        --enable-static --disable-shared \
        --disable-vp9 --disable-examples --disable-tools --disable-docs \
        --disable-unit-tests >/dev/null
    make -j4 >/dev/null
  )
}

build_arch arm64 arm64-darwin23-gcc
build_arch x86_64 x86_64-darwin23-gcc

echo "lipo 合并 universal（arm64 + x86_64）..."
lipo -create "$WORK/b-arm64/libvpx.a" "$WORK/b-x86_64/libvpx.a" -output "$WORK/libvpx.a"

# 先在临时目录装配完整产物，再原子换入，避免半成品被 skip-if-valid 误判为合格。
STAGE="$OUT_DIR/.stage.$$"
rm -rf "$STAGE"
mkdir -p "$STAGE/lib"
cp -R "$SRC/vpx" "$STAGE/include"
cp "$WORK/libvpx.a" "$STAGE/lib/libvpx.a"
echo "$LIBVPX_VERSION" > "$STAGE/VERSION"

rm -rf "$OUT_DIR/include" "$OUT_DIR/lib" "$OUT_DIR/VERSION"
mv "$STAGE/include" "$STAGE/lib" "$STAGE/VERSION" "$OUT_DIR/"
rmdir "$STAGE"
echo "已构建 $STATIC_A ($(du -h "$STATIC_A" | cut -f1)), universal arm64+x86_64"
