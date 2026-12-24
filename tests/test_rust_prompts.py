"""固定提示词保持同源，并在离线对照时逐字检查动态组装结果。"""

import argparse
import json
import sys
import unittest
from itertools import product
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
if __name__ == "__main__":
    sys.path.insert(0, str(ROOT))

from dsbot import prompts as p

TEMPLATES = ROOT / "rust" / "src" / "prompts" / "templates.rs"


def rust_string(value):
    # 原始字符串保留换行和 JSON 里的反斜杠。Rust 读源码时会自动把 Windows 换行还原为 LF。
    hashes = "#"
    while '"' + hashes in value:
        hashes += "#"
    return f'r{hashes}"{value}"{hashes}'


def templates():
    lines = [
        "// 由 dsbot/prompts.py 生成。修改原文后从仓库根目录运行",
        "// python -S tests/test_rust_prompts.py --sync-templates",
        "",
    ]
    for name, value in vars(p).items():
        if name.startswith("_") or not name.isupper():
            continue
        if isinstance(value, str):
            lines.append(f"pub const {name}: &str = {rust_string(value)};")
        elif isinstance(value, int):
            lines.append(f"pub const {name}: usize = {value};")
        elif name == "LINKS_MODES":
            lines.append("pub const LINKS_MODES: &[(&str, &str)] = &[")
            for key, mode in value.items():
                lines.append(f'    ("{key}", {rust_string(mode)}),')
            lines.append("];")
        else:
            raise ValueError(f"新增的提示词常量尚未移植 {name}")
    return "\n".join(lines) + "\n"


def systems():
    base = dict(guild="服务器🪐", channel="闲聊", name="小鲸", persona="", summary=None)
    yield base
    # 相似的占位符故意出现在替换值里，不能被后续字段再替换。
    custom = dict(base, persona="\x1c<人设> 你好 {name} 🐟 </人设>\u3000", summary=" 更早的{summary} \n")
    yield custom
    yield dict(custom, dm_prompt="这里是群聊，不能出现", dm_memories=[(1, "不应出现", True)])
    for links, auto in product(("off", "x", "all", "unknown"), (False, True)):
        yield dict(custom, links=links, auto_links=auto, search=links != "off", auto_search=auto,
                   music=True, remind=False, share=True, images=True, emojis=["w", "鲸"], more_emojis=3,
                   stickers=["星星", "月亮"], more_memes=2, more_stickers=1)
    for cards, shared in product((None, [], ["小白", "小黑"]), (False, True)):
        for elsewhere in (0, 9):
            yield dict(base, cards=cards, cards_shared=shared, cards_elsewhere=elsewhere, card_max=1234)
        yield dict(custom, cards=cards, cards_shared=shared, more_cards=4, memes=["猫"], more_memes=3,
                   group=["蓝", "红"], shared_notes=[("小白", "模型飞机"), ("小黑", "冰球")])
        for lines in ("", "普通称呼", "首行\r\n\r\n{persona}\n{user}\n", "甲\r乙\v丙\f丁\x1c戊\x1d己\x1e庚\x85辛\u2028壬\u2029癸"):
            yield dict(custom, cards=cards, cards_shared=shared, dm_with="{guild}", dm_prompt=lines,
                       dm_memories=[(1, "普通记忆", False), (12, "敏感记忆", True)],
                       dm_memory_more=42, dm_memory_max=75, dm_entry_max=109, desktop=["画板", "日历"])
    yield dict(base, dm_with="", dm_memories=[], desktop=[], memories=[])
    for group, foreign, more in product((None, [], ["同组"]), (0, 1), (0, 1, 2)):
        yield dict(base, memories=[(1, "一"), (3, "二")], memory_more=more, group=group,
                   memory_foreign=foreign, memory_max=3, entry_max=127)
    for sync, foreign, cards in product((None, [], ["「B」#乙", "「C」#丙"]), (False, True), (False, True)):
        yield dict(custom, sync=sync, sync_here="「A」#甲" if sync else None, sync_past=" 旧记录\n ",
                   sync_foreign=foreign, sync_cards=cards)


def reviews():
    base = dict(name="测试{name}🐋", card_max=1050, entry_max=122, max_entries=5, dm_entry_max=55,
                dm_count=9, dm_max_entries=10)
    for cards, memory, dm, dm_memory in product((False, True), repeat=4):
        for group, shared, foreign, count in (
            (None, None, 0, 1), ("A", None, 2, 4), ("A", "A", 1, 5), ("A", None, 1, 6), (None, "A", 0, 5),
        ):
            yield dict(base, cards=cards, memory=memory, dm=dm, dm_memory=dm_memory,
                       group=group, shared=shared, foreign=foreign, count=count)


def examples():
    auxiliary = []
    for name, fields in (
        ("SUMMARY_SYSTEM", dict(name="{limit}", limit=120)),
        ("BUBBLE_TOPICS_SYSTEM", dict(name="小D", known="甲", limit=3, private=p.REACH_TOPICS_PRIVATE)),
        ("REMIND_CONFIRM", dict(what="内容{minutes}", name="{what}", minutes=2)),
        ("GALLERY_HEAD", dict(query="{{count}}", count=7)),
        ("MUSIC_NOW_AT", dict(server="群聊", text="测试")),
    ):
        auxiliary.append((name, {k: str(v) for k, v in fields.items()}, getattr(p, name).format(**fields)))
    return {
        "systems": [(fields, p.build_system_prompt(**fields)) for fields in systems()],
        "reviews": [(fields, p.build_review_prompt(**fields)) for fields in reviews()],
        "auxiliary": auxiliary,
    }


class PromptReference(unittest.TestCase):
    def test_templates_are_current(self):
        self.assertTrue(TEMPLATES.read_text(encoding="utf-8") == templates(),
                        "提示词有变化，请运行 python -S tests/test_rust_prompts.py --sync-templates")

    def test_reference_uses_private_context_only_in_dms(self):
        for fields in systems():
            result = p.build_system_prompt(**fields)
            self.assertTrue(result.startswith(p.SYSTEM_RULES))
            if fields.get("dm_with") is None:
                self.assertNotIn("这里是群聊，不能出现", result)
                self.assertNotIn("不应出现", result)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--sync-templates", action="store_true")
    mode.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.sync_templates:
        TEMPLATES.parent.mkdir(parents=True, exist_ok=True)
        TEMPLATES.write_text(templates(), encoding="utf-8", newline="\n")
    elif args.export:
        args.export.write_text(json.dumps(examples(), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
