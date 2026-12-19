#!/bin/bash
# 金标网关串行重试版：源站间歇522，每档重试6次轮换主/http/api子域形态。只服务端，不出APK。
set -e
SHA="bbb990383142a5e19327daff317de90c06486d7ac8fa5f9fe689d7df39dbaedb"
PIN="86d3a0f42d1e365fdba6ddfbad3590ba8aa3eba3"
mkdir -p /opt/yieyu-music-rust-api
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
TOKEN=$(grep '^PUBLIC_TOKEN=' /etc/yieyu-music-rust-api.env | head -1 | cut -d= -f2-)
echo "== 山丘金标重试验收（每档6次，源站间歇522）"
curl -s --max-time 180 -X POST http://127.0.0.1:18083/yieyu/v1/resolve -H "x-yieyu-key: $TOKEN" -H 'Content-Type: application/json' -d '{"platform":"netease","track_id":"26598946","quality":"high","title":"山丘","artist":"李宗盛","duration_seconds":406}' > /tmp/yieyu-golden-retry.json
cat /tmp/yieyu-golden-retry.json; echo
if grep -q '"ok":true' /tmp/yieyu-golden-retry.json; then
  echo MAX_GOLDEN_403_OK
else
  echo MAX_GOLDEN_403_DEPLOYED_NO_STREAM
fi
