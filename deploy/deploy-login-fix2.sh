#!/bin/bash
# 修网易登录态残缺：803响应体cookie合并MUSIC_U、csrf取__csrf真值、残缺不标授权。只服务端，不出APK。
set -e
SHA="3176415293c21d7d456dff923887b4c8d3cdaa00cb4b8dcc045df0c7b6eba506"
PIN="2ec6b013c9c088a5806f06c26ff70284bb93ffc2"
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
curl -s http://127.0.0.1:18083/yieyu/v1/accounts/netease/status -H "x-yieyu-key: $TOKEN" > /tmp/yieyu-status.json
cat /tmp/yieyu-status.json; echo
curl -sI http://127.0.0.1:18083/yieyu/v1/accounts/netease/qr/page | grep -i cache-control || true
if grep -q '"has_music_u":true' /tmp/yieyu-status.json; then
  echo MAX_LOGIN_FIX2_OK_HAS_MUSIC_U
elif grep -q '"has_music_u":false' /tmp/yieyu-status.json; then
  echo MAX_LOGIN_FIX2_DEPLOYED_RESCAN_NEEDED
else
  echo MAX_LOGIN_FIX2_STATUS_UNEXPECTED; exit 1
fi
