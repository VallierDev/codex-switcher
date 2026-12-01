#!/usr/bin/env python3
"""Read-only empty-response distribution. Times displayed in Asia/Taipei (UTC+8)."""
import argparse
import collections
import datetime as dt
import json
import pathlib
import re

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("--log", type=pathlib.Path, default=pathlib.Path.home() / ".codex-switcher/proxy.log")
parser.add_argument("--since", help="ISO 8601, e.g. 2026-11-30T16:00:00+08:00")
parser.add_argument("--minutes", type=int, default=10)
args = parser.parse_args()
if args.minutes < 1:
    parser.error("--minutes must be positive")
zone = dt.timezone(dt.timedelta(hours=8))
since = dt.datetime.fromisoformat(args.since) if args.since else None
if since and since.tzinfo is None:
    since = since.replace(tzinfo=zone)
buckets = collections.Counter()
legacy = 0
for line in args.log.open(errors="replace"):
    if "[ChatInbound] 空响应" not in line:
        continue
    match = re.match(r"\[([^]]+)\]", line)
    try:
        when = dt.datetime.fromisoformat(match[1]).astimezone(zone)
    except (ValueError, TypeError):
        legacy += 1
        continue
    if since and when < since:
        continue
    try:
        event = json.loads(line[line.index("{"):])
    except (ValueError, json.JSONDecodeError):
        continue
    seconds = args.minutes * 60
    bucket = dt.datetime.fromtimestamp(int(when.timestamp()) // seconds * seconds, zone)
    outcome = "retry" if event.get("retrying") else "empty_502"
    buckets[(bucket.isoformat(timespec="minutes"), event.get("account_id", "unknown"), event.get("model", "unknown"), outcome)] += 1
print("time(+08:00)\taccount_id\tmodel\toutcome\tcount")
for key, count in sorted(buckets.items()):
    print(*key, count, sep="\t")
if legacy:
    print(f"# {legacy} older empty-response lines have no timestamp; cannot assign them a time bucket.")
