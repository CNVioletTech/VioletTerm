#!/bin/sh
# 把编译好的程序包成 Mac 应用（临时签名，只在本机用）。
# 用法：scripts/bundle-mac.sh [debug|release]，先跑对应的 cargo build。
set -eu
kind=${1:-release}
target="$HOME/Library/Caches/ssh-tool-target"
app="$target/$kind/SSH Tool.app"
mkdir -p "$app/Contents/MacOS"
cat > "$app/Contents/Info.plist" <<'P'
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>CFBundleIdentifier</key><string>local.ssh-tool.proto</string>
  <key>CFBundleName</key><string>SSH Tool</string>
  <key>CFBundleExecutable</key><string>ssh-tool</string>
  <key>CFBundlePackageType</key><string>APPL</string>
  <key>CFBundleShortVersionString</key><string>0.0.1</string>
  <key>LSMinimumSystemVersion</key><string>14.0</string>
  <key>NSHighResolutionCapable</key><true/>
</dict></plist>
P
cp "$target/$kind/ssh-tool" "$app/Contents/MacOS/ssh-tool"
codesign --force --sign - "$app"
echo "$app"
