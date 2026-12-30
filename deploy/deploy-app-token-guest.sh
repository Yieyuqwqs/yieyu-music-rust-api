#!/bin/bash
# 共享令牌降客人档（配置层方案，不换二进制、不出 APK）：
# 现读 env 里的 APP_TOKEN 算 sha256 写进 keys.json（id=appshared，客人档），
# 再删 env 的 APP_TOKEN 行。旧软件/旧脚本里的共享令牌照常能用，
# 但从主人档（全音质、可触发永久存）降为客人档（封顶 high、不落盘、
# 每日 600 次、每分钟 90 次，全旧端合计共用这一份额度）。
# 令牌真值只在服务器 env 与本进程内存里，不打印、不进日志、不进仓库。
# 任一验证不过自动回滚到备份并重启服务。
set -u
set -o pipefail
umask 077

ENVF="${YIEYU_ENV_FILE:-/etc/yieyu-music-rust-api.env}"
KEYSF_OVERRIDE="${YIEYU_KEYS_FILE:-}"
BASE="${YIEYU_BASE_URL:-http://127.0.0.1:18083}"
SERVICE="${YIEYU_SERVICE:-yieyu-music-rust-api}"
HEALTH_TRIES="${YIEYU_HEALTH_TRIES:-30}"
HEALTH_INTERVAL="${YIEYU_HEALTH_INTERVAL:-1}"
VERIFY_WAIT="${YIEYU_VERIFY_WAIT:-3}"

TMP="$(mktemp -d)"
MUTATED=0
DONE=0
KEYS_EXISTED=0
BACKUP_ENV=""
BACKUP_KEYS=""

cleanup_tmp() { rm -rf "$TMP"; }

# 从 env 文件读一个值到 stdout（只进调用方变量，不落终端）。
# 取最后一行同名定义（与 systemd 后行覆盖一致），剥引号与行尾 CR。
read_env_value() {
  python3 - "$ENVF" "$1" <<'PY'
import sys
path, want = sys.argv[1], sys.argv[2]
value = ""
try:
    lines = open(path, encoding="utf-8", errors="surrogateescape").read().splitlines()
except OSError:
    lines = []
for line in lines:
    s = line.strip()
    if s.startswith("export "):
        s = s[7:].lstrip()
    if "=" not in s:
        continue
    k, v = s.split("=", 1)
    if k.strip() == want:
        v = v.strip().rstrip("\r")
        if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
            v = v[1:-1]
        value = v
sys.stdout.write(value)
PY
}

# http_req 方法 路径 钥匙(-为无) 请求体(-为无) 响应体文件；stdout 只回状态码。
# 钥匙走 curl 配置 stdin，不进进程参数列表（ps 看不到）。
http_req() {
  local method="$1" path="$2" key="$3" body="$4" out="$5" code esc
  local -a args=(-sS --max-time 30 -o "$out" -w '%{http_code}' -X "$method")
  if [ "$body" != "-" ]; then
    args+=(-H 'Content-Type: application/json' -d "$body")
  fi
  if [ "$key" != "-" ]; then
    esc="${key//\\/\\\\}"
    esc="${esc//\"/\\\"}"
    code="$(printf 'header = "x-yieyu-key: %s"\n' "$esc" | curl -K - "${args[@]}" "$BASE$path")" || code="${code:-000}"
  else
    code="$(curl "${args[@]}" "$BASE$path")" || code="${code:-000}"
  fi
  printf '%s' "${code:-000}"
}

wait_health() {
  local i=0 code
  while [ "$i" -lt "$HEALTH_TRIES" ]; do
    code="$(http_req GET /yieyu/v1/health - - "$TMP/health.json")"
    if [ "$code" = "200" ] && python3 - "$TMP/health.json" <<'PY'
import json, sys
try:
    d = json.load(open(sys.argv[1]))
except Exception:
    sys.exit(1)
sys.exit(0 if d.get("ok") is True else 1)
PY
    then
      return 0
    fi
    i=$((i + 1))
    sleep "$HEALTH_INTERVAL"
  done
  return 1
}

