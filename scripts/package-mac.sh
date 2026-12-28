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
dmg="$out/VioletTerm-${version}-${arch}.dmg"

export PATH="$HOME/.cargo/bin:$PATH"
cd "$repo"
cargo build --release --offline --locked
"$repo/scripts/bundle-mac.sh" release

app="$target/release/VioletTerm.app"
codesign --verify --deep --strict "$app"
if strings "$app/Contents/MacOS/violetterm" | grep -qE 'SSH_TOOL_SELFTEST|VIOLETTERM_SELFTEST'; then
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
