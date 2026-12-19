#!/bin/bash
# 填入页只留建钥匙：删 CK/CDK 入口，只剩主密钥加一人一钥匙建钥匙出预填脚本。
# 只服务端，不出 APK。后端 admin/cookies、admin/golden 接口保留，页面不再露。
set -e
SHA="13dfce108ce74c68379342800e601eaba9608d180f2037c08d3aa89c09bac718"
PIN="5e38ede7f8088c741352038f681cefe0fba05a00"
mkdir -p /opt/yieyu-music-rust-api/song-cache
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
curl -s http://127.0.0.1:18083/yieyu/v1/admin/fill > /tmp/yieyu-fill.html
wc -c /tmp/yieyu-fill.html
CODE=$(curl -s -o /dev/null -w '%{http_code}' -X POST http://127.0.0.1:18083/yieyu/v1/resolve -H 'Content-Type: application/json' -d '{"platform":"netease","track_id":"3343236872","quality":"high"}')
echo "no_key_resolve=$CODE"
if [ "$CODE" = "401" ] && grep -q '一人一钥匙' /tmp/yieyu-fill.html && grep -q '建钥匙出脚本' /tmp/yieyu-fill.html && ! grep -q 'CK' /tmp/yieyu-fill.html && ! grep -q 'CDK' /tmp/yieyu-fill.html; then
  echo MAX_FILL_KEYS_ONLY_OK
else
  echo MAX_FILL_KEYS_ONLY_UNEXPECTED; exit 1
fi
