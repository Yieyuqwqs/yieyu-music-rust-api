#!/bin/bash
# 更新清单去鉴权：换云服务二进制，GET /api/v1/update 只读放开，
# 客户端不再明文 HTTP 带令牌查清单；其余端点照旧鉴权。失败自动回滚旧二进制。
set -e
SHA="7647c1b5a5e88b03ba0841a7749460246380c98643a811bb9be8f46b26785e9a"
PIN="1ac60388305b64eb2cad9831af31c9b854c396a4"
UNIT=$(systemctl list-units --type=service --no-legend | awk '{print $1}' | grep cloud | head -1)
if [ -z "$UNIT" ]; then echo "没找到名字带 cloud 的服务 不动"; exit 1; fi
EXEC=$(systemctl show -p ExecStart --value "$UNIT")
BIN=$(printf '%s' "$EXEC" | sed -n 's/.*path=\([^ ;}]*\).*/\1/p' | head -1)
if [ -z "$BIN" ] || [ ! -f "$BIN" ]; then echo "找不到云服务二进制路径: $EXEC"; exit 1; fi
echo "unit=$UNIT bin=$BIN"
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
ok=""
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
