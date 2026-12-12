#!/usr/bin/env python3
"""分析 Codex Switcher 并发日志，判断上游拒绝是「我们打太多」还是「上游自己过载」。

日志：~/.codex-switcher/concurrency-logs/events-YYYY-MM-DD.jsonl（每台跑代理的机器各一份）。

用法：
  python3 scripts/analyze-concurrency.py                      # 本机最近 24 小时
  python3 scripts/analyze-concurrency.py --hours 3
  python3 scripts/analyze-concurrency.py --ssh mux-mini-ecs   # 读 MiniMac Server 的日志
  python3 scripts/analyze-concurrency.py path/to/events-*.jsonl
  python3 scripts/analyze-concurrency.py --json               # 机器可读结果
"""

import argparse
import glob
import json
import os
import re
import subprocess
import sys
from collections import Counter, defaultdict
from datetime import datetime, timedelta, timezone

REJECT_PATTERN = re.compile(
    r"overload|capacity|rate_limit|slow_down|too_many|usage_limit|insufficient_quota|"
    r"http_429|http_503|upstream_http_429|upstream_http_503|ws_reject_",
    re.I,
)
CAPACITY_PATTERN = re.compile(r"overload|capacity|slow_down|http_503|upstream_http_503", re.I)
RATE_PATTERN = re.compile(r"rate_limit|too_many|http_429|upstream_http_429", re.I)
QUOTA_PATTERN = re.compile(r"usage_limit|insufficient_quota|quota", re.I)

CONC_BUCKETS = [(1, 1), (2, 2), (3, 4), (5, 8), (9, 16), (17, 10**9)]
RATE_BUCKETS = [(0, 5), (6, 15), (16, 30), (31, 60), (61, 120), (121, 10**9)]


def bucket_label(value, buckets):
    for lo, hi in buckets:
        if lo <= value <= hi:
            return f"{lo}" if lo == hi else (f"{lo}+" if hi >= 10**9 else f"{lo}-{hi}")
    return "?"


def parse_ts(text):
    try:
        return datetime.fromisoformat(text)
    except (TypeError, ValueError):
        return None


def load_lines(args):
    if args.ssh:
        cmd = "cat ~/.codex-switcher/concurrency-logs/events-*.jsonl 2>/dev/null"
        out = subprocess.run(["ssh", "-o", "ConnectTimeout=10", args.ssh, cmd], capture_output=True, text=True, timeout=300)
        yield from out.stdout.splitlines()
        return
    paths = []
    for p in args.paths or [os.path.expanduser("~/.codex-switcher/concurrency-logs")]:
        paths.extend(sorted(glob.glob(os.path.join(p, "events-*.jsonl"))) if os.path.isdir(p) else glob.glob(p))
    for path in paths:
        with open(path, encoding="utf-8", errors="replace") as f:
            yield from f


def error_codes(event):
    codes = [e.get("code") or "" for e in event.get("errors") or []]
    status = event.get("status")
    if not codes and status and status >= 400:
        codes.append(f"http_{status}")
    return codes


def classify(event):
    codes = error_codes(event)
    joined = " ".join(codes)
    if any(CAPACITY_PATTERN.search(c) for c in codes):
        return "capacity"
    if any(RATE_PATTERN.search(c) for c in codes):
        return "rate_limit"
    if any(QUOTA_PATTERN.search(c) for c in codes):
        return "quota"
    if joined:
        return "other_error"
    if event.get("end") in ("failed", "error", "incomplete"):
        return "other_error"
    return "ok"


class Group:
    __slots__ = ("total", "rejected", "by_class")

    def __init__(self):
        self.total = 0
        self.rejected = 0
        self.by_class = Counter()

    def add(self, cls):
        self.total += 1
        self.by_class[cls] += 1
        if cls in ("capacity", "rate_limit", "quota"):
            self.rejected += 1

    def rate(self):
        return self.rejected / self.total if self.total else 0.0

    def row(self, key):
        return {
            "key": key,
            "total": self.total,
            "rejected": self.rejected,
            "reject_rate": round(self.rate(), 3),
            "capacity": self.by_class["capacity"],
            "rate_limit": self.by_class["rate_limit"],
            "quota": self.by_class["quota"],
            "other_error": self.by_class["other_error"],
        }


def grouped(rows, key_fn):
    groups = defaultdict(Group)
    for ev, cls in rows:
        groups[key_fn(ev)].add(cls)
    return groups


