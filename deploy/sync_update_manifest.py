#!/usr/bin/env python3
"""把北京云服务更新清单自动对齐 GitHub ci-latest 最新包。

每 10 分钟由 systemd timer 跑一次：查 ci-latest 的 run 号、arm64 包
直链与 SHA256，和 /etc/yieyu-cloud.env 里的 UPDATE_* 对比，
只有更新时才改清单并重启云服务。查不到或数据不对就什么都不动。
"""
import argparse
import json
import os
import shutil
import subprocess
import sys
import urllib.request

API = "https://api.github.com/repos/Yieyuqwqs/yieyu-music-app/releases/tags/ci-latest"
ASSET = "app-arm64-v8a-release.apk"
ENV_PATH = "/etc/yieyu-cloud.env"


def parse_run(body):
    marker = "run #"
    start = body.find(marker)
    if start < 0:
        raise ValueError("release body 里没有 run 号")
    digits = ""
    for ch in body[start + len(marker):]:
        if not ch.isdigit():
            break
        digits += ch
    if not digits:
        raise ValueError("run 号为空")
    return int(digits)


def latest(fixture):
    if fixture:
        with open(fixture, encoding="utf-8") as f:
            data = json.load(f)
    else:
        req = urllib.request.Request(API, headers={"User-Agent": "yieyu-update-sync"})
        with urllib.request.urlopen(req, timeout=20) as resp:
            data = json.load(resp)
    run = parse_run(data.get("body") or "")
    asset = next((a for a in data.get("assets", []) if a.get("name") == ASSET), None)
    if asset is None:
        raise ValueError("ci-latest 里没有 arm64 包")
    url = asset.get("browser_download_url") or ""
    digest = (asset.get("digest") or "").removeprefix("sha256:")
    if not url.startswith("https://github.com/"):
        raise ValueError("下载地址不是 GitHub https")
    if len(digest) != 64 or any(c not in "0123456789abcdef" for c in digest):
        raise ValueError("SHA256 形态不对")
    if not asset.get("size"):
        raise ValueError("包大小为空")
    return run, url, digest, asset["size"]


def read_env(path):
    lines = []
    values = {}
    if os.path.exists(path):
        with open(path, encoding="utf-8") as f:
            lines = f.read().splitlines()
        for line in lines:
            if "=" in line and not line.startswith("#"):
                key, value = line.split("=", 1)
                values[key.strip()] = value.strip()
    return lines, values


def cloud_service():
    out = subprocess.run(
        ["systemctl", "list-units", "--type=service", "--no-legend"],
        capture_output=True, text=True, timeout=20,
    ).stdout
    for line in out.splitlines():
        name = line.split()[0] if line.split() else ""
        if "cloud" in name:
            return name
    raise RuntimeError("没找到名字带 cloud 的服务 不动清单")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--env", default=ENV_PATH)
    ap.add_argument("--fixture", help="本地 JSON 测试用")
    ap.add_argument("--no-restart", action="store_true")
    args = ap.parse_args()

    run, url, digest, size = latest(args.fixture)
    version_code = run * 10
    lines, values = read_env(args.env)
    current = int(values.get("UPDATE_VERSION_CODE") or 0)
    if version_code < current:
        print(f"清单已是更新的 {current} 线上 run #{run} 更旧 跳过")
        return 0
    if version_code == current and values.get("UPDATE_SHA256") == digest:
        print(f"清单已对齐 CI{run} 不用动")
        return 0

    service = None if args.no_restart else cloud_service()
    kept = [l for l in lines if not l.startswith("UPDATE_")]
    kept += [
        f"UPDATE_VERSION_CODE={version_code}",
        f"UPDATE_VERSION_NAME=0.0.0.1 ({run})",
        f"UPDATE_URL={url}",
        f"UPDATE_NOTES=CI {run}",
        "UPDATE_FORCE=false",
        f"UPDATE_SHA256={digest}",
    ]
    if os.path.exists(args.env):
        shutil.copy2(args.env, args.env + ".bak")
    tmp = args.env + ".tmp"
    with open(tmp, "w", encoding="utf-8") as f:
        f.write("\n".join(kept) + "\n")
    os.chmod(tmp, 0o600)
    os.replace(tmp, args.env)
    print(f"清单已同步 CI{run} 包 {size} 字节 SHA256 {digest[:12]}…")
    if service:
        subprocess.run(["systemctl", "restart", service], check=True, timeout=60)
        print(f"已重启 {service}")
    return 0


if __name__ == "__main__":
    try:
        sys.exit(main())
    except Exception as exc:  # 查不到就保持旧清单 绝不写坏
        print(f"同步失败 保持旧清单: {exc}", file=sys.stderr)
        sys.exit(1)
