#!/bin/bash
# 一人一钥匙预填脚本服务端必修：每钥匙限流/每日600、客人封顶high不落盘、
# 缓存签名短链2小时、流式拉流并发帽、建钥匙顺手出预填JS。只服务端，不出APK。
set -e
SHA="461a4d0a464af5eb411aea99726814bf39a646e4650ae830faf4983c28156879"
PIN="9f64e865446d7b207aa4b0e0181e3e97847f206c"
mkdir -p /opt/yieyu-music-rust-api/song-cache
# 签名密钥只生成一次存服务器环境文件，不打印、不进聊天；已有就保留。
ENVF=/etc/yieyu-music-rust-api.env
if [ -f "$ENVF" ] && ! grep -q '^CACHE_SIGN_SECRET=' "$ENVF"; then
  echo "CACHE_SIGN_SECRET=$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')" >> "$ENVF"
  echo sign_secret_created
fi
got=""
for host in gh-proxy.com ghfast.top; do
  echo "try $host"
  if curl -fL --connect-timeout 15 --max-time 300 -o /tmp/yieyu.b64 "https://$host/https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/$PIN/deploy/yieyu-music-rust-api.b64"; then got=1; break; fi
done
if [ -z "$got" ]; then
  curl -fL --connect-timeout 15 --max-time 300 -o /tmp/yieyu.b64 "https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/$PIN/deploy/yieyu-music-rust-api.b64"
fi
base64 -d /tmp/yieyu.b64 > /opt/yieyu-music-rust-api/bin.tmp
echo "$SHA  /opt/yieyu-music-rust-api/bin.tmp" | sha256sum -c -
mv /opt/yieyu-music-rust-api/bin.tmp /opt/yieyu-music-rust-api/yieyu-music-rust-api
chmod +x /opt/yieyu-music-rust-api/yieyu-music-rust-api
systemctl restart yieyu-music-rust-api
sleep 1
curl -s http://127.0.0.1:18083/yieyu/v1/health; echo
# 无钥匙解析必须401（公网关着门）；带主密钥查状态确认新版活着。
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18083/yieyu/v1/resolve -H 'Content-Type: application/json' -d '{"platform":"netease","track_id":"3343236872","quality":"high"}')
echo "no_key_resolve=$CODE"
TOKEN=$(grep '^PUBLIC_TOKEN=' "$ENVF" | cut -d= -f2-)
curl -s http://127.0.0.1:18083/yieyu/v1/admin/status -H "x-yieyu-key: $TOKEN" > /tmp/yieyu-status.json
cat /tmp/yieyu-status.json; echo
if [ "$CODE" = "401" ] && grep -q '"cache_songs"' /tmp/yieyu-status.json; then
  echo MAX_KEYS_OK
else
  echo MAX_KEYS_STATUS_UNEXPECTED; exit 1
fi
