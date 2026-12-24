"""用 Python 原版的压缩计划、整理动作和同名判断生成离线对照。"""
import argparse
import json
import sys
import unittest
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot.engine import _same_name, plan_compaction
from dsbot.memory import parse_review


def updates(raw):
    parsed = parse_review(raw)
    if parsed is None:
        return None
    cards, public, private = parsed

    def ops(group):
        return [[op.op, op.no, op.text, op.sensitive] for op in group]

    return [cards, ops(public), ops(private)]


def examples():
    plans = []
    sample = ["中文 🐟", '{"actions": []}', "很长的中文" * 30, "OK"]
    for n in (0, 1, 2, 3, 4, 9, 12, 14, 23, 24, 27, 32):
        turns = [sample[i % len(sample)] for i in range(n)]
        for force in (False, True):
            plans.append([turns, force, plan_compaction(turns, force=force)])
    for index in (0, -2):
        turns = sample * 8
        turns[index] = [{"type": "image_url", "image_url": {"detail": "high"}}] * 12
        for force in (False, True):
            plans.append([turns, force, plan_compaction(turns, force=force)])
    names = [
        ("明", "阿明", None), ("「小D」", "小d", None),
        ("阿明（同名的第 2 位）", "阿明", 1), ("阿明(同名的第 2 位)", "阿明", 2),
        ("阿明", "阿明", 2), ("超" * 31 + "…", "超" * 50, 1),
        ("…", "名字", None), ("Strasse", "Straße", 1),
    ]
    cases = [
        "[]", "不是 JSON", "{", "{}", "```json\n{\"cards\": []}\n```",
        '{"cards":[{"to":"#1","name":" 明 ","text":"喜欢春天"},{"to":true,"text":"错"}]}',
        '{"memory":[{"add":"散步"},{"edit":"2","text":"改变习惯"},{"remove":3}]}',
        '{"dm_memory":{"op":"add","text":"约定","sensitive":false}}',
        '结果：{"private_memory":[{"edit":3,"sensitive":true}]}。',
        '{"私信记忆":{"remove":"第3条"},"cards":{"to":3,"text":"  "}}',
    ]
    return {"plans": plans, "names": [[*a, _same_name(*a)] for a in names],
            "updates": [[raw, updates(raw)] for raw in cases]}


class CompactReference(unittest.TestCase):
    def test_examples(self):
        rows = examples()
        self.assertEqual(sum(map(len, rows.values())), 46)
        self.assertEqual(rows["updates"][6][1][1][-1][:2], ["delete", 3])
        self.assertEqual(rows["plans"][-2][-1], 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(examples(), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
