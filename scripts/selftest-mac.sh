#!/bin/sh
# 在 Mac 上跑自动验收。会在最前面打开一个真窗口，大约 20 秒，这期间别用别的窗口挡住它。
# 先编：cargo build --release --features selftest && scripts/bundle-mac.sh release
# 用法：scripts/selftest-mac.sh <VioletTerm.app 的完整路径> <测试服务器端口> <存密码的文件> <服务器指纹> [停在哪一屏]
# 测试服务器只能是本机临时起的，用户名 tester。数据放在临时目录，跑完就删。
# 给了“停在哪一屏”，会多停 HOLD_SECONDS 秒（默认 20）给人看。
set -eu
app=$1
data=$(mktemp -d)
stop() {
  pkill -f "$app/Contents/MacOS/" || true
  rm -rf "$data"
}
trap stop EXIT
touch "$data/out"
# 用 open 打开，窗口才会到最前面；被挡住的窗口系统不刷新，量出来的速度不算数。
open -n "$app" --stdout "$data/out" --stderr "$data/err" \
  --env SSH_TOOL_DATA_DIR="$data" --env SSH_TOOL_SELFTEST="$2" --env SSH_TOOL_SELFTEST_PW="$3" \
  --env SSH_TOOL_SELFTEST_FP="$4" --env SSH_TOOL_SELFTEST_HOLD="${5:-}"
n=0
while [ $n -lt "${WAIT_SECONDS:-360}" ] && ! grep -q '^RESULT' "$data/out"; do
  if [ $((n % 3)) -eq 0 ]; then
    osascript -e 'tell application "System Events" to set frontmost of first process whose bundle identifier is "tech.cnviolet.violetterm" to true' >/dev/null 2>&1 || true
  fi
  sleep 1
  n=$((n + 1))
done
cat "$data/out"
[ -s "$data/err" ] && cat "$data/err" >&2 || true
if [ -n "${5:-}" ]; then
  sleep "${HOLD_SECONDS:-20}"
fi
grep -q '^RESULT ok' "$data/out"
