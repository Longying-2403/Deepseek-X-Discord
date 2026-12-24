"""用当前 Python 实现生成 UTC 峰谷计价、工具费用和滑动窗口的离线对照。"""

import argparse
import json
import sys
import unittest
from dataclasses import asdict
from datetime import datetime, timezone
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot.models import Usage
from dsbot.pricing import Pricing
from dsbot.quota import SlidingWindow

MONDAY = datetime(2026, 10, 5, tzinfo=timezone.utc).timestamp()


def prices(overrides):
    pricing = Pricing(**overrides)
    usage = Usage(prompt_tokens=30000, hit=28500, miss=1500, output=300, reasoning=42)
    # 遍历整周，特别检查整点前后一微秒和舍入到下一秒的情况。
    times = [MONDAY + hour * 3600 for hour in range(7 * 24)]
    for start, end in pricing.peak_hours_utc:
        for hour in (start, end):
            times.extend(MONDAY + hour * 3600 + delta for delta in (-1e-6, -4e-7, 1e-6))
    return {
        "overrides": overrides,
        "usage": asdict(usage),
        "tokens": [(ts, pricing.is_peak(ts), pricing.cost(usage, ts)) for ts in times],
        "tools": [(n, pricing.search_cost(n), pricing.fetch_cost(n)) for n in (-1, 0, 1, 11, 1000)],
    }


def events():
    w = SlidingWindow()
    steps = []

    def allow(user, limit, now, window=60):
        allowed = w.allow(user, limit, window, now)
        steps.append({"key": user, "limit": limit, "window": window, "now": now, "allowed": allowed})

    def prune(now):
        w.prune(60, now)
        steps.append({"window": 60, "now": now})

    allow(1, 2, 0)
    allow(1, 2, 1)
    allow(1, 2, 2)
    allow(2, 1, 2)
    allow(3, 0, 2)
    allow(1, 2, 59.999)
    allow(1, 2, 60)
    allow(1, 1, 61)
    prune(62)
    # 延长窗口检查上一步是否只清除了过期用户。
    allow(2, 1, 62, 600)
    allow(1, 1, 62, 600)
    prune(122)
    allow(1, 1, 122, 600)
    return steps


def cases():
    custom = dict(
        cache_hit=0.01, cache_miss=0.5, output=2.5, offpeak_factor=0.25,
        peak_hours_utc=[(0, 2), (18, 24)], search_per_1000=2.0, fetch_per_1000=1.5,
    )
    return {"prices": [prices({}), prices(custom)], "events": events()}


class Rates(unittest.TestCase):
    def test_reference(self):
        data = cases()
        allowed = [e["allowed"] for e in data["events"] if "allowed" in e]
        self.assertEqual(allowed, [True, True, False, True, False, False, True, False, True, False, True])
        default, custom = data["prices"]
        for price, peak_hours in ((default, 7), (custom, 8)):
            self.assertEqual(sum(peak for _, peak, _ in price["tokens"][:168]), 5 * peak_hours)
        self.assertEqual(custom["tools"][-1], (1000, 2.0, 1.5))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(cases()), encoding="utf-8")
    else:
        unittest.main()