def analyze(args):
    since = datetime.now(timezone.utc) - timedelta(hours=args.hours) if args.hours else None
    reqs, ws_rejects, handshake_errors, handshake_retries, ws_conns, minutes = [], [], [], [], [], []
    for line in load_lines(args):
        line = line.strip()
        if not line:
            continue
        try:
            ev = json.loads(line)
        except json.JSONDecodeError:
            continue
        ts = parse_ts(ev.get("ts"))
        if since and (ts is None or ts < since):
            continue
        ev["_ts"] = ts
        kind = ev.get("type")
        if kind == "req":
            reqs.append(ev)
        elif kind == "ws_reject":
            ws_rejects.append(ev)
        elif kind == "ws_handshake_error":
            handshake_errors.append(ev)
        elif kind == "ws_handshake_retry":
            handshake_retries.append(ev)
        elif kind == "ws_conn":
            ws_conns.append(ev)
        elif kind == "minute":
            minutes.append(ev)

    rows = [(ev, classify(ev)) for ev in reqs]
    # WS 握手直接被拒（代理重试后仍失败返回给客户端）也算一次被拒的尝试。
    for ev in ws_rejects:
        fake = dict(ev, errors=[{"code": f"ws_reject_{ev.get('status')}"}], conc=None)
        rows.append((fake, "capacity" if ev.get("status") in (502, 503) else "rate_limit" if ev.get("status") == 429 else "other_error"))

    overall = Group()
    for _, cls in rows:
        overall.add(cls)

    def conc_of(ev, key):
        v = ev.get(key)
        return bucket_label(v, CONC_BUCKETS) if isinstance(v, int) else "未知"

    req_rows = [(ev, cls) for ev, cls in rows if ev.get("type") == "req"]
    result = {
        "range": {
            "from": min((e["_ts"] for e, _ in rows if e.get("_ts")), default=None),
            "to": max((e["_ts"] for e, _ in rows if e.get("_ts")), default=None),
        },
        "overall": overall.row("全部"),
        "ws_handshake": {
            "errors": len(handshake_errors),
            "rejected_to_client": len(ws_rejects),
            "retries": Counter(r.get("result") for r in handshake_retries),
            "error_samples": Counter((e.get("error") or "")[:120] for e in handshake_errors).most_common(5),
        },
        "proxy_internal_retries": Counter(
            v for ev in reqs for k, v in (ev.get("upstream") or {}).items() if k in ("proxy_retry", "proxy_switch")
        ),
        "by_conc": grouped(req_rows, lambda e: conc_of(e, "conc")),
        "by_conc_source": grouped(req_rows, lambda e: conc_of(e, "conc_source")),
        "by_conc_account": grouped(req_rows, lambda e: conc_of(e, "conc_account")),
        "by_starts_60s": grouped(req_rows, lambda e: bucket_label(e.get("starts_60s") or 0, RATE_BUCKETS)),
        "by_attempt": grouped(
            req_rows,
            lambda e: "代理重发" if str((e.get("upstream") or {}).get("proxy_retry", "")).startswith("ws_overload_resend") else "客户端发起",
        ),
        "by_source": grouped(rows, lambda e: f"{e.get('source')} · {e.get('client')}"),
        "by_model": grouped(req_rows, lambda e: e.get("model") or "未知"),
        "by_account": grouped(
            req_rows,
            lambda e: f"{e.get('account_name') or (e.get('account') or '未知')[:8]} ({e.get('plan') or '?'})",
        ),
        "by_hour": grouped(rows, lambda e: e["_ts"].astimezone().strftime("%m-%d %H:00") if e.get("_ts") else "?"),
        "error_codes": Counter(c for ev, _ in rows for c in error_codes(ev)),
        "error_samples": {},
        "sessions": {},
        "ttfb": {},
    }
    samples = defaultdict(list)
    for ev, _ in rows:
        for err in ev.get("errors") or []:
            msg = err.get("msg")
            if msg and len(samples[err.get("code")]) < 3 and msg not in samples[err.get("code")]:
                samples[err.get("code")].append(msg)
    result["error_samples"] = dict(samples)

    # 同一会话的连续被拒：客户端重试链。
    per_session = defaultdict(list)
    for ev, cls in rows:
        if ev.get("session"):
            per_session[ev["session"]].append(cls)
    chains = Counter()
    for classes in per_session.values():
        run = best = 0
        for cls in classes:
            run = run + 1 if cls in ("capacity", "rate_limit") else 0
            best = max(best, run)
        if best:
            chains[bucket_label(best, [(1, 1), (2, 2), (3, 5), (6, 10), (11, 10**9)])] += 1
    result["sessions"] = {"total": len(per_session), "longest_reject_streak": chains}

    ok_ttfb = sorted(ev["ttfb_ms"] for ev, cls in req_rows if cls == "ok" and isinstance(ev.get("ttfb_ms"), int))
    bad_ttfb = sorted(ev["ttfb_ms"] for ev, cls in req_rows if cls != "ok" and isinstance(ev.get("ttfb_ms"), int))
    def pct(values, p):
        return values[min(len(values) - 1, int(len(values) * p))] if values else None
    result["ttfb"] = {
        "ok_p50": pct(ok_ttfb, 0.5), "ok_p90": pct(ok_ttfb, 0.9),
        "rejected_p50": pct(bad_ttfb, 0.5), "rejected_p90": pct(bad_ttfb, 0.9),
    }
    result["peak_conc"] = max((m.get("peak") or 0 for m in minutes), default=None)
    result["verdict"] = verdict(result, req_rows)
    return result