rollback() {
  echo "开始回滚：恢复 env 与 keys.json 备份并重启 $SERVICE" >&2
  systemctl stop "$SERVICE" >/dev/null 2>&1 || true
  local ok=1
  if [ -n "$BACKUP_ENV" ] && [ -f "$BACKUP_ENV" ]; then
    install -m 600 "$BACKUP_ENV" "$ENVF.rollback-tmp-$$" && mv "$ENVF.rollback-tmp-$$" "$ENVF" || ok=0
  fi
  if [ "$KEYS_EXISTED" = "1" ]; then
    if [ -n "$BACKUP_KEYS" ] && [ -f "$BACKUP_KEYS" ]; then
      install -m 600 "$BACKUP_KEYS" "$KEYSF.rollback-tmp-$$" && mv "$KEYSF.rollback-tmp-$$" "$KEYSF" || ok=0
    else
      ok=0
    fi
  else
    rm -f "$KEYSF"
  fi
  systemctl start "$SERVICE" || ok=0
  if [ "$ok" = "1" ] && wait_health; then
    echo "MAX_APP_TOKEN_GUEST_ROLLED_BACK"
    return 0
  fi
  echo "MAX_APP_TOKEN_GUEST_ROLLBACK_FAILED：服务没恢复，备份还在 $BACKUP_ENV 与 $BACKUP_KEYS，手动恢复后 systemctl restart $SERVICE" >&2
  return 1
}

fail_after() {
  echo "MAX_APP_TOKEN_GUEST_FAIL: $*" >&2
  if rollback; then
    cleanup_tmp
    exit 1
  fi
  cleanup_tmp
  exit 2
}

on_signal() {
  echo "收到中断信号" >&2
  if [ "$MUTATED" = "1" ] && [ "$DONE" = "0" ]; then
    rollback || true
  fi
  cleanup_tmp
  exit 130
}
trap on_signal INT TERM

abort_pre() {
  echo "MAX_APP_TOKEN_GUEST_ABORT: $*" >&2
  cleanup_tmp
  exit 1
}

# ---------- 前置断言（未停机、未改任何文件） ----------
[ -f "$ENVF" ] || abort_pre "env 文件不存在：$ENVF"
for cmd in python3 curl systemctl; do
  command -v "$cmd" >/dev/null 2>&1 || abort_pre "缺少命令 $cmd"
done

PUBLIC_TOKEN_VAL="$(read_env_value PUBLIC_TOKEN)"
APP_TOKEN_VAL="$(read_env_value APP_TOKEN)"
[ -n "$PUBLIC_TOKEN_VAL" ] || abort_pre "PUBLIC_TOKEN 为空：没有主密钥就降档会把管理口一起锁死，先停"
[ -n "$APP_TOKEN_VAL" ] || abort_pre "APP_TOKEN 不存在：若已降过档这是预期状态，本次什么都没改"
[ "$PUBLIC_TOKEN_VAL" != "$APP_TOKEN_VAL" ] || abort_pre "APP_TOKEN 与 PUBLIC_TOKEN 相同：共享令牌就是主密钥时不能这样降，先停"

if [ -n "$KEYSF_OVERRIDE" ]; then
  KEYSF="$KEYSF_OVERRIDE"
else
  KEYSF="$(read_env_value KEYS_FILE)"
  [ -n "$KEYSF" ] || KEYSF="/opt/yieyu-music-rust-api/keys.json"
fi
[ -d "$(dirname "$KEYSF")" ] || abort_pre "keys.json 目录不存在：$(dirname "$KEYSF")"
if [ -f "$KEYSF" ]; then
  KEYS_EXISTED=1
  # 现有 keys.json 必须能被服务端完整读入；坏文件服务端会静默当空表，
  # 下次存钥匙就把旧钥匙全冲掉，所以坏了先停、人工看。
  python3 - "$KEYSF" <<'PY' || abort_pre "现有 keys.json 解析不了或字段不全，先人工检查再降档"
