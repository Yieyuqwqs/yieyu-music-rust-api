#!/bin/bash
# 歌曲真实字节缓存：完整链后台落盘封顶2GB淘汰，重播走服务器缓存没VIP也能播。只服务端，不出APK。
set -e
SHA="507026364a17e38873b95c084f72ebf48c5687f27199363120cb9477fac3a7e6"
PIN="26898c987b79da0179ef3955ecc82458d43bbf28"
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
TOKEN=$(grep '^PUBLIC_TOKEN=' /etc/yieyu-music-rust-api.env | cut -d= -f2-)
curl -s http://127.0.0.1:18083/yieyu/v1/admin/status -H "x-yieyu-key: $TOKEN" > /tmp/yieyu-status.json
cat /tmp/yieyu-status.json; echo
if grep -q '"cache_max_bytes":2000000000' /tmp/yieyu-status.json; then
  echo MAX_SONG_CACHE_OK
else
  echo MAX_SONG_CACHE_STATUS_UNEXPECTED; exit 1
fi