def verdict(result, req_rows):
    lines = []
    total = result["overall"]["total"]
    if total < 20:
        return [f"样本太少（{total} 次尝试），先多攒一些数据再下结论。"]
    def rate_where(pred):
        g = Group()
        for ev, cls in req_rows:
            if pred(ev):
                g.add(cls)
        return g
    low = rate_where(lambda e: isinstance(e.get("conc"), int) and e["conc"] <= 2)
    high = rate_where(lambda e: isinstance(e.get("conc"), int) and e["conc"] >= 5)
    calm = rate_where(lambda e: (e.get("starts_60s") or 0) <= 5)
    busy = rate_where(lambda e: (e.get("starts_60s") or 0) >= 30)
    codes = result["error_codes"]
    capacity = sum(v for k, v in codes.items() if CAPACITY_PATTERN.search(k))
    rate = sum(v for k, v in codes.items() if RATE_PATTERN.search(k))
    turn_rate = sum(v for k, v in codes.items() if "turn_rate" in k)

    lines.append(
        f"总体：{total} 次尝试，被拒 {result['overall']['rejected']} 次（{result['overall']['reject_rate']:.0%}）；"
        f"容量类 {capacity}、限流类 {rate}（其中 turn_rate_limit {turn_rate}）。"
    )
    if low.total >= 10:
        lines.append(f"低并发（≤2）时被拒率 {low.rate():.0%}（{low.total} 次）。")
    if high.total >= 10:
        lines.append(f"高并发（≥5）时被拒率 {high.rate():.0%}（{high.total} 次）。")
    if calm.total >= 10 and busy.total >= 10:
        lines.append(f"前 60 秒 ≤5 个请求时被拒率 {calm.rate():.0%}；≥30 个时 {busy.rate():.0%}。")

    if low.total >= 10 and low.rate() >= 0.2 and (high.total < 10 or high.rate() < low.rate() * 1.5):
        lines.append("判断：低并发时也大量被拒，且并发升高后被拒率没有明显上升 → 主要是上游自身容量问题，不是我们请求太多。")
    elif high.total >= 10 and low.total >= 10 and high.rate() >= max(low.rate() * 2, low.rate() + 0.15):
        lines.append("判断：并发越高被拒越多 → 我们自己的并发/突发是重要原因，应限制同时在跑的请求数。")
    elif busy.total >= 10 and calm.total >= 10 and busy.rate() >= max(calm.rate() * 2, calm.rate() + 0.15):
        lines.append("判断：短时间请求越密被拒越多 → 突发速率触发限流，应给请求加间隔/排队。")
    else:
        lines.append("判断：并发高低之间差异不明显，需要更多高负载时段的数据对照。")

    accounts = [g for g in result["by_account"].values() if g.total >= 10]
    if len(accounts) >= 2:
        rates = sorted(g.rate() for g in accounts)
        if rates[-1] - rates[0] >= 0.3:
            lines.append("各账号被拒率差异很大 → 部分账号可能被单独限流/降权，看「按账号」表。")
        else:
            lines.append("各账号被拒率接近 → 不是个别账号的问题。")
    return lines


