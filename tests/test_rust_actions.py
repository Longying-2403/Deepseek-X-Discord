"""用 Python 生成动作、表情与记忆操作的期望结果。整个过程不写数据库。"""

import argparse
import json
import random
import sys
import unittest
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot.actions import complete_response, dump_actions, mentions_kinds, parse_response, salvage_response
from dsbot.prompts import SYSTEM_RULES


def inputs():
    yield from (
        "", "嗯", "{}", "null", "false", "[]", '{"type":"pass"}', '{"action":"PASS"}',
        '{"actions":" None "}', '{"actions":null}', '{"actions":1}', '{"actions":{}}',
        '```JSON\n[{"type":"message","message":"嗨"}]\n```',
        '好呀 {"type":"send","content":"来啦"} 完了',
        '{"type":"reply","messages":[" x "]}\n{"type":"read","to":2}',
        '{"type":"persona_card","text":"未闭合',
        '{"actions":[{"type":"REPLY","text":"  原文  "},{"type":"desktop","op":"open","app":"画板"}]}',
    )
    for line in SYSTEM_RULES.splitlines():
        if line.startswith("输出："):
            yield line.removeprefix("输出：")

    # 目标编号要严格校验，第一项存在但为空时，不能一律改用备用字段。
    for target in (None, False, 7, 1.0, 1.2, -1, "##3", "①", "１２", "1" * 19, 2**31 - 1, 2**31, -(2**31)):
        yield {"type": "say", "messages": "原样", "to": target, "quote": True}
        yield {"type": "人设卡", "to": target, "text": "新卡"}
        yield {"type": "dm_memory", "edit": target, "sensitive": False}
    for raw in (None, "全服", "默认", "类别", "server", "这里", "whole server", 42):
        yield {"type": "set_persona", "scope": raw, "undo": "对", "text": ""}
    for minutes in ("１５", "1_0", "１_２.５", "1__0", "_1", "1_", False):
        yield {"type": "提醒", "text": "喝水", "minutes": minutes, "at": "20:00"}
    for flag in (False, True, 0, 1, 1.0, None, "未指定", "不敏感", "敏感", " no ", "yes"):
        yield [
            {"type": "私信记忆", "add": " 临时称呼 ", "敏感": flag},
            {"type": "private_memory", "edit": "第3条", "secret": flag},
            {"type": "dm_note", "edit": "（3）", "private": flag, "text": "替换"},
            {"type": "note", "remove": "＃3"},
            {"type": "remember", "where": "＃闲聊", "about": "昨天"},
        ]

    long_code = "```python\n" + "print(123)\n" * 210 + "```"
    yield {"actions": {"type": "reply", "to": "#6", "messages": ["", long_code, 3, None, "继续"]}}
    yield [{"type": "reply", "text": "甲" * 11000}, {"type": "sticker", "name": "星星"},
           {"type": "emoji", "to": 7, "emoji": "👍"}, {"type": "memory", "add": "周五拍照"}]
    yield [{"type": "pass"}] * 8 + [{"type": "look_back", "from": "旧频道"}]
    yield [{"type": "music", "op": "remove", "index": [1, 1, "2", "稻香", "第2首", "2-4", True]},
           {"type": "点歌", "op": "删除", "n": list(range(10))}]
    for key, item in (
        ("reply", {"content": ["一", "二", "三"], "to": 2, "quote": True}),
        ("react", {"to": "#4", "emoji": "  👍 "}),
        ("send_sticker", {"sticker": "撒花", "quote": True, "to": 1}),
        ("表情包", {"meme": "鼓掌"}),
        ("image", {"q": ["风景", " 海边  ", 3]}),
        ("image", {"image": "图第2张"}),
        ("choose_image", {"pick": "#1"}),
        ("open", {"to": 10}),
        ("google", {"keywords": ["头", "尾", True, "字" * 210]}),
        ("remember", {"where": "# 频道", "keywords": "图片"}),
        ("查人设卡", {"user": "＠阿明"}),
        ("change_persona", {"persona": "新" * 8010}),
        ("set_card", {"to": 3, "card": "卡" * 4010}),
        ("memo", {"op": "add", "text": "周四"}),
        ("私信记忆", {"edit": 2, "private": False}),
        ("play", {"action": "queue", "song": "歌名"}),
        ("music", {"op": "remove", "index": 1, "query": "歌名优先"}),
        ("music", {"op": "remove"}),
        ("提醒", {"minutes": "1e-6", "what": " 喝   水 ", "users": ["@甲", "＠甲", "乙"], "where": "dm"}),
        ("timer", {"at": "11:00", "text": "碰面", "say": "  到了  "}),
        ("remind", {"op": "cancel", "text": "碰面"}),
        ("pc", {"op": "开", "program": "画板", "to": 8}),
        ("desktop", {"url": "https://example.org/"}),
    ):
        yield {"type": key, **item}

    rng = random.Random(306)
    pool = [
        {"type": "reply", "text": ["一", "二", "三"]},
        {"type": "sticker", "name": "星星"},
        {"type": "meme", "name": "猫"},
        {"type": "pick", "image": 1},
        {"type": "react", "emoji": "👀"},
        {"type": "search", "q": "大海"},
        {"type": "card", "to": 4, "text": "新卡"},
        {"type": "dm_memory", "edit": "（5）", "sensitive": "是"},
        {"type": "memory", "add": "周五拍照"},
        {"type": "remind", "text": "起身", "in_minutes": 5},
        {"type": "history", "channel": "#茶室"},
        {"type": "music", "op": "next"},
        {"type": "persona", "undo": True},
        {"type": "lookup_card", "name": "甲"},
        {"type": "read", "to": 42},
        {"type": "desktop", "op": "close", "app": "画板"},
        {"type": "find_image", "query": "鲸"},
    ]
    for _ in range(160):
        yield {"actions": rng.choices(pool, k=rng.randint(1, 11))}


