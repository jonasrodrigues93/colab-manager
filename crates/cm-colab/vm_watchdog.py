#!/usr/bin/env python3
"""Dead-man switch that runs on the Colab VM.

If no heartbeat arrives for --timeout seconds, release this VM through Colab's
unassign endpoint (the same call `colab stop` makes).
"""

import argparse
import json
import os
import sys
import time
import urllib.error
import urllib.request

DOMAIN = "https://colab.research.google.com"
XSSI_PREFIX = ")]}'\n"


def log(msg: str) -> None:
    print(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {msg}", flush=True)


def read_heartbeat(path: str):
    try:
        mtime = os.stat(path).st_mtime
        with open(path) as f:
            return mtime, json.load(f)
    except (OSError, ValueError):
        return None, None


def call(method: str, url: str, token: str, extra_headers=None) -> dict:
    headers = {
        "Authorization": f"Bearer {token}",
        "Accept": "application/json",
        "X-Colab-Client-Agent": "colab-cli",
    }
    headers.update(extra_headers or {})
    data = None
    if method == "POST":
        data = b"{}"
        headers["Content-Type"] = "application/json"
    req = urllib.request.Request(url, data=data, method=method, headers=headers)
    with urllib.request.urlopen(req, timeout=30) as resp:
        body = resp.read().decode()
    if body.startswith(XSSI_PREFIX):
        body = body[len(XSSI_PREFIX):]
    return json.loads(body) if body.strip() else {}


def unassign(endpoint: str, token: str) -> None:
    url = f"{DOMAIN}/tun/m/unassign/{endpoint}?authuser=0"
    xsrf = call("GET", url, token)["token"]
    call("POST", url, token, {"X-Goog-Colab-Token": xsrf})


def main() -> int:
    p = argparse.ArgumentParser()
    p.add_argument("--heartbeat", default="/content/cm/heartbeat.json")
    p.add_argument("--timeout", type=int, default=300, help="seconds without heartbeat")
    p.add_argument("--check", type=int, default=15, help="seconds between checks")
    p.add_argument("--dry-run", action="store_true", help="log instead of unassigning")
    args = p.parse_args()

    started = time.time()
    log(
        f"watchdog up: timeout={args.timeout}s check={args.check}s "
        f"heartbeat={args.heartbeat} dry_run={args.dry_run}"
    )

    while True:
        mtime, data = read_heartbeat(args.heartbeat)
        last = mtime if mtime is not None else started
        idle = time.time() - last

        if idle <= args.timeout:
            time.sleep(args.check)
            continue

        log(f"no heartbeat for {idle:.0f}s (> {args.timeout}s): releasing VM")
        if not data or not data.get("token") or not data.get("endpoint"):
            log("ERROR: heartbeat has no token/endpoint; cannot unassign. Retrying.")
            time.sleep(args.check)
            continue
        if data.get("expires_at") and time.time() > data["expires_at"]:
            log("WARNING: token in heartbeat looks expired; trying anyway")

        if args.dry_run:
            log(f"DRY RUN: would unassign endpoint {data['endpoint']}")
            return 0
        try:
            unassign(data["endpoint"], data["token"])
            log("unassign accepted; VM should be released now")
            return 0
        except urllib.error.HTTPError as e:
            log(f"unassign failed: HTTP {e.code} {e.reason}: {e.read()[:300]!r}")
        except Exception as e:
            log(f"unassign failed: {type(e).__name__}: {e}")
        time.sleep(30)


if __name__ == "__main__":
    sys.exit(main())
