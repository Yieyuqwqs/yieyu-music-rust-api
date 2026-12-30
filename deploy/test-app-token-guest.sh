#!/bin/bash
# deploy-app-token-guest.sh 自验：假 systemctl / 假 curl 跑全流程，
# 覆盖成功、封顶失效回滚、落盘计数变化回滚、前置断言拦截四种场景。
# 用法：bash test-app-token-guest.sh [脚本路径]（默认同目录 deploy-app-token-guest.sh）
set -u
SCRIPT="${1:-$(dirname "$0")/deploy-app-token-guest.sh}"
MASTER="test-master-token-0001"
SHARED="test-shared-token-0002"
PASS=0
FAIL=0

ok() { PASS=$((PASS + 1)); echo "ok - $1"; }
bad() { FAIL=$((FAIL + 1)); echo "FAIL - $1"; }
check() { if eval "$2"; then ok "$1"; else bad "$1"; fi; }

make_fakes() {
  local dir="$1"
  mkdir -p "$dir/bin" "$dir/state"
  cat > "$dir/bin/systemctl" <<'EOS'
#!/bin/bash
echo "$*" >> "$FAKE_STATE/systemctl.log"
case "$1" in
  stop) rm -f "$FAKE_STATE/up" ;;
  start|restart) touch "$FAKE_STATE/up" ;;
  is-active) [ -f "$FAKE_STATE/up" ] ;;
esac
exit 0
EOS
  cat > "$dir/bin/curl" <<'EOS'
#!/bin/bash
# 假 curl：认 -K -（stdin 配置里取钥匙）-o -w -X -d -H --max-time，末参是 URL。
out="" key="" url=""
while [ $# -gt 0 ]; do
  case "$1" in
    -K) cfg="$(cat)"; key="$(printf '%s' "$cfg" | sed -n 's/.*x-yieyu-key: \([^"]*\).*/\1/p')"; shift 2 ;;
    -o) out="$2"; shift 2 ;;
    -w|-X|-d|-H|--max-time) shift 2 ;;
    -sS) shift ;;
    *) url="$1"; shift ;;
  esac
done
emit() { printf '%s' "$2" > "$out"; printf '%s' "$1"; }
if [ ! -f "$FAKE_STATE/up" ]; then emit 000 ""; exit 7; fi
case "$url" in
  */yieyu/v1/health)
    emit 200 '{"ok":true,"service":"yieyu-music-rust-api","protocol":"yieyu/v1","platforms":["netease"]}' ;;
  */yieyu/v1/admin/status)
    if [ "$key" = "$FAKE_MASTER" ]; then
      songs=7
      if [ "$FAKE_MODE" = "cache-grow" ] && [ -f "$FAKE_STATE/resolved" ]; then songs=8; fi
      emit 200 "{\"ok\":true,\"cache_songs\":$songs,\"cache_bytes\":123}"
    else
      emit 401 '{"ok":false}'
    fi ;;
  */yieyu/v1/admin/keys)
    if [ "$key" = "$FAKE_MASTER" ]; then
      python3 - "$YIEYU_KEYS_FILE" "$out" <<'PY'
import json, sys
keys = json.load(open(sys.argv[1]))
view = [{k: v for k, v in e.items() if k != "hash"} for e in keys]
open(sys.argv[2], "w").write(json.dumps({"ok": True, "keys": view}))
PY
      printf '200'
    else
      emit 401 '{"ok":false}'
    fi ;;
  */yieyu/v1/resolve)
    if [ -z "$key" ]; then
      emit 401 '{"ok":false}'
    elif [ "$key" = "$FAKE_SHARED" ]; then
      touch "$FAKE_STATE/resolved"
      if [ "$FAKE_MODE" = "studio-leak" ]; then
        emit 200 '{"ok":true,"stream":{"quality":"studio","bytes":9000000,"url":"http://x/y"}}'
      else
        emit 200 '{"ok":true,"stream":{"quality":"high","bytes":3400000,"url":"http://x/y"}}'
      fi
    elif [ "$key" = "$FAKE_MASTER" ]; then
      emit 200 '{"ok":true,"stream":{"quality":"studio","bytes":9000000,"url":"http://x/y"}}'
    else
      emit 401 '{"ok":false}'
    fi ;;
  *) emit 404 '{"ok":false}' ;;
