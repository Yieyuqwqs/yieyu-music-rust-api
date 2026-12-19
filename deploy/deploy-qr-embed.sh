#!/bin/bash
# 扫码页二维码内嵌：不走境外CDN。只服务端，不出APK。
set -e
SHA="03ea7aa711972c4831ae6c0eac31c315e056d64dd7c8fb6e1d0142c0ed0e1ab0"
PIN="4fca52bed7860aeb90860c2f51617374cae77c92"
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
curl -s http://127.0.0.1:18083/yieyu/v1/accounts/netease/qr/page -o /tmp/qrpage.html
wc -c /tmp/qrpage.html
if grep -q jsdelivr /tmp/qrpage.html; then echo QR_CDN_STILL_THERE; exit 1; fi
grep -q "var QRCode" /tmp/qrpage.html && echo MAX_QR_EMBED_OK
