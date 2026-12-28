#!/bin/sh
# 把编译好的程序包成 Mac 应用。
# 用法：scripts/bundle-mac.sh [debug|release]，先跑对应的 cargo build。
# 可用 SIGN_IDENTITY 指定签名证书（默认优先用本机已装的 Apple Development，没有就临时签名 "-"）。
set -eu
kind=${1:-release}
repo=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
target=${CARGO_TARGET_DIR:-"$HOME/Library/Caches/ssh-tool-target"}
version=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$repo/Cargo.toml" | head -1)
app="$target/$kind/SSH Tool.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources"
cat > "$app/Contents/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>local.ssh-tool</string>
  <key>CFBundleName</key><string>SSH Tool</string>
  <key>CFBundleDisplayName</key><string>SSH Tool</string>
  <key>CFBundleExecutable</key><string>ssh-tool</string>
  <key>CFBundleIconFile</key><string>AppIcon</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>${version}</string>
  <key>CFBundleVersion</key><string>1</string>
  <key>CFBundleDevelopmentRegion</key><string>en</string>
  <key>CFBundleLocalizations</key>
  <array>
    <string>zh-Hans</string>
    <string>en</string>
  </array>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
P
cp "$target/$kind/ssh-tool" "$app/Contents/MacOS/ssh-tool"
cp "$repo/assets/AppIcon.icns" "$app/Contents/Resources/AppIcon.icns"

sign=${SIGN_IDENTITY:-}
if [ -z "$sign" ]; then
  # 优先用开发者证书的 SHA-1 指纹，避免同名证书冲突；重编后钥匙串仍能认出同一应用。
  sign=$(security find-identity -v -p codesigning 2>/dev/null \
    | awk '/"Developer ID Application:/ { print $2; exit }')
fi
if [ -z "$sign" ]; then
  sign=$(security find-identity -v -p codesigning 2>/dev/null \
    | awk '/"Apple Development:/ { print $2; exit }')
fi
if [ -z "$sign" ]; then
  sign="-"
fi
codesign --force --sign "$sign" "$app"
echo "$app (signed: $sign)"
