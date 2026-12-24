"""离线导出 Discord 命令注册请求。不创建网关连接，也不调用 sync。"""

import copy
import json
from pathlib import Path
import sys
from types import SimpleNamespace
import unittest

ROOT = Path(__file__).resolve().parents[1]
SCHEMA = ROOT / "rust/src/discord/commands/schema.json"


def registered(shared):
    import discord

    sys.path.insert(0, str(ROOT))
    try:
        from dsbot.commands import register_commands
    finally:
        sys.path.pop(0)

    client = discord.Client(intents=discord.Intents.none())
    tree = discord.app_commands.CommandTree(client)
    bot = SimpleNamespace(tree=tree, cards=SimpleNamespace(shared=shared),
                          secrets=SimpleNamespace(control_guild_ids=[123]))
    register_commands(bot)
    return {
        "global": [c.to_dict(tree) for c in tree.get_commands()],
        "control": [c.to_dict(tree) for c in tree.get_commands(guild=discord.Object(id=123))],
    }


def exported():
    # 共用人设卡时只有说明文字不同。按命令名定位，避免依赖固定列表顺序。
    schema = registered(False)
    common = copy.deepcopy(schema)
    shared = registered(True)
    changes = {}

    def merge(items, refs, names=()):
        for item, ref in zip(items, refs, strict=True):
            path = (*names, item["name"])
            if item["description"] != ref["description"]:
                changes[" ".join(path)] = item["description"] = ref["description"]
            merge(item.get("options", []), ref.get("options", []), path)

    for scope in common:
        merge(common[scope], shared[scope])
    if shared != common:
        raise ValueError("共用人设卡影响了说明文字以外的字段")
    return {**schema, "shared_descriptions": changes}


class CommandSchema(unittest.TestCase):
    def test_python_registration_matches_rust(self):
        self.assertEqual(json.loads(SCHEMA.read_text(encoding="utf-8")), exported(),
                         "命令有变化，请用 python tests/test_rust_commands.py --sync-schema 更新")


if __name__ == "__main__":
    if sys.argv[1:] == ["--sync-schema"]:
        SCHEMA.parent.mkdir(parents=True, exist_ok=True)
        SCHEMA.write_text(json.dumps(exported(), indent=2, ensure_ascii=False) + "\n",
                          encoding="utf-8", newline="\n")
    else:
        unittest.main()
