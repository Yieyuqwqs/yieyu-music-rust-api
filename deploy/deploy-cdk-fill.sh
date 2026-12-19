#!/bin/bash
# CDK/CK 填一次永久用：服务端填入页 + admin/golden 持久化 600 文件。只服务端，不出APK。
set -e
SHA="8635016499ed8c8cdf6780d398e8c2034f53abbb6912ae19386639b367cb60e9"
PIN="13e2c68df257d4246b918ffc5f4e632169515123"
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
TOKEN=$(grep -oP '^PUBLIC_TOKEN=\K.*' /etc/yieyu-music-rust-api.env || true)
echo "== CDK 状态（只回 has_cdk 不回值）"
curl -s http://127.0.0.1:18083/yieyu/v1/admin/golden -H "x-yieyu-key: $TOKEN"; echo
curl -s -o /dev/null -w 'fill_page_http=%{http_code}\n' http://127.0.0.1:18083/yieyu/v1/admin/fill
echo "填入页: http://47.93.170.110:18083/yieyu/v1/admin/fill"
echo MAX_CDK_FILL_OK
