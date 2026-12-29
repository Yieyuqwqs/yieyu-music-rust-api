#!/bin/bash
# 更新清单自动同步：装 systemd timer 每10分钟对齐 ci-latest 最新包。
set -e
got=""
for host in gh-proxy.com ghfast.top; do
  echo "try $host"
  if curl -fL --connect-timeout 15 --max-time 120 -o /usr/local/bin/sync_update_manifest.py "https://$host/https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/main/deploy/sync_update_manifest.py"; then got=1; break; fi
done
if [ -z "$got" ]; then
  curl -fL --connect-timeout 15 --max-time 120 -o /usr/local/bin/sync_update_manifest.py "https://raw.githubusercontent.com/Yieyuqwqs/yieyu-music-rust-api/main/deploy/sync_update_manifest.py"
fi
chmod +x /usr/local/bin/sync_update_manifest.py
cat > /etc/systemd/system/yieyu-update-sync.service <<'EOF'
[Unit]
Description=Yieyu update manifest autosync
After=network-online.target
[Service]
Type=oneshot
ExecStart=/usr/bin/python3 /usr/local/bin/sync_update_manifest.py
EOF
cat > /etc/systemd/system/yieyu-update-sync.timer <<'EOF'
[Unit]
Description=Run yieyu update manifest autosync every 10 minutes
[Timer]
OnBootSec=2min
OnUnitActiveSec=10min
Persistent=true
[Install]
WantedBy=timers.target
EOF
systemctl daemon-reload
systemctl enable --now yieyu-update-sync.timer
python3 /usr/local/bin/sync_update_manifest.py || true
sleep 1
curl -s http://127.0.0.1:18082/healthz; echo
systemctl list-timers yieyu-update-sync.timer --no-pager