esac
EOS
  chmod +x "$dir/bin/systemctl" "$dir/bin/curl"
  touch "$dir/state/up"
}

make_case() {
  # $1=目录 $2=模式 $3=env 内容
  local dir="$1"
  mkdir -p "$dir"
  make_fakes "$dir"
  printf '%s\n' "$3" > "$dir/env"
  chmod 600 "$dir/env"
  python3 - "$dir/keys.json" <<'PY'
import hashlib, json, sys, time
now = int(time.time())
keys = [
    {"id": "owner1", "name": "owner", "hash": hashlib.sha256(b"owner-key").hexdigest(),
     "rate_per_minute": 90, "expires_at": now + 86400 * 30, "created_at": now,
     "revoked": False, "used_today": 3, "used_day": now // 86400,
     "role": "owner", "daily_limit": 0, "bytes_today": 0, "bytes_day": now // 86400},
    {"id": "appshared", "name": "stale-owner-entry", "hash": "0" * 64,
     "rate_per_minute": 600, "expires_at": now + 86400, "created_at": now - 1000,
     "revoked": False, "used_today": 5, "used_day": now // 86400,
     "role": "owner", "daily_limit": 0, "bytes_today": 11, "bytes_day": now // 86400},
]
open(sys.argv[1], "w").write(json.dumps(keys) + "\n")
PY
  chmod 600 "$dir/keys.json"
  cp "$dir/env" "$dir/env.orig"
  cp "$dir/keys.json" "$dir/keys.orig"
}

run_case() {
  # $1=目录 $2=模式；回显退出码，输出落 $1/out.txt
  local dir="$1"
  FAKE_STATE="$dir/state" FAKE_MODE="$2" FAKE_MASTER="$MASTER" FAKE_SHARED="$SHARED" \
  YIEYU_ENV_FILE="$dir/env" YIEYU_KEYS_FILE="$dir/keys.json" \
  YIEYU_BASE_URL="http://127.0.0.1:18083" YIEYU_SERVICE="yieyu-music-rust-api" \
  YIEYU_HEALTH_TRIES=5 YIEYU_HEALTH_INTERVAL=0 YIEYU_VERIFY_WAIT=0 \
  PATH="$dir/bin:$PATH" bash "$SCRIPT" > "$dir/out.txt" 2>&1
  echo $?
}

ROOT="$(mktemp -d)"
trap 'rm -rf "$ROOT"' EXIT
ENV_OK="PUBLIC_TOKEN=$MASTER
APP_TOKEN=$SHARED
LISTEN_ADDR=127.0.0.1:18083"

# ---- 场景1 成功全流程 ----
D="$ROOT/success"; make_case "$D" ok "$ENV_OK"
RC="$(run_case "$D" ok)"
check "success exit 0" "[ '$RC' = 0 ]"
check "success marker" "grep -q MAX_APP_TOKEN_GUEST_OK '$D/out.txt'"
check "output has no master token" "! grep -qF '$MASTER' '$D/out.txt'"
check "output has no shared token" "! grep -qF '$SHARED' '$D/out.txt'"
check "env APP_TOKEN gone" "! grep -q '^APP_TOKEN=' '$D/env'"
check "env PUBLIC_TOKEN kept" "grep -q '^PUBLIC_TOKEN=' '$D/env'"
check "env other lines kept" "grep -q '^LISTEN_ADDR=' '$D/env'"
check "env mode 600" "[ \"\$(stat -c %a '$D/env')\" = 600 ]"
check "keys mode 600" "[ \"\$(stat -c %a '$D/keys.json')\" = 600 ]"
check "systemctl stop then start" "grep -q '^stop ' '$D/state/systemctl.log' && grep -q '^start ' '$D/state/systemctl.log'"
check "backups exist 600" "ls '$D'/env.bak-appguest-* '$D'/keys.json.bak-appguest-* >/dev/null 2>&1 && [ \"\$(stat -c %a '$D'/env.bak-appguest-*)\" = 600 ]"
python3 - "$D/keys.json" "$SHARED" <<'PY'
import hashlib, json, sys, time
keys = json.load(open(sys.argv[1]))
mine = [k for k in keys if k["id"] == "appshared"]
assert len(mine) == 1, mine
k = mine[0]
assert k["role"] == "guest" and k["daily_limit"] == 600 and k["rate_per_minute"] == 90
assert k["hash"] == hashlib.sha256(sys.argv[2].encode()).hexdigest()
assert k["expires_at"] > time.time() + 3640 * 86400
assert k["revoked"] is False
assert k["used_today"] == 5, "daily counter preserved"
assert any(e["id"] == "owner1" and e["role"] == "owner" for e in keys), "other keys preserved"
PY
check "keys.json appshared guest/600/90/hash/长效/计数保留/他人钥匙保留" "[ $? = 0 ]"

# ---- 场景2 封顶失效 -> 回滚 ----
D="$ROOT/leak"; make_case "$D" studio-leak "$ENV_OK"
RC="$(run_case "$D" studio-leak)"
check "studio-leak exit nonzero" "[ '$RC' != 0 ]"
check "studio-leak rolled back marker" "grep -q MAX_APP_TOKEN_GUEST_ROLLED_BACK '$D/out.txt'"
check "studio-leak env restored identical" "cmp -s '$D/env' '$D/env.orig'"
check "studio-leak keys restored identical" "cmp -s '$D/keys.json' '$D/keys.orig'"
check "studio-leak service restarted" "[ -f '$D/state/up' ]"
check "studio-leak output has no tokens" "! grep -qF '$MASTER' '$D/out.txt' && ! grep -qF '$SHARED' '$D/out.txt'"

# ---- 场景3 cache_songs 变化 -> 回滚 ----
D="$ROOT/cachegrow"; make_case "$D" cache-grow "$ENV_OK"
RC="$(run_case "$D" cache-grow)"
check "cache-grow exit nonzero" "[ '$RC' != 0 ]"
check "cache-grow rolled back" "grep -q MAX_APP_TOKEN_GUEST_ROLLED_BACK '$D/out.txt'"
check "cache-grow env restored identical" "cmp -s '$D/env' '$D/env.orig'"
check "cache-grow keys restored identical" "cmp -s '$D/keys.json' '$D/keys.orig'"

# ---- 场景4 前置断言：APP_TOKEN == PUBLIC_TOKEN 不停机不改文件 ----
D="$ROOT/same"; make_case "$D" ok "PUBLIC_TOKEN=$MASTER
APP_TOKEN=$MASTER"
RC="$(run_case "$D" ok)"
check "same-token exit nonzero" "[ '$RC' != 0 ]"
check "same-token abort marker" "grep -q MAX_APP_TOKEN_GUEST_ABORT '$D/out.txt'"
check "same-token no systemctl stop" "! grep -q '^stop ' '$D/state/systemctl.log' 2>/dev/null"
check "same-token env unchanged" "cmp -s '$D/env' '$D/env.orig'"

# ---- 场景5 前置断言：PUBLIC_TOKEN 缺失 ----
D="$ROOT/nopublic"; make_case "$D" ok "APP_TOKEN=$SHARED"
RC="$(run_case "$D" ok)"
check "no-public exit nonzero" "[ '$RC' != 0 ]"
check "no-public env unchanged" "cmp -s '$D/env' '$D/env.orig'"

# ---- 场景6 keys.json 不存在：从零建表 ----
D="$ROOT/nokeys"; make_case "$D" ok "$ENV_OK"; rm -f "$D/keys.json" "$D/keys.orig"
RC="$(run_case "$D" ok)"
check "no-keys exit 0" "[ '$RC' = 0 ]"
check "no-keys created guest entry" "grep -q '\"appshared\"' '$D/keys.json' && grep -q '\"guest\"' '$D/keys.json'"

echo "passed=$PASS failed=$FAIL"
[ "$FAIL" = 0 ] && echo "MAX_APP_TOKEN_GUEST_TEST_OK" || exit 1
