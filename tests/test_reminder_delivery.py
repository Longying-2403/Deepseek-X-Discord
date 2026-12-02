"""提醒在调度、实际发送和拿到回执之间中断时的恢复。"""

import asyncio
import sqlite3
import tempfile
import unittest
from contextlib import closing
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, patch

from helpers import CHANNEL, GUILD, make_engine
from dsbot.reminders import KEEP_SECONDS, Reminder
from dsbot.store import Store


class ReminderDelivery(unittest.IsolatedAsyncioTestCase):
    def setUp(self):
        self.engine, _, self.transport, self.clock = make_engine()
        self.engine.store.close()
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        self.path = Path(folder.name) / "reminders.sqlite3"
        self.engine.store = Store(self.path)
        self.addCleanup(lambda: self.engine.store.close())

    def due(self, *, dm=False):
        now = self.clock()
        return self.engine.store.add_reminder(
            Reminder(0, 11, "阿明", GUILD, CHANNEL, dm, False, [(11, "阿明")], "开会", due_at=now, created_at=now - 60, status="set")
        )

    def reopen(self):
        self.engine.store.close()
        self.engine.store = Store(self.path)

    async def test_restart_with_delivery_task_still_queued(self):
        rid = self.due()
        self.engine._remind_due(self.clock())
        for task in list(self.engine._tasks):
            task.cancel()  # 事件循环还没开始跑发送任务
        await self.engine.drain()
        self.reopen()
        self.engine._remind_due(self.clock())
        self.engine._remind_due(self.clock())
        await self.engine.drain()
        self.assertEqual(len(self.transport.sent), 1)
        self.assertEqual(self.engine.store.reminder(rid).status, "done")

    async def test_restart_after_discord_accepted_before_ack(self):
        rid = self.due()
        accepted = asyncio.Event()
        send = self.transport.send

        async def lost_ack(*args, **kwargs):
            await send(*args, **kwargs)
            accepted.set()
            await asyncio.Future()

        self.transport.send = lost_ack
        self.engine._remind_due(self.clock())
        await asyncio.wait_for(accepted.wait(), 2)
        self.assertEqual(self.engine.store.reminder(rid).status, "sending")
        # 复制断电时的已提交状态，然后启动另一份 Store。
        backup = self.path.with_name("restart.sqlite3")
        with closing(sqlite3.connect(backup)) as snapshot:
            self.engine.store.db.backup(snapshot)
        for task in list(self.engine._tasks):
            task.cancel()
        await self.engine.drain()
        self.path = backup
        self.clock.advance(10 * 86400)
        with patch("dsbot.store.time.time", return_value=self.clock()):
            self.reopen()
        self.engine._housekeep(self.clock())
        self.transport.send = send
        self.engine._remind_due(self.clock())
        await self.engine.drain()
        self.assertEqual(len(self.transport.sent), 1)
        self.assertEqual(self.engine.store.reminder(rid).status, "uncertain")
        self.assertEqual(self.engine.store.reminders_of(11), [])
        history = self.engine.store.reminders_of(11, missed_since=self.clock() - KEEP_SECONDS)
        self.assertEqual([r.id for r in history], [rid])
        self.clock.advance(KEEP_SECONDS + 1)
        self.assertEqual(self.engine.store.reminders_of(11, missed_since=self.clock() - KEEP_SECONDS), [])

    async def test_cancel_while_finding_the_target(self):
        rid = self.due()
        resolving = asyncio.Event()
        ready = asyncio.Event()
        send = self.transport.send

        async def resolve_then_send(*args, **kwargs):
            resolving.set()
            await ready.wait()
            return await send(*args, **kwargs)

        self.transport.send = resolve_then_send
        self.engine._remind_due(self.clock())
        await asyncio.wait_for(resolving.wait(), 2)
        self.assertIsNotNone(self.engine.remind_cancel(rid, owner_id=11))
        ready.set()
        await self.engine.drain()
        self.assertEqual(self.transport.sent, [])
        self.assertEqual(self.engine.store.reminder(rid).status, "cancelled")

    async def test_dm_timeout_does_not_fall_back_to_the_channel(self):
        try:
            from dsbot.discord_app import DiscordTransport
        except ImportError:
            self.skipTest("没装 discord.py")
        rid = self.due(dm=True)
        dm = SimpleNamespace(id=99, send=AsyncMock(side_effect=TimeoutError()))
        user = SimpleNamespace(create_dm=AsyncMock(return_value=dm), send=dm.send)
        channel = SimpleNamespace(id=CHANNEL, guild=None, send=AsyncMock())
        client = SimpleNamespace(
            get_user=lambda uid: user, get_channel=lambda cid: channel, get_guild=lambda gid: None, dm_guild=lambda cid: None
        )
        self.engine.transport = DiscordTransport(client)
        with self.assertLogs("dsbot.engine", level="ERROR"):
            self.engine._remind_due(self.clock())
            await self.engine.drain()
        dm.send.assert_awaited_once()
        channel.send.assert_not_awaited()
        self.assertEqual(self.engine.store.reminder(rid).status, "uncertain")
