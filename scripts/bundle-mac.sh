#!/bin/sh
# 把编译好的程序包成 Mac 应用。
# 用法：scripts/bundle-mac.sh [debug|release]，先跑对应的 cargo build。
# 可用 SIGN_IDENTITY 指定签名证书（默认优先用本机已装的 Apple Development，没有就临时签名 "-"）。
set -eu
kind=${1:-release}
repo=$(CDPATH= cd -- "$(dirname "$0")/.." && pwd)
target=${CARGO_TARGET_DIR:-"$HOME/Library/Caches/ssh-tool-target"}
version=$(sed -n 's/^version = "\([^"]*\)".*/\1/p' "$repo/Cargo.toml" | head -1)
app="$target/$kind/VioletTerm.app"
rm -rf "$app"
mkdir -p "$app/Contents/MacOS" "$app/Contents/Resources/zh-Hans.lproj"
cat > "$app/Contents/Resources/zh-Hans.lproj/InfoPlist.strings" <<S
"CFBundleDisplayName" = "紫薇终端";
"CFBundleName" = "紫薇终端";
S
cat > "$app/Contents/Info.plist" <<P
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>tech.cnviolet.violetterm</string>
  <key>CFBundleName</key><string>VioletTerm</string>
  <key>CFBundleDisplayName</key><string>VioletTerm</string>
  <key>CFBundleExecutable</key><string>violetterm</string>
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
cp "$target/$kind/violetterm" "$app/Contents/MacOS/violetterm"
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
if [ "$sign" != "-" ] && security find-identity -v -p codesigning 2>/dev/null | grep -F "\"Developer ID Application:" | grep -F -q -- "$sign"; then
  codesign --force --options runtime --timestamp --sign "$sign" "$app"
else
  codesign --force --sign "$sign" "$app"
fi
echo "$app (signed: $sign)"
