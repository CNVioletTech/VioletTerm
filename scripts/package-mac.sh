#!/bin/sh
# 打出 Mac 正式版安装包（.dmg），不含 selftest。
# 用法：scripts/package-mac.sh [输出目录，默认 ~/Library/Caches/ssh-tool-target/dist]
# 环境变量：
#   TARGET              可选，如 x86_64-apple-darwin 或 aarch64-apple-darwin
#   VIOLETTERM_ONLINE   设为 1 时省略 --offline
set -eu
repo=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
target=${CARGO_TARGET_DIR:-"$HOME/Library/Caches/ssh-tool-target"}
export CARGO_TARGET_DIR="$target"
export MACOSX_DEPLOYMENT_TARGET=14.0
out=${1:-"$target/dist"}
case "$out" in
  /*) ;;
  *) out="$(pwd)/$out" ;;
esac
version=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$repo/Cargo.toml" | head -1)
target_triple=${TARGET:-}
if [ -n "$target_triple" ]; then
  arch_raw="$target_triple"
  app="$target/$target_triple/release/VioletTerm.app"
else
  arch_raw=$(uname -m)
  app="$target/release/VioletTerm.app"
fi
case "$arch_raw" in
  x86_64*)
    pkg_arch="x64"
    expect_arch="x86_64"
    ;;
  arm64|aarch64*)
    pkg_arch="arm64"
    expect_arch="arm64"
    ;;
  *)
    echo "错误：未知 macOS 架构: $arch_raw" >&2
    exit 1
    ;;
esac
dmg="$out/VioletTerm-${version}-${pkg_arch}.dmg"

export PATH="$HOME/.cargo/bin:$PATH"
cd "$repo"
set -- build --release --locked
if [ "${VIOLETTERM_ONLINE:-0}" != "1" ]; then
  set -- "$@" --offline
fi
if [ -n "$target_triple" ]; then
  set -- "$@" --target "$target_triple"
fi
cargo "$@"
TARGET="$target_triple" "$repo/scripts/bundle-mac.sh" release

actual_arch=$(lipo -archs "$app/Contents/MacOS/violetterm")
if [ "$actual_arch" != "$expect_arch" ]; then
  echo "错误：二进制架构不符（期望 $expect_arch，实际 $actual_arch）" >&2
  exit 1
fi
codesign --verify --deep --strict "$app"
if LC_ALL=C grep -aEq 'SSH_TOOL_SELFTEST|VIOLETTERM_SELFTEST' "$app/Contents/MacOS/violetterm"; then
  echo "错误：正式版里带进了 selftest 代码" >&2
  exit 1
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp -R "$app" "$stage/VioletTerm.app"
ln -s /Applications "$stage/Applications"

mkdir -p "$out"
rm -f "$dmg"
ok=0
for attempt in 1 2 3; do
  if hdiutil create -volname "VioletTerm" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null; then
    ok=1
    break
  fi
  echo "hdiutil 第 ${attempt} 次打包受阻，稍后重试…" >&2
  rm -f "$dmg"
  sleep 3
done
if [ "$ok" -ne 1 ]; then
  echo "错误：hdiutil 连续 3 次打包失败" >&2
  exit 1
fi
ls -lh "$dmg"
echo "$dmg"