def cases():
    for item in inputs():
        raw = item if isinstance(item, str) else json.dumps(item, ensure_ascii=False, separators=(",", ":"))
        actions, stored = parse_response(raw)
        yield {
            "raw": raw,
            "kinds": [a.kind for a in actions],
            "stored": stored,
            "dump": dump_actions(actions),
            "mentions": [mentions_kinds(raw, [kind]) for kind in ("card", "who", "recall", "memory")],
            # 桌面目标不会写入规范化的历史，单独对比。
            "desktop": [[a.to, a.op, a.query] for a in actions if a.kind == "desktop"],
        }


def cut_offs():
    """逐个位置截断，校验整段完整性以及保留的回复。"""
    whole = {"actions": [
        {"type": "react", "to": 1, "emoji": "👍"},
        {"type": "reply", "to": 1, "messages": ["第一句", "第二句 \"引号\" 和 \\ 反斜杠", "😂 第三句"]},
        {"type": "memory", "op": "add", "text": "周五开黑"},
    ]}
    texts = [json.dumps(whole, ensure_ascii=ascii_only) for ascii_only in (False, True)]
    texts.append("```json\n" + texts[0])
    texts.append(json.dumps(whole["actions"], ensure_ascii=False))
    change = '{"type":"persona","to":1,"text":"新设定","scope":"channel"}'
    texts.extend([f"[{change}]", f"```json\n{change}\n```", "好的，我"])
    texts.append(json.dumps({"actions": [
        {"type": "desktop", "op": "open", "app": "画板"},
        {"type": "dm_memory", "add": "保密", "sensitive": True},
        {"type": "remind", "text": "早起", "minutes": 10, "dm": True},
        {"type": "reply", "messages": ["好", "下一句"]},
        {"type": "card", "to": 1, "text": "角色卡"},
        {"type": "persona", "text": "新设定", "scope": "channel"},
    ]}, ensure_ascii=False))
    for text in texts:
        for end in range(len(text) + 1):
            actions, stored = salvage_response(text[:end])
            yield {"raw": text[:end], "complete": complete_response(text[:end]),
                   "stored": stored, "kinds": [a.kind for a in actions]}


class ActionReference(unittest.TestCase):
    def test_all_kinds_in_reference(self):
        kinds = {kind for case in cases() for kind in case["kinds"]}
        self.assertEqual(kinds, set("reply react sticker meme pick read search image recall persona card "
                                    "memory dm_memory who music desktop remind".split()))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        data = {"parsed": list(cases()), "cut": list(cut_offs())}
        args.export.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
