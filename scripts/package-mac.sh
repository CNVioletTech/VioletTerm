#!/bin/sh
# 打出 Mac 正式版安装包（.dmg），不含 selftest。
# 用法：scripts/package-mac.sh [输出目录，默认 ~/Library/Caches/ssh-tool-target/dist]
set -eu
repo=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
target=${CARGO_TARGET_DIR:-"$HOME/Library/Caches/ssh-tool-target"}
out=${1:-"$target/dist"}
case "$out" in
  /*) ;;
  *) out="$(pwd)/$out" ;;
esac
version=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$repo/Cargo.toml" | head -1)
arch=$(uname -m)
dmg="$out/SSH-Tool-${version}-${arch}.dmg"

export PATH="$HOME/.cargo/bin:$PATH"
cd "$repo"
cargo build --release --offline
"$repo/scripts/bundle-mac.sh" release

app="$target/release/SSH Tool.app"
codesign --verify --deep --strict "$app"
if strings "$app/Contents/MacOS/ssh-tool" | grep -q 'SSH_TOOL_SELFTEST'; then
  echo "错误：正式版里带进了 selftest 代码" >&2
  exit 1
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cp -R "$app" "$stage/SSH Tool.app"
ln -s /Applications "$stage/Applications"

mkdir -p "$out"
rm -f "$dmg"
hdiutil create -volname "SSH Tool" -srcfolder "$stage" -ov -format UDZO "$dmg" >/dev/null
ls -lh "$dmg"
echo "$dmg"
