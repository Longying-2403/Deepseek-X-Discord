"""用内存库、UTC 时钟和虚构收件人，生成 Python 提醒与投递状态对照。"""

import argparse
import asyncio
import json
import sys
import unittest
from contextlib import closing
from dataclasses import asdict
from datetime import timezone
from pathlib import Path
from unittest.mock import patch

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot import reminders as rm
from dsbot.actions import parse_actions
from dsbot.config import AppConfig
from dsbot.engine import Engine
from dsbot.models import IncomingMessage
from dsbot.settings import Settings
from dsbot.store import Store

NOW = 1791374400.0


class Delivery:
    """只在引擎提交投递后登记，模拟明确拒收和发出后取消等待回执。"""

    def __init__(self, result):
        self.result = result
        self.cards = []
        self.sent = []

    def guild_name(self, guild):
        return "测试服"

    async def send_card(self, channel, text, *, confirm):
        self.cards.append([text, confirm])
        return None if self.result == "no_buttons" else 99

    async def send_dm(self, user, text, *, before_send):
        if not before_send():
            return None
        self.sent.append(["dm", user, text, []])
        if self.result == "uncertain":
            raise asyncio.CancelledError
        return None if self.result == "reject_dm" else 88

    async def send(self, channel, text, *, before_send, mentions=(), **kwargs):
        if not before_send():
            return None
        self.sent.append(["channel", channel, text, list(mentions)])
        return None if self.result == "reject" else 77


async def scenario(fields, result, private=False, delay=0):
    cfg = AppConfig()
    cfg.bot.timezone = "UTC"
    clock = NOW
    transport = Delivery(result)
    with closing(Store(":memory:")) as store:
        settings = Settings(cfg.defaults, store)
        engine = Engine(cfg, settings, store, None, None, transport, clock=lambda: clock)
        st = engine.state(100, 1, private=private)
        st.people.update({11: "阿明", 22: "小红"})
        asker = IncomingMessage(101, 100, 1, 11, "阿明", "提醒我", mentions_bot=True, private=private)
        decision = None

        async def apply(action):
            actions, ok = parse_actions(json.dumps({"actions": [action]}, ensure_ascii=False))
            if not ok:
                raise AssertionError("提醒样例未能解析")
            await engine._remind_actions(st, settings.view(1, 100), actions, [(1, asker)], [1], "mention")

        await apply({"type": "remind", "text": "开会", "at": "09:00", **fields})
        rid = transport.cards[0][1]
        if rid and result != "no_buttons":
            clock += 601 if result == "expired" else 1
            decision = engine.remind_decide(rid, 99 if result == "other" else 11, result != "decline")
            if result == "cancel":
                for op in ("list", "cancel", "list"):
                    await apply({"type": "remind", "op": op, "text": "开"})
            clock = store.reminder(rid).due_at + delay
            # 故意拒收的样例会产生预期告警，避免打印到整个对照任务的输出。
            with patch("dsbot.engine.log.warning") as warning:
                engine._remind_due(clock)
                await engine.drain()
                if result == "reject":
                    warning.assert_called_once()
        return {
            "fields": fields, "private": private, "result": result, "delay": delay,
            "expected": {"cards": transport.cards, "sent": transport.sent, "decision": decision,
                         "notes": st.remind_notes, "record": asdict(store.reminder(rid)) if rid else None},
        }


async def examples():
    # -S 下 Windows 可能没有 tzdata；所有场景都只用 UTC。
    with patch.object(rm, "ZoneInfo", return_value=timezone.utc):
        times = []
        for at, minutes in [
            ("2026-10-08 09:00", None), ("2026年10月8日 9点", None), ("10/01 9：00", None),
            ("2026-10-08T09:00:00", None), ("13:00", None), ("12:00", None), ("11:00", None),
            ("2026-02-30 10:00", None), ("25点", None), ("明天", None),
            ("12:00", 2.5), (None, 0), (None, 0.1), (None, 0.5), (None, 60), (None, 527041),
        ]:
            due = rm.parse_when(at, minutes, NOW, "UTC")
            times.append([at, minutes, due, rm.check_when(due, NOW),
                          rm.when_text(due, NOW, "UTC") if due is not None else None])
        clean = [(s, rm.clean(s, 200)) for s in (" @everyone 开会 <@9>", "别\n@here <@&999>", "测试🐟" * 120)]
        flows = [await scenario({}, outcome) for outcome in
                 ("sent", "other", "expired", "decline", "cancel", "no_buttons", "reject")]
        flows += [await scenario({"who": ["小红"], "dm": True}, outcome)
                  for outcome in ("sent", "reject_dm", "uncertain")]
        flows += [
            await scenario({"who": ["小红", "阿明"], "say": "集合啦"}, "sent", delay=120),
            await scenario({"who": ["小红"]}, "sent", private=True),
            await scenario({"minutes": 10}, "sent", delay=7 * 3600),
            await scenario({"at": "明天"}, "sent"),
            await scenario({"minutes": 0.1}, "sent"),
        ]
    return dict(now=NOW, times=times, clean=clean, flows=flows)


class ReminderReference(unittest.TestCase):
    def test_only_explicit_dm_rejection_falls_back(self):
        cases = asyncio.run(examples())
        dm = {c["result"]: c["expected"] for c in cases["flows"] if c["fields"].get("dm")}
        self.assertEqual([m[0] for m in dm["reject_dm"]["sent"]], ["dm", "channel"])
        self.assertEqual([m[0] for m in dm["uncertain"]["sent"]], ["dm"])
        self.assertEqual(dm["uncertain"]["record"]["status"], "uncertain")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(asyncio.run(examples()), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
