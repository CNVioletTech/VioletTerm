#!/bin/sh
# 打出 Linux 正式版安装包（.tar.gz 与 .deb），不含 selftest。
# 用法：scripts/package-linux.sh [输出目录]
# 环境变量：
#   TARGET              可选，Rust target triple（如 x86_64-unknown-linux-gnu / aarch64-unknown-linux-gnu）
#   CARGO_TARGET_DIR    可选，默认 $repo/target
#   VIOLETTERM_OFFLINE  设为 1 时追加 --offline
#   BIN_PATH            可选，直接使用已编好的 release 可执行文件（跳过 cargo build）
set -eu
umask 0022

repo=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
target_dir=${CARGO_TARGET_DIR:-"$repo/target"}
export CARGO_TARGET_DIR="$target_dir"
out=${1:-"$target_dir/dist"}
case "$out" in
  /*) ;;
  *) out="$(pwd)/$out" ;;
esac

version=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$repo/Cargo.toml" | head -1)
target_triple=${TARGET:-}
if [ -n "$target_triple" ]; then
  arch_raw="$target_triple"
  bin_default="$target_dir/$target_triple/release/violetterm"
else
  arch_raw=$(uname -m)
  bin_default="$target_dir/release/violetterm"
fi
case "$arch_raw" in
  x86_64*)
    pkg_arch="x86_64"
    dpkg_arch="amd64"
    expect_elf="X86-64"
    ;;
  aarch64*|arm64*)
    pkg_arch="arm64"
    dpkg_arch="arm64"
    expect_elf="AArch64"
    ;;
  *)
    echo "错误：暂不支持的 Linux 架构: $arch_raw" >&2
    exit 1
    ;;
esac

bin=${BIN_PATH:-"$bin_default"}
if [ -z "${BIN_PATH:-}" ]; then
  cd "$repo"
  set -- build --release --locked
  if [ "${VIOLETTERM_OFFLINE:-0}" = "1" ]; then
    set -- "$@" --offline
  fi
  if [ -n "$target_triple" ]; then
    set -- "$@" --target "$target_triple"
  fi
  cargo "$@"
fi

if [ ! -f "$bin" ]; then
  echo "错误：找不到可执行文件: $bin" >&2
  exit 1
fi
if command -v readelf >/dev/null 2>&1; then
  actual_elf=$(readelf -h "$bin" 2>/dev/null | sed -n 's/^[[:space:]]*Machine:[[:space:]]*//p' | head -1)
  if [ -n "$actual_elf" ] && ! echo "$actual_elf" | grep -qi "$expect_elf"; then
    echo "错误：二进制 ELF 架构不符（期望 $expect_elf，实际 $actual_elf）" >&2
    exit 1
  fi
fi
# 不用 `strings | grep`（POSIX /bin/sh 无 pipefail，strings 缺失时会静默放行）。
if LC_ALL=C grep -aEq 'SSH_TOOL_SELFTEST|VIOLETTERM_SELFTEST' "$bin"; then
  echo "错误：正式版里带进了 selftest 代码" >&2
  exit 1
fi

desktop="$repo/assets/linux/tech.cnviolet.violetterm.desktop"
icon="$repo/assets/linux/tech.cnviolet.violetterm.png"
if [ ! -f "$desktop" ] || [ ! -f "$icon" ]; then
  echo "错误：缺少 assets/linux/ 桌面入口文件或图标" >&2
  exit 1
fi

mkdir -p "$out"
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT

# 1. .tar.gz 便携归档
tar_name="VioletTerm-${version}-linux-${pkg_arch}"
tar_root="$stage/$tar_name"
mkdir -p "$tar_root"
chmod 0755 "$tar_root"
cp "$bin" "$tar_root/violetterm"
chmod 0755 "$tar_root/violetterm"
cp "$repo/LICENSE" "$tar_root/LICENSE"
chmod 0644 "$tar_root/LICENSE"
cp "$desktop" "$tar_root/tech.cnviolet.violetterm.desktop"
chmod 0644 "$tar_root/tech.cnviolet.violetterm.desktop"
cp "$icon" "$tar_root/tech.cnviolet.violetterm.png"
chmod 0644 "$tar_root/tech.cnviolet.violetterm.png"
tar_out="$out/${tar_name}.tar.gz"
rm -f "$tar_out"
tar --owner=0 --group=0 --numeric-owner -C "$stage" -czf "$tar_out" "$tar_name"

# 2. .deb 安装包
deb_root="$stage/deb"
mkdir -p \
  "$deb_root/DEBIAN" \
  "$deb_root/usr/bin" \
  "$deb_root/usr/share/applications" \
  "$deb_root/usr/share/icons/hicolor/256x256/apps" \
  "$deb_root/usr/share/doc/violetterm"
chmod 0755 \
  "$deb_root" \
  "$deb_root/DEBIAN" \
  "$deb_root/usr" \
  "$deb_root/usr/bin" \
  "$deb_root/usr/share" \
  "$deb_root/usr/share/applications" \
  "$deb_root/usr/share/icons" \
  "$deb_root/usr/share/icons/hicolor" \
  "$deb_root/usr/share/icons/hicolor/256x256" \
  "$deb_root/usr/share/icons/hicolor/256x256/apps" \
  "$deb_root/usr/share/doc" \
  "$deb_root/usr/share/doc/violetterm"

cp "$bin" "$deb_root/usr/bin/violetterm"
chmod 0755 "$deb_root/usr/bin/violetterm"
cp "$desktop" "$deb_root/usr/share/applications/tech.cnviolet.violetterm.desktop"
chmod 0644 "$deb_root/usr/share/applications/tech.cnviolet.violetterm.desktop"
cp "$icon" "$deb_root/usr/share/icons/hicolor/256x256/apps/tech.cnviolet.violetterm.png"
chmod 0644 "$deb_root/usr/share/icons/hicolor/256x256/apps/tech.cnviolet.violetterm.png"
cp "$repo/LICENSE" "$deb_root/usr/share/doc/violetterm/copyright"
chmod 0644 "$deb_root/usr/share/doc/violetterm/copyright"

installed_kb=$(du -sk "$deb_root/usr" | awk '{print $1}')

cat > "$deb_root/DEBIAN/control" <<EOF
Package: violetterm
Version: ${version}
Section: net
Priority: optional
Architecture: ${dpkg_arch}
Installed-Size: ${installed_kb}
Maintainer: VioletTerm Maintainers <maintainers@cnviolet.tech>
Depends: libc6, libgcc-s1, ca-certificates, libxkbcommon0, libxkbcommon-x11-0, libxcb1, libxcb-render0, libxcb-shape0, libxcb-xfixes0, libwayland-client0, libfontconfig1, libvulkan1
Recommends: gnome-keyring | kwallet6 | libkf5wallet-bin, remmina | freerdp3-x11 | freerdp2-x11, mesa-vulkan-drivers, fonts-noto-cjk, fonts-dejavu-core | fonts-liberation | fonts-noto-mono
Description: VioletTerm cross-platform SSH / SFTP / Telnet / Serial / RDP terminal
 Native Rust + GPUI desktop terminal and server ops tool with split panes,
 dual-pane SFTP, inline Zmodem/trzsz, Ghost Text, log highlight, deep monitor & E2EE sync.
EOF
chmod 0644 "$deb_root/DEBIAN/control"

deb_out="$out/VioletTerm-${version}-linux-${pkg_arch}.deb"
rm -f "$deb_out"
dpkg-deb --build --root-owner-group "$deb_root" "$deb_out" >/dev/null

ls -lh "$tar_out" "$deb_out"
echo "$tar_out"
echo "$deb_out"
