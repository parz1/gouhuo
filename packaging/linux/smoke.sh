#!/usr/bin/env bash
# 把一个编好的 gouhuo-server 当成服务起一次：能监听、数据文件只有自己能读、
# 收到 SIGTERM 以 0 退出。发布流程在解压出来的静态二进制上跑它。
#
#   bash packaging/linux/smoke.sh <gouhuo-server 的路径>
#
# 端口默认 20899，被占了就设 GOUHUO_SMOKE_PORT。
set -euo pipefail

binary=${1:?用法: smoke.sh <gouhuo-server 的路径>}
backup=${2:-$(dirname "$0")/backup.sh}
port=${GOUHUO_SMOKE_PORT:-20899}
work=$(mktemp -d)
pid=""
watchdog=""

cleanup() {
  if [[ -n "$watchdog" ]]; then kill "$watchdog" 2>/dev/null || true; fi
  if [[ -n "$pid" ]]; then kill -KILL "$pid" 2>/dev/null || true; fi
  rm -rf "$work"
}
trap cleanup EXIT

fail() {
  echo "smoke: $*" >&2
  echo "---- stdout ----" >&2
  cat "$work/out.log" >&2 || true
  echo "---- stderr ----" >&2
  cat "$work/err.log" >&2 || true
  exit 1
}

# GNU stat 和 BSD stat 的写法不一样。
mode_of() {
  stat -c %a "$1" 2>/dev/null || stat -f %Lp "$1"
}

GOUHUO_DATA="$work/data" GOUHUO_PORT="$port" GOUHUO_HOST=127.0.0.1 \
  "$binary" >"$work/out.log" 2>"$work/err.log" &
pid=$!

# 打出邀请链接 = 证书、存档、两个端口都好了。
for _ in $(seq 1 150); do
  if grep -q 'gouhuo://' "$work/out.log"; then break; fi
  if ! kill -0 "$pid" 2>/dev/null; then fail "服务端启动时就退出了"; fi
  sleep 0.1
done
grep -q 'gouhuo://' "$work/out.log" || fail "15 秒了还没打出邀请链接"

(exec 3<>"/dev/tcp/127.0.0.1/$port") 2>/dev/null || fail "TCP $port 连不上"

[[ "$(mode_of "$work/data")" == 700 ]] || fail "数据目录的权限是 $(mode_of "$work/data")，应为 700"
for name in server.key.der invite-code.txt gouhuo.db; do
  [[ -f "$work/data/$name" ]] || fail "没有生成 $name"
  [[ "$(mode_of "$work/data/$name")" == 600 ]] ||
    fail "$name 的权限是 $(mode_of "$work/data/$name")，应为 600"
done

# 不理 SIGTERM 的话别让流程干等：10 秒后强杀，下面就会看到非 0。
(
  sleep 10
  kill -KILL "$pid" 2>/dev/null
) >/dev/null 2>&1 &
watchdog=$!
kill -TERM "$pid"
code=0
wait "$pid" || code=$?
pid=""
[[ "$code" == 0 ]] || fail "收到 SIGTERM 后的退出码是 $code，应为 0"
grep -q 'SIGTERM' "$work/err.log" || fail "没有记录收到 SIGTERM"

# 同一天做两次备份；即使启动者的 umask 宽松，私钥也只能由备份账号读取。
archive=$(umask 022; bash "$backup" "$work/data" "$work")
second=$(umask 022; bash "$backup" "$work/data" "$work")
[[ "$archive" != "$second" && -f "$second" ]] || fail "重复备份覆盖了已有归档"
[[ "$(mode_of "$(dirname "$archive")")" == 700 && "$(mode_of "$archive")" == 600 ]] ||
  fail "备份目录或归档权限过宽"
tar -xzOf "$archive" ./server.key.der | cmp - "$work/data/server.key.der" || fail "归档里的私钥不完整"

echo "smoke: 通过（监听、权限、SIGTERM 干净退出、私有备份）"
