"""Python 和 Rust 共用的消息分段样例。用 --export 将 Python 输出交给 Rust 离线比对。"""

import argparse
import json
import random
import sys
import unittest
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot.textutil import split_for_discord

FIXTURE = Path(__file__).with_name("fixtures") / "discord_split.json"


def examples():
    yield from json.loads(FIXTURE.read_text(encoding="utf-8"))

    # 用实际的 2000 字上限。长字符串留在代码里构造，方便核对切分位置。
    full = "甲" * 2000
    exact = "甲" * 1999 + "🐟"
    first = "甲" * 1900 + "乙" * 100
    line = "乙" * 1000
    yield {"name": "exact", "text": exact, "expected": [exact]}
    yield {"name": "one_over", "text": full + "🐟", "expected": [full, "🐟"]}
    yield {"name": "long_reply", "text": first + "乙" * 300, "expected": [first, "乙" * 300]}
    yield {"name": "combining", "text": "e\u0301" * 1001, "expected": ["e\u0301" * 1000, "e\u0301"]}
    yield {"name": "two_lines", "text": line + "\n" + line, "expected": [line, line]}
    block = "```rust\n" + line + "\n```"
    yield {"name": "code", "text": "```rust\n" + line + "\n" + line + "\n```", "expected": [block, block]}


def extra_inputs():
    # 语言名超过 32 字时，续段只保留围栏。
    for length in (32, 33, 2100):
        yield {"name": f"language_{length}", "text": "```" + "语" * length + "\n" + "x" * 2300 + "\n```"}

    rng = random.Random(306)
    for i in range(100):
        limit = rng.choice([32, 64, 2000])
        lines = []
        for _ in range(rng.randint(2, 12)):
            letters = "".join(rng.choices("中Ab 🐟👩\u200d💻e\u0301\t\r", k=rng.randint(0, limit + 1)))
            lines.append(rng.choice([letters, letters, "", "```py", "```"]))
        yield {"name": f"mixed_{i}", "text": "\n".join(lines), "limit": limit}


def split(case):
    if "limit" in case:
        return split_for_discord(case["text"], case["limit"])
    return split_for_discord(case["text"])


class SplitForDiscord(unittest.TestCase):
    def test_shared_examples(self):
        for case in examples():
            with self.subTest(name=case["name"]):
                self.assertEqual(split(case), case["expected"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        cases = [*examples(), *extra_inputs()]
        for case in cases:
            case["expected"] = split(case)
        args.export.write_text(json.dumps(cases, ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