def to_jsonable(obj):
    if isinstance(obj, dict):
        return {k: to_jsonable(v) for k, v in obj.items()}
    if isinstance(obj, Group):
        return obj.row(None)
    if isinstance(obj, Counter):
        return dict(obj.most_common())
    if isinstance(obj, (list, tuple)):
        return [to_jsonable(v) for v in obj]
    if isinstance(obj, datetime):
        return obj.isoformat()
    return obj


def print_table(title, groups, order=None, limit=20):
    if not groups:
        return
    print(f"\n## {title}")
    print(f"{'分组':<44} {'尝试':>6} {'被拒':>6} {'被拒率':>7} {'容量':>5} {'限流':>5} {'额度':>5} {'其他':>5}")
    keys = order or sorted(groups, key=lambda k: -groups[k].total)
    for key in [k for k in keys if k in groups][:limit]:
        r = groups[key].row(key)
        print(f"{str(key)[:44]:<44} {r['total']:>6} {r['rejected']:>6} {r['reject_rate']:>7.0%} "
              f"{r['capacity']:>5} {r['rate_limit']:>5} {r['quota']:>5} {r['other_error']:>5}")


def main():
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("paths", nargs="*", help="日志文件或目录（默认本机日志目录）")
    ap.add_argument("--hours", type=float, default=24, help="只看最近 N 小时（0 = 全部）")
    ap.add_argument("--ssh", help="从远程主机读取日志，如 mux-mini-ecs")
    ap.add_argument("--json", action="store_true", help="输出 JSON")
    args = ap.parse_args()
    result = analyze(args)
    if args.json:
        json.dump(to_jsonable(result), sys.stdout, ensure_ascii=False, indent=2, default=str)
        print()
        return

    rng = result["range"]
    print(f"# 并发与拒绝分析  {rng['from']} → {rng['to']}")
    for line in result["verdict"]:
        print(f"- {line}")
    o = result["overall"]
    print(f"\n尝试 {o['total']}，被拒 {o['rejected']}（{o['reject_rate']:.0%}），分钟峰值并发 {result['peak_conc']}")
    print(f"首字节耗时 ms：成功 p50={result['ttfb']['ok_p50']} p90={result['ttfb']['ok_p90']}；"
          f"被拒 p50={result['ttfb']['rejected_p50']} p90={result['ttfb']['rejected_p90']}")
    hs = result["ws_handshake"]
    print(f"WS 握手：上游拒绝 {hs['errors']} 次，最终回给客户端失败 {hs['rejected_to_client']} 次，代理重试结果 {dict(hs['retries'])}")
    if result["proxy_internal_retries"]:
        print(f"代理内部重试/切号（客户端看不到）：{dict(result['proxy_internal_retries'])}")

    conc_order = [bucket_label(lo, CONC_BUCKETS) for lo, _ in CONC_BUCKETS] + ["未知"]
    rate_order = [bucket_label(lo, RATE_BUCKETS) for lo, _ in RATE_BUCKETS]
    print_table("按开始时全局并发", result["by_conc"], conc_order)
    print_table("按开始时同来源并发", result["by_conc_source"], conc_order)
    print_table("按开始时同账号并发", result["by_conc_account"], conc_order)
    print_table("按前 60 秒请求数（突发程度）", result["by_starts_60s"], rate_order)
    print_table("按发起方（代理内部重发对客户端不可见）", result["by_attempt"])
    print_table("按来源 · 客户端", result["by_source"])
    print_table("按模型", result["by_model"])
    print_table("按账号（套餐）", result["by_account"])
    print_table("按小时", result["by_hour"], sorted(result["by_hour"]), limit=48)

    print("\n## 错误码")
    for code, n in result["error_codes"].most_common(15):
        print(f"{n:>6}  {code}")
        for msg in result["error_samples"].get(code, [])[:2]:
            print(f"        └ {msg[:160]}")
    if hs["error_samples"]:
        print("\n## WS 握手错误原文")
        for msg, n in hs["error_samples"]:
            print(f"{n:>6}  {msg}")
    s = result["sessions"]
    if s["total"]:
        print(f"\n## 会话重试链（{s['total']} 个会话，最长连续被拒次数分布）")
        for k, n in sorted(s["longest_reject_streak"].items()):
            print(f"{n:>6}  连续 {k} 次")


if __name__ == "__main__":
    main()
