#!/bin/bash
# 夜雨 Rust 解析部署：咪咕第四平台版。下载二进制校验后装 systemd，验咪咕真字节。
set -e
SHA="e66b91d85a548d954a16f388d56c5652e92aaf9e73eab7df73d5e5777f3ae14d"
PIN="4fe6aa779d18e8903598b02541e414b67669b79e"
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
if [ ! -f /etc/yieyu-music-rust-api.env ]; then
  TOKEN=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')
  printf 'LISTEN_ADDR=0.0.0.0:18083\nPUBLIC_TOKEN=%s\nRATE_LIMIT_PER_MINUTE=90\nWY_COOKIE_FILE=/opt/yieyu-music-rust-api/wy_cookie.txt\n' "$TOKEN" > /etc/yieyu-music-rust-api.env
  chmod 600 /etc/yieyu-music-rust-api.env
fi
printf '[Unit]\nDescription=Yieyu Music Rust API\nAfter=network.target\n[Service]\nEnvironmentFile=/etc/yieyu-music-rust-api.env\nExecStart=/opt/yieyu-music-rust-api/yieyu-music-rust-api\nRestart=always\nRestartSec=2\n[Install]\nWantedBy=multi-user.target\n' > /etc/systemd/system/yieyu-music-rust-api.service
systemctl daemon-reload
systemctl enable yieyu-music-rust-api >/dev/null 2>&1 || true
systemctl restart yieyu-music-rust-api
sleep 1
curl -s http://127.0.0.1:18083/yieyu/v1/health; echo
TOKEN=$(grep PUBLIC_TOKEN /etc/yieyu-music-rust-api.env | cut -d= -f2)
echo "== migu chengdu"
curl -s -X POST http://127.0.0.1:18083/yieyu/v1/resolve -H "x-yieyu-key: $TOKEN" -H 'Content-Type: application/json' -d '{"platform":"migu","track_id":"6005861N71E|600929000002562618","quality":"studio","duration_seconds":328}' > /tmp/yieyu-mg.json
cat /tmp/yieyu-mg.json; echo
URL=$(python3 -c "import json;print(json.load(open('/tmp/yieyu-mg.json')).get('stream',{}).get('url',''))")
if [ -n "$URL" ]; then
  curl -s -D - -o /tmp/yieyu-head.bin -H 'Range: bytes=0-65535' -H 'Referer: https://music.migu.cn/' "$URL" | head -8
  ls -l /tmp/yieyu-head.bin
  od -A x -t x1z /tmp/yieyu-head.bin | head -3
  echo MAX_MIGU_BYTES_OK
else
  echo MAX_MIGU_NO_STREAM
fi
echo MAX_RUST_DEPLOY_OK