import json, sys
try:
    keys = json.load(open(sys.argv[1], encoding="utf-8"))
except Exception:
    sys.exit(1)
if not isinstance(keys, list):
    sys.exit(1)
required = ("id", "name", "hash", "rate_per_minute", "expires_at",
            "created_at", "revoked", "used_today", "used_day")
for k in keys:
    if not isinstance(k, dict) or any(f not in k for f in required):
        sys.exit(1)
PY
fi

# 降档前服务与主密钥先验活：主密钥不对时后面验证全做不了，不白停机。
wait_health || abort_pre "服务现在就不健康（$BASE/yieyu/v1/health），先修服务再降档"
CODE="$(http_req GET /yieyu/v1/admin/status "$PUBLIC_TOKEN_VAL" - "$TMP/status-pre.json")"
[ "$CODE" = "200" ] || abort_pre "主密钥查 admin/status 回 $CODE 不是 200，先停"
echo "preflight ok：主密钥活着，APP_TOKEN 在，开始降档"

# ---------- 备份 + 停机改文件 ----------
TS="$(date +%Y%m%d-%H%M%S)"
BACKUP_ENV="$ENVF.bak-appguest-$TS"
BACKUP_KEYS="$KEYSF.bak-appguest-$TS"
[ ! -e "$BACKUP_ENV" ] || abort_pre "备份文件已存在：$BACKUP_ENV"
cp -p "$ENVF" "$BACKUP_ENV" || abort_pre "备份 env 失败"
chmod 600 "$BACKUP_ENV"
if [ "$KEYS_EXISTED" = "1" ]; then
  [ ! -e "$BACKUP_KEYS" ] || abort_pre "备份文件已存在：$BACKUP_KEYS"
  cp -p "$KEYSF" "$BACKUP_KEYS" || abort_pre "备份 keys.json 失败"
  chmod 600 "$BACKUP_KEYS"
fi

systemctl stop "$SERVICE" || abort_pre "停服务失败，什么都没改（备份已留）"
MUTATED=1

# 先写 keys.json 再删 env 的 APP_TOKEN 行：中途断电时最坏是令牌仍走
# env 主人档（旧状态），不会出现令牌两边都没有、全旧端断粮。
# 两份文件都同目录临时文件 + fsync + 原子改名 + 600。
python3 - "$ENVF" "$KEYSF" <<'PY' || fail_after "改 keys.json / env 失败"
import hashlib, json, os, sys, tempfile, time

envf, keysf = sys.argv[1], sys.argv[2]

def parse_env(path):
    values = {}
    lines = open(path, encoding="utf-8", errors="surrogateescape").read().splitlines(keepends=True)
    for line in lines:
        s = line.strip()
        if s.startswith("export "):
            s = s[7:].lstrip()
        if "=" not in s:
            continue
        k, v = s.split("=", 1)
        v = v.strip().rstrip("\r")
        if len(v) >= 2 and v[0] == v[-1] and v[0] in "\"'":
            v = v[1:-1]
        values[k.strip()] = v
    return values, lines

def is_app_token_line(line):
    s = line.strip()
    if s.startswith("export "):
        s = s[7:].lstrip()
    return "=" in s and s.split("=", 1)[0].strip() == "APP_TOKEN"

def atomic_write(path, text):
    d = os.path.dirname(path) or "."
    fd, tmp = tempfile.mkstemp(prefix=".appguest-tmp-", dir=d)
    try:
        with os.fdopen(fd, "w", encoding="utf-8", errors="surrogateescape") as f:
            f.write(text)
            f.flush()
            os.fsync(f.fileno())
        os.chmod(tmp, 0o600)
        if os.path.exists(path):
            st = os.stat(path)
            try:
                os.chown(tmp, st.st_uid, st.st_gid)
            except OSError:
                pass
        os.replace(tmp, path)
        dfd = os.open(d, os.O_DIRECTORY)
        try:
            os.fsync(dfd)
        finally:
            os.close(dfd)
    except BaseException:
        try:
            os.unlink(tmp)
        except OSError:
            pass
        raise

