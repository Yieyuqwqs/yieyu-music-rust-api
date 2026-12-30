#!/bin/bash
# 更新清单去鉴权 v2：换云服务二进制，GET /api/v1/update 只读放开。
# 认服务只认监听 18082 的进程（或 yieyu 命名的 unit），绝不碰 cloud-* 系统服务。
# v1 按名字含 cloud 抓第一个，误抓阿里云 cloud-final.service，已废。
set -e
SHA="7647c1b5a5e88b03ba0841a7749460246380c98643a811bb9be8f46b26785e9a"
PIN="1ac60388305b64eb2cad9831af31c9b854c396a4"
PROC="${PROC_ROOT:-/proc}"

# 1) 找监听 18082 的进程
PID=$(ss -tlnp 'sport = :18082' 2>/dev/null | sed -n 's/.*pid=\([0-9][0-9]*\).*/\1/p' | head -1)
if [ -z "$PID" ]; then PID=$(fuser 18082/tcp 2>/dev/null | awk '{print $1}'); fi
if [ -z "$PID" ]; then echo "18082 没进程在听 不动"; exit 1; fi

BIN=$(readlink "$PROC/$PID/exe" 2>/dev/null || true)
BIN=${BIN%" (deleted)"}
case "$BIN" in
  ""|*/cloud-init|*/cloud-*) echo "18082 进程二进制不对: $BIN 不动"; exit 1;;
esac
if [ ! -f "$BIN" ]; then echo "找不到云服务二进制: $BIN"; exit 1; fi

# 2) unit 从该进程 cgroup 认，不按名字猜
UNIT=$(tr '/' '\n' < "$PROC/$PID/cgroup" 2>/dev/null | grep '\.service$' | tail -1)
if [ -z "$UNIT" ]; then
  for cand in yieyu-cloud.service yieyu-cloud-services.service; do
    if systemctl cat "$cand" >/dev/null 2>&1; then UNIT="$cand"; break; fi
  done
fi
case "$UNIT" in
  cloud-*) echo "认到的 unit 是系统服务 $UNIT 绝不碰 停"; exit 1;;
  *yieyu*) ;;
  *) echo "unit 不是 yieyu 命名: ${UNIT:-空} 不动"; exit 1;;
esac
echo "pid=$PID unit=$UNIT bin=$BIN"

# 3) 换前先确认现在活着的是咱云服务
health=$(curl -s --max-time 5 http://127.0.0.1:18082/healthz || true)
case "$health" in *yieyu-cloud*) ;; *) echo "18082 健康检查不像咱云服务: $health 不动"; exit 1;; esac

got=""
for host in gh-proxy.com ghfast.top; do
  echo "try $host"
  if curl -fL --connect-timeout 15 --max-time 300 -o /tmp/yieyu-cloud.b64 "https://$host/https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/$PIN/deploy/yieyu-cloud-services.b64"; then got=1; break; fi
done
if [ -z "$got" ]; then
  curl -fL --connect-timeout 15 --max-time 300 -o /tmp/yieyu-cloud.b64 "https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/$PIN/deploy/yieyu-cloud-services.b64"
fi
base64 -d /tmp/yieyu-cloud.b64 > /tmp/yieyu-cloud-new
echo "$SHA  /tmp/yieyu-cloud-new" | sha256sum -c -
cp -a "$BIN" "$BIN.bak-noauth"
chmod +x /tmp/yieyu-cloud-new
mv /tmp/yieyu-cloud-new "$BIN"
systemctl restart "$UNIT"
sleep 1
ok=""; code=""
for i in 1 2 3 4 5; do
  code=$(curl -s -o /tmp/yieyu-update.json -w '%{http_code}' http://127.0.0.1:18082/api/v1/update || true)
  if [ "$code" = "200" ] && grep -q '"versionCode"' /tmp/yieyu-update.json; then ok=1; break; fi
  sleep 1
done
play=$(curl -s -o /dev/null -w '%{http_code}' http://127.0.0.1:18082/api/v1/playlists/yieyu || true)
health=$(curl -s http://127.0.0.1:18082/healthz || true)
echo "health=$health update_code=$code playlists_code=$play"
cat /tmp/yieyu-update.json; echo
if [ -n "$ok" ] && [ "$play" = "401" ]; then
  echo MAX_UPDATE_NOAUTH_OK
else
  echo "验证没过 回滚旧二进制"
  cp -a "$BIN.bak-noauth" "$BIN"
  systemctl restart "$UNIT"
  sleep 1
  curl -s http://127.0.0.1:18082/healthz; echo
  exit 1
fi
