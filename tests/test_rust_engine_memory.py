"""以真实 Python 引擎生成虚构人设卡、长期记忆和私信记忆的离线对照。"""

import argparse
import asyncio
import json
import unittest
from contextlib import ExitStack
from datetime import timezone
from pathlib import Path
from unittest.mock import patch

from helpers import CHANNEL, GUILD, T0, make_engine, msg
from dsbot.llm import build_payload
from dsbot.memory import CardStore, MemoryStore
from dsbot.models import ChannelPlace

CARD = "喜欢在夏夜的湖边弹一首古老的民谣再静静地看着星光"


def actions(*items):
    return json.dumps({"actions": items}, ensure_ascii=False)


def reply(text):
    return {"type": "reply", "messages": [text]}


def cases():
    # 每批的输出按模型调用次数顺序提供。重说的人设卡内容不进入历史。
    simple = actions(reply("好呀"))
    for private in (False, True):
        for mode in ("normal", "disabled", "group", "short"):
            yield private, mode, [[simple], [simple]]
        yield private, "edit", [
            [actions({"type": "card", "to": 1, "text": "最近学画画"},
                     {"type": "memory", "add": "周五排练"}, reply("记好了"))],
            [actions({"type": "memory", "edit": 2, "text": "周六排练"},
                     {"type": "memory", "delete": 1})],
            [simple],
        ]
    yield True, "private", [
        [actions({"type": "dm_memory", "add": "学编织", "sensitive": False},
                 {"type": "dm_memory", "add": "失眠"}, reply("记下啦"))],
        [actions({"type": "dm_memory", "edit": 1, "sensitive": True})],
        [simple],
    ]
    yield False, "retell", [[actions(reply(CARD)), actions(reply("他喜欢弹琴"))]]
    yield False, "refuse", [[actions(reply(CARD)), actions(reply(CARD))]]
    yield False, "leak", [[actions({"type": "memory", "add": CARD}, reply("跳过"))]]


async def run_case(private, mode, batches):
    with ExitStack() as stack:
        for module in ("ledger", "engine", "render"):
            stack.enter_context(patch(f"dsbot.{module}.ZoneInfo", lambda _: timezone.utc))
        cards, memory = CardStore(":memory:"), MemoryStore(":memory:")
        stack.callback(cards.close)
        stack.callback(memory.close)
        defaults = dict(cards=False, long_memory=False, dm_memory=False) if mode == "disabled" else {}
        options = dict(memory_prompt_chars=3, dm_memory_prompt_chars=3) if mode == "short" else {}
        engine, model, transport, clock = make_engine(
            lambda _: outputs.pop(0), cards=cards, memory=memory, defaults=defaults, engine_cfg=options
        )
        db = engine.store
        stack.callback(db.close)
        grouped = mode == "group"
        scope = -1 if grouped else GUILD
        if grouped:
            db.join_group(GUILD, scope, T0)
            db.join_group(2, scope, T0)
            transport.guild_names[2] = "乙服"
        db.set_dm_home(11, GUILD, CHANNEL if private else 200)
        if private:
            transport.dm_users[CHANNEL] = 11
            transport.dm_with[CHANNEL] = "阿明"
            transport.places[CHANNEL] = ChannelPlace(guild_id=GUILD, name="私信", dm=True)
        cards.put(scope, 11, "阿明", CARD, via="command", now=T0 - 5)
        memory.add(scope, "定期练琴", via="chat", now=T0 - 4, origin=2 if grouped else GUILD)
        if mode == "short":
            memory.add(scope, "新的长期记忆", via="chat", now=T0 - 3, origin=GUILD)
        memory.dm_add(11, "会弹吉他", sensitive=False, via="chat", now=T0 - 2)
        memory.dm_add(11, "私人日记", sensitive=True, via="chat", now=T0 - 1)
        memory.dm_share(11, 1, "小明")
        for i, batch in enumerate(batches):
            outputs = list(batch)
            clock.t = T0 + 90 * i
            await engine.handle_message(msg(501 + i, "还记得吗", private=private, mentions_bot=True))
            if private:
                clock.advance(3)
            await engine.drain()
            if outputs:
                raise AssertionError((private, mode, "模型调用次数不足"))
        calls = []
        for call in model.calls:
            opts = {key: call[key] for key in ("thinking", "max_tokens", "json_mode", "user_id")}
            calls.append(build_payload(engine.cfg.deepseek.model, call["messages"], **opts))
        return dict(
            private=private, mode=mode, batches=batches, card_text=CARD, calls=calls,
            history=[(t.role, t.content) for t in db.load_conversation(CHANNEL, GUILD).turns],
            sent=[s[1:] for s in transport.sent], reactions=[s[1:] for s in transport.reactions],
            attachments=db.dm_memory_turns(), card=cards.get(scope, 11).text,
            long=[(m.no, m.text, m.origin) for m in memory.entries(scope)],
            personal=[(m.no, m.text, m.sensitive, m.shared_as) for m in memory.dm_entries(11)],
        )


async def examples():
    return [await run_case(*case) for case in cases()]


class MemoryReference(unittest.TestCase):
    def test_sensitive_dm_is_only_visible_to_owner(self):
        for private in (False, True):
            case = asyncio.run(run_case(private, "normal", [[actions(reply("好呀"))]]))
            prompt = json.dumps(case["calls"], ensure_ascii=False)
            self.assertEqual("私人日记" in prompt, private)
            self.assertEqual(len(case["attachments"]), 0 if private else 1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(asyncio.run(examples()), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