values, env_lines = parse_env(envf)
app_token = values.get("APP_TOKEN", "")
if not app_token:
    sys.exit("APP_TOKEN missing")
digest = hashlib.sha256(app_token.encode()).hexdigest()

keys = []
if os.path.exists(keysf):
    keys = json.load(open(keysf, encoding="utf-8"))
now = int(time.time())
today = now // 86400
old = next((k for k in keys if k.get("id") == "appshared"), None)
def keep(field, fallback):
    v = old.get(field) if old else None
    return v if isinstance(v, int) else fallback
entry = {
    "id": "appshared",
    "name": "app-shared-guest",
    "hash": digest,
    "rate_per_minute": 90,
    "expires_at": now + 3650 * 86400,
    "created_at": keep("created_at", now),
    "revoked": False,
    "used_today": keep("used_today", 0),
    "used_day": keep("used_day", today),
    "role": "guest",
    "daily_limit": 600,
    "bytes_today": keep("bytes_today", 0),
    "bytes_day": keep("bytes_day", today),
}
# 同一把令牌若还挂在别的 id 下（尤其主人档），一并清掉，
# 否则鉴权先命中那条，降档等于没降。
kept = [k for k in keys if k.get("id") != "appshared" and k.get("hash") != digest]
dropped = len(keys) - len(kept) - (1 if old else 0)
kept.append(entry)
atomic_write(keysf, json.dumps(kept, ensure_ascii=False) + "\n")

new_env = "".join(l for l in env_lines if not is_app_token_line(l))
if new_env and not new_env.endswith("\n"):
    new_env += "\n"
atomic_write(envf, new_env)
print(f"keys_upserted=appshared dropped_same_hash={dropped}")
PY

systemctl start "$SERVICE" || fail_after "启动服务失败"
wait_health || fail_after "health 自检不过（$BASE/yieyu/v1/health）"
echo "health ok"

# ---------- 验证（任一不过回滚） ----------
if grep -Eq '^[[:space:]]*(export[[:space:]]+)?APP_TOKEN[[:space:]]*=' "$ENVF"; then
  fail_after "env 里 APP_TOKEN 行还在"
fi
for f in "$ENVF" "$KEYSF"; do
  MODE="$(stat -c %a "$f")"
  [ "$MODE" = "600" ] || fail_after "$f 权限是 $MODE 不是 600"
done

CODE="$(http_req GET /yieyu/v1/admin/keys "$PUBLIC_TOKEN_VAL" - "$TMP/keys-list.json")"
[ "$CODE" = "200" ] || fail_after "主密钥查 admin/keys 回 $CODE 不是 200"
python3 - "$TMP/keys-list.json" <<'PY' || fail_after "admin/keys 里 appshared 不是客人档 600/90/长效"
import json, sys, time
keys = json.load(open(sys.argv[1])).get("keys", [])
mine = [k for k in keys if k.get("id") == "appshared"]
ok = (len(mine) == 1 and mine[0].get("role") == "guest"
      and mine[0].get("daily_limit") == 600
      and mine[0].get("rate_per_minute") == 90
      and mine[0].get("revoked") is False
      and mine[0].get("expires_at", 0) > time.time() + 3640 * 86400)
sys.exit(0 if ok else 1)
PY
echo "appshared guest daily=600 rate=90 ok"

CODE="$(http_req GET /yieyu/v1/admin/status "$APP_TOKEN_VAL" - "$TMP/admin-shared.json")"
[ "$CODE" = "401" ] || fail_after "共享令牌查 admin 回 $CODE 不是 401"
echo "shared_admin=401 ok"

