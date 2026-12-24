"""用真实 Python Engine 和内存替身回放离线对话，供 Rust 核对请求、消息、记录与费用。"""

import argparse
import asyncio
import json
import sys
import unittest
from contextlib import ExitStack
from datetime import timezone
from pathlib import Path
from unittest.mock import patch

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parent))

from helpers import CHANNEL, GUILD, OWNER, T0, make_engine, msg
from dsbot.llm import build_payload
from dsbot.models import ChannelPlace


def reply(*lines, **opts):
    return {"type": "reply", "messages": list(lines), **opts}


def actions(*items):
    return " " + json.dumps({"actions": items}, ensure_ascii=False) + " \n"


def scenarios():
    # 同一场景的各批之间保留状态。每批的第三项指定该批会得到的模型响应。
    for private in (False, True):
        yield private, {}, [
            (["第一句"], 11, [actions(reply("一", "二"))]),
            (["第二句", "第三句"], 11, [actions(reply("回到前面", to=1), reply("新的", to=3))]),
            (["继续"], 11, [actions()]),
            (["还在吗"], 11, ["在呀"]),
        ]
        for count in range(1, 7):
            yield private, {}, [(["第几条"], 11, [actions(reply(*[f"回答{i}" for i in range(count)], to=1))])]
        for result in [
            actions(reply("指定引用", to=1, quote=True)),
            actions(reply("第一段", to=1), reply("第二段", to=1)),
            actions(reply("指定未知编号", to=500)),
            actions({"type": "react", "to": 1, "emoji": "👍"}),
            actions({"type": "sticker", "name": "笑脸", "to": 1}),
            actions({"type": "sticker", "name": "不存在"}),
            actions(reply("长" * 2100)),
            '{"actions":',
        ]:
            yield private, {}, [(["测试"], 11, [result])]
        yield private, {"mention_thinking": "high"}, [(["再试"], 11, ["", actions(reply("成功"))])]
        yield private, {"mention_thinking": "low"}, [(["主人"], OWNER, [actions(reply("你好"))])]
        yield private, {"enabled": False}, [(["白名单"], 11, [actions(reply("收到"))] if private else [])]
        yield private, {"dm": False}, [(["关闭私信"], 11, [] if private else [actions(reply("收到"))])]


async def replay(private, defaults, batches):
    calls = []
    inputs = []
    uid = batches[0][1]
    with ExitStack() as stack:
        # Windows -S 可能没有 tzdata，固定成 UTC，避免系统时区影响输出。
        for module in ("ledger", "engine", "render"):
            stack.enter_context(patch(f"dsbot.{module}.ZoneInfo", lambda _: timezone.utc))
        engine, model, transport, clock = make_engine(lambda _: replies.pop(0), defaults=defaults)
        stack.callback(engine.store.close)
        engine.settings.set("guild", GUILD, "persona", "服务器设定")
        engine.store.set_dm_prompt(uid, GUILD, "我的偏好 <测试>")
        transport.stickers = ["笑脸"]
        if private:
            transport.dm_with[CHANNEL] = "阿明"
            transport.dm_users[CHANNEL] = uid
            transport.places[CHANNEL] = ChannelPlace(guild_id=GUILD, name="私信", dm=True)
            engine.store.set_dm_home(uid, GUILD, CHANNEL)
        mid = 500
        for i, (texts, author, results) in enumerate(batches):
            clock.t = T0 + i * 90
            batch = []
            replies = list(results)
            for j, text in enumerate(texts):
                mid += 1
                addressed = private or j == len(texts) - 1
                batch.append([mid, text, addressed])
                await engine.handle_message(msg(mid, text, author=author, mentions_bot=addressed, private=private))
            if private:
                clock.advance(3)
            await engine.drain()
            if replies:
                raise AssertionError("未消费的模型响应")
            inputs.append([batch, results])
        for call in model.calls:
            options = {k: call[k] for k in ("thinking", "max_tokens", "json_mode", "user_id")}
            calls.append(build_payload(engine.cfg.deepseek.model, call["messages"], **options))
        turns = engine.store.load_conversation(CHANNEL, GUILD).turns
        rows = engine.store.db.execute(
            "SELECT kind,outcome,hit,miss,output,reasoning,cost FROM usage ORDER BY id"
        ).fetchall()
        return dict(private=private, defaults=defaults, author=uid, batches=inputs, calls=calls,
                    history=[(t.role, t.content) for t in turns],
                    sent=[s[1:] for s in transport.sent], reactions=[s[1:] for s in transport.reactions],
                    stickers=[s[1:] for s in transport.stickers_sent], ledger=[tuple(r) for r in rows])


async def examples():
    return [await replay(*scenario) for scenario in scenarios()]


class EngineReference(unittest.TestCase):
    def test_dm_and_guild_references(self):
        batch = [(["收到吗"], 11, [actions(reply("在"))])]
        for private in (False, True):
            case = asyncio.run(replay(private, {}, batch))
            self.assertEqual(case["sent"], [("在", None, False)] if private else [("在", 501, True)])
            self.assertEqual("我的偏好" in case["calls"][0]["messages"][0]["content"], private)
            self.assertEqual(len(case["ledger"]), 1)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(asyncio.run(examples()), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