RESOLVE_BODY='{"platform":"netease","track_id":"3343236872","quality":"studio","title":"小幸运","artist":"田馥甄","duration_seconds":265}'
CODE="$(http_req POST /yieyu/v1/resolve - "$RESOLVE_BODY" "$TMP/resolve-nokey.json")"
[ "$CODE" = "401" ] || fail_after "无钥匙解析回 $CODE 不是 401"
echo "no_key_resolve=401 ok"

CODE="$(http_req GET /yieyu/v1/admin/status "$PUBLIC_TOKEN_VAL" - "$TMP/status-before.json")"
[ "$CODE" = "200" ] || fail_after "主密钥查 admin/status 回 $CODE 不是 200"
CACHE_BEFORE="$(python3 - "$TMP/status-before.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))["cache_songs"])
PY
)" || fail_after "admin/status 里读不到 cache_songs"

# 共享令牌要 studio 必须被封顶到 high 以下（high 或 standard 都算封住，
# 回 studio/lossless 就是没降成）。上游偶发拿不到链重试两次。
QUALITY=""
BYTES=0
ATTEMPT=1
while [ "$ATTEMPT" -le 3 ]; do
  CODE="$(http_req POST /yieyu/v1/resolve "$APP_TOKEN_VAL" "$RESOLVE_BODY" "$TMP/resolve-shared.json")"
  if [ "$CODE" = "200" ]; then
    read -r QUALITY BYTES <<EOF
$(python3 - "$TMP/resolve-shared.json" <<'PY'
import json, sys
d = json.load(open(sys.argv[1]))
s = d.get("stream") or {}
print(s.get("quality", ""), s.get("bytes", 0) if d.get("ok") else 0)
PY
)
EOF
    case "$QUALITY" in
      studio|lossless) fail_after "共享令牌要 studio 回了 $QUALITY，没封顶" ;;
      high|standard)
        [ "$BYTES" -gt 0 ] 2>/dev/null && break
        ;;
    esac
  fi
  echo "shared studio resolve attempt=$ATTEMPT code=$CODE quality=${QUALITY:-none}"
  ATTEMPT=$((ATTEMPT + 1))
  sleep 2
done
case "$QUALITY" in
  high|standard) ;;
  *) fail_after "共享令牌 studio 解析没拿到封顶后的链（code=$CODE quality=${QUALITY:-none}）" ;;
esac
[ "$BYTES" -gt 0 ] 2>/dev/null || fail_after "共享令牌解析回的 bytes=$BYTES，不像真链"
echo "shared_studio_capped quality=$QUALITY bytes=$BYTES ok"

# 客人档不触发永久存：等一会儿让本该发生的落盘有机会发生，再对账。
sleep "$VERIFY_WAIT"
CODE="$(http_req GET /yieyu/v1/admin/status "$PUBLIC_TOKEN_VAL" - "$TMP/status-after.json")"
[ "$CODE" = "200" ] || fail_after "复查 admin/status 回 $CODE 不是 200"
CACHE_AFTER="$(python3 - "$TMP/status-after.json" <<'PY'
import json, sys
print(json.load(open(sys.argv[1]))["cache_songs"])
PY
)" || fail_after "复查 admin/status 读不到 cache_songs"
[ "$CACHE_AFTER" = "$CACHE_BEFORE" ] || fail_after "cache_songs 从 $CACHE_BEFORE 变到 $CACHE_AFTER，客人档疑似落盘（也可能是同期主人播歌落的）"
echo "cache_songs unchanged=$CACHE_AFTER ok"

DONE=1
unset PUBLIC_TOKEN_VAL APP_TOKEN_VAL
cleanup_tmp
echo "MAX_APP_TOKEN_GUEST_OK"
echo "备份留着：$BACKUP_ENV"
[ "$KEYS_EXISTED" = "1" ] && echo "备份留着：$BACKUP_KEYS"
echo "提醒：env 备份里有主密钥与共享令牌明文（600 权限），确认手机主人钥匙与旧端客人档都正常后删掉它。"
echo "提醒：旧 deploy-align.sh 会把 APP_TOKEN 写回 env 恢复主人档，守卫落地前不要再跑它。"
exit 0
