"""点歌辅助进程的离线测试。语音用 discord.py 的握手状态机，下载用替身，不连 Discord 和 B站，不启动音频编码。"""

import asyncio
import importlib.util
import json
import logging
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import MagicMock, patch

import discord
from discord.gateway import DiscordVoiceWebSocket
from discord.voice_state import VoiceConnectionState

from dsbot import music

ROOT = Path(__file__).resolve().parents[1]
SOURCE = ROOT / "rust/src/voice/worker.py"
spec = importlib.util.spec_from_file_location("rust_voice_worker", SOURCE)
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)
worker.music, worker.MusicError, worker.VoiceNotReady = music, music.MusicError, music.VoiceNotReady


class Socket:
    """只让库完成连接状态切换。所有套接字操作均为本地事件。"""

    def __init__(self, url):
        self.url = url
        self.frames = []
        self.closed = asyncio.Event()
        self.close_code = None

    async def send_str(self, message):
        self.frames.append(json.loads(message))

    async def close(self, code=1000):
        self.close_code = code
        self.closed.set()


async def local_poll(ws):
    if ws.secret_key is None:
        ws._connection.ip = "127.0.0.1"
        ws.secret_key = []
        return
    await ws.ws.closed.wait()
    raise discord.ConnectionClosed(ws.ws, shard_id=None, code=ws.ws.close_code)


class Gateway(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        self.start_patch = self.enterContext(patch.object(VoiceConnectionState, "_create_socket"))
        self.enterContext(patch.object(DiscordVoiceWebSocket, "poll_event", local_poll))
        self.events = []
        self.sockets = []
        self.allow_reconnect = asyncio.Event()
        self.decoder = MagicMock()
        self.bridge = worker.Worker(42, self, discord.VoiceClient, self.decoder, self.emit)
        self.addAsyncCleanup(self.bridge.close)

    async def ws_connect(self, url, **kwargs):
        if "new.discord.media" in url:
            await self.allow_reconnect.wait()
        sock = Socket(url)
        self.sockets.append(sock)
        return sock

    def emit(self, op, **msg):
        self.events.append({"op": op, **msg})
        if op == "gateway" and msg["channel_id"] is None:
            asyncio.create_task(self.state(msg["guild_id"], None))

    async def command(self, op, gid=1, **msg):
        await self.bridge.handle({"op": op, "guild_id": gid, **msg})

    async def state(self, gid=1, channel="10", bot="42"):
        await self.command("state", gid, data={
            "guild_id": str(gid), "user_id": bot, "channel_id": channel, "session_id": "test-session",
        })

    async def server(self, gid=1, endpoint="test.discord.media:443"):
        await self.command("server", gid, data={
            "guild_id": str(gid), "token": "fake-voice-token", "endpoint": endpoint,
        })

    async def expect(self, op, gid=1):
        async with asyncio.timeout(2):
            while True:
                for i, data in enumerate(self.events):
                    if data["op"] == op and data.get("guild_id", gid) == gid:
                        return self.events.pop(i)
                await asyncio.sleep(0.01)

    async def joined(self):
        await self.command("join", channel_id=10)
        await self.state()
        await self.server()
        await self.expect("connected")
        return self.bridge.rooms[1].voice

    async def test_real_handshake_both_event_orders_and_multiple_guilds(self):
        with patch.object(discord.Client, "login") as login, patch.object(discord.VoiceClient, "send_audio_packet") as send:
            for gid in (1, 2):
                await self.command("join", gid, channel_id=str(gid * 10))
            await self.server(1)
            await self.state(2, 20)
            await self.state(1, bot="54")
            await self.command("server", 2, data={"guild_id": "1", "token": "fake", "endpoint": "test.discord.media"})
            self.assertFalse(any(e["op"] == "connected" for e in self.events))
            await self.state()
            await self.server(2)
            for gid in (1, 2):
                self.assertEqual((await self.expect("gateway", gid))["channel_id"], gid * 10)
                self.assertEqual((await self.expect("connected", gid))["channel_id"], gid * 10)
                voice = self.bridge.rooms[gid].voice
                self.assertEqual(voice.session_id, "test-session")
                self.assertEqual(voice.token, "fake-voice-token")
                self.assertTrue(voice.is_connected())
            await self.command("leave", 1)
            for sock in self.sockets:
                self.assertTrue(sock.url.startswith("wss://test.discord.media:443/"))
                identify = sock.frames[0]
                self.assertEqual(identify["op"], 0)
                self.assertEqual(identify["d"]["user_id"], "42")
                self.assertGreaterEqual(identify["d"]["max_dave_protocol_version"], 1)
            self.assertIsNone((await self.expect("gateway", 1))["channel_id"])
            await self.expect("disconnected", 1)
            self.assertEqual(list(self.bridge.rooms), [2])
            await self.state(2, None)
            await self.expect("disconnected", 2)
            self.assertFalse(self.bridge.rooms)
            self.assertEqual(self.start_patch.call_count, 2)
            login.assert_not_called()
            send.assert_not_called()
            self.decoder.assert_not_called()

    async def test_new_voice_server_reconnects_and_join_switches_only_after_leave(self):
        await self.joined()
        await self.server(endpoint="new.discord.media")
        await self.expect("reconnecting")
        self.allow_reconnect.set()
        self.assertEqual((await self.expect("connected"))["channel_id"], 10)
        self.assertTrue(self.sockets[0].closed.is_set())
        self.assertIn("new.discord.media", self.sockets[1].url)
        self.assertEqual((await self.expect("gateway"))["channel_id"], 10)
        await self.command("join", channel_id=12)
        self.assertIsNone((await self.expect("gateway"))["channel_id"])
        self.assertEqual((await self.expect("gateway"))["channel_id"], 12)
        await self.server()
        await self.state(channel=12)
        self.assertEqual((await self.expect("connected"))["channel_id"], 12)
        self.assertFalse(any(e["op"] == "disconnected" for e in self.events))

    async def test_foreign_endpoint_is_rejected_and_a_move_is_followed(self):
        await self.command("join", channel_id=10)
        await self.state()
        await self.server(endpoint="example.discord.media.other.invalid")
        await self.expect("disconnected")
        self.start_patch.assert_not_called()
        voice = await self.joined()
        await self.command("places", names=[[10, "客厅"], [999, "小房间"]])
        await self.state(channel="999")  # 管理员把它拖到了别的语音频道
        self.assertEqual(worker.Voice(self.bridge).channel_name(999), "小房间")
        self.assertEqual(self.bridge.rooms[1].target, 999)
        self.assertEqual(voice.channel.id, 999)
        self.assertTrue(voice.is_connected())
        await self.command("reset")
        await self.expect("disconnected")
        self.assertNotIn("fake-voice-token", json.dumps(self.events))
        self.assertFalse(self.bridge.rooms)


class Songs:
    """不碰网络的找歌、下载。"""

    def __init__(self, bridge):
        self.bridge = bridge
        self.discarded = []

    async def search(self, query, **_):
        return await SOURCE_TYPE.search(self, query)

    async def _call(self, func, query):
        return [("https://www.bilibili.com/video/BV1xx411c7mD", f"{query} 自己搜到的")]

    _bilisearch = None

    async def resolve(self, url):
        return music.Track(url=url, title=f"歌{url[-3:]}", uploader="某人", duration=61, info={})

    async def download(self, track):
        return f"{track.title}.m4a"

    def discard(self, track):
        self.discarded.append(track.path)


class Player(Gateway):
    """从 Rust 发来的一行到放出声音，再到回给 Rust 的结果。"""

    async def asyncSetUp(self):
        await super().asyncSetUp()
        global SOURCE_TYPE
        SOURCE_TYPE, _ = worker.source_type(self.bridge)
        self.source = Songs(self.bridge)
        self.bridge.player = music.MusicPlayer(self.source, worker.Voice(self.bridge), announce=self.bridge.say)
        self.answers = []
        await self.command("people", people=[[7, 10, False], [8, 11, False], [9, 10, True]])

    def emit(self, op, **msg):
        super().emit(op, **msg)
        if op == "gateway" and msg["channel_id"] is not None:
            asyncio.create_task(self.enter(msg["guild_id"], msg["channel_id"]))

    async def enter(self, gid, cid):
        await self.state(gid, str(cid))
        await self.server(gid)

    async def ask(self, *items, key=5, round=False, user=7):
        items = [{"user_id": user, "name": "阿明", "query": "", "voice": {"id": 10, "name": "客厅", "problem": None}, **i}
                 for i in items]
        await self.command("request", key=key, channel_id=100, round=round, items=items)
        done = await self.expect("done")
        self.assertEqual(done["key"], key)
        return done["texts"], done["queued"]

    def playing(self):
        """接管 discord.py 的播放，返回每次放的文件和放完时要调的函数。"""
        plays = []

        def play(voice, source, *, after):
            plays.append((self.decoder.call_args.args[0], after))

        self.enterContext(patch.object(discord.VoiceClient, "play", play))
        self.enterContext(patch.object(discord.VoiceClient, "is_playing", lambda _: False))
        return plays

    async def test_a_link_is_played_then_the_next_one_and_the_status_is_reported(self):
        plays = self.playing()
        links = [f"https://www.bilibili.com/video/BV1xx411c7m{c}" for c in "DEF"]
        texts, queued = await self.ask({"op": "play", "query": links[0]})
        self.assertEqual((texts, queued), (["开始播放：《歌7mD》（UP主：某人） [1:01]"], 0))
        self.assertEqual(plays[0][0], "歌7mD.m4a")
        self.assertEqual(self.decoder.call_args.kwargs, {"bitrate": 128})
        status = await self.expect("status")
        self.assertIn("语音频道「客厅」正在放：《歌7mD》", status["text"])
        texts, queued = await self.ask({"op": "play", "query": links[1]}, {"op": "queue", "sep": "；"}, round=True)
        self.assertIn("加进队列了（前面还有 1 首）", texts[0])
        self.assertIn("；1. 《歌7mE》", texts[1])
        self.assertEqual(queued, 1)
        # 放完一首自动接下一首，在频道里说一声。
        await asyncio.to_thread(plays[0][1], None)
        said = await self.expect("say")
        self.assertEqual((said["channel_id"], said["text"][:5]), (100, "🎵 现在放"))
        self.assertEqual(plays[1][0], "歌7mE.m4a")
        self.assertIn("歌7mD.m4a", self.source.discarded)
        # 删歌、切歌要在一起听的人才行。
        texts, _ = await self.ask({"op": "skip"}, user=8)
        self.assertIn("要在我放歌的「客厅」里才能操作", texts[0])
        texts, _ = await self.ask({"op": "stop"})
        self.assertIn("停了，我先离开语音频道", texts[0])
        self.assertFalse(self.bridge.rooms)

    async def test_numbers_in_one_round_refer_to_the_queue_at_its_start(self):
        self.playing()
        for c in "DEFG":
            await self.ask({"op": "play", "query": f"BV1xx411c7m{c}"})
        texts, queued = await self.ask({"op": "remove", "targets": ["1"]}, {"op": "remove", "targets": ["2"]}, round=True)
        self.assertIn("歌7mE", texts[0])
        self.assertIn("歌7mF", texts[1])
        self.assertEqual(queued, 1)
        await self.command("choices", key=6, typed="")
        choices = (await self.expect("done"))["choices"]
        self.assertEqual([c[0].split("（")[0] for c in choices], ["正在放：歌7mD", "1. 歌7mG"])

    async def test_searching_by_name_goes_through_rust_and_respects_a_refusal(self):
        self.playing()
        task = asyncio.create_task(self.ask({"op": "play", "query": "周杰伦 晴天"}))
        asked = await self.expect("search")
        self.assertEqual({k: asked[k] for k in ("guild_id", "channel_id", "user_id", "query")},
                         {"guild_id": 1, "channel_id": 100, "user_id": 7, "query": "周杰伦 晴天"})
        found = [["https://example.org/x", "网页"], ["https://www.bilibili.com/video/BV1xx411c7mA", "晴天 翻唱"],
                 ["https://www.bilibili.com/video/BV1xx411c7mB", "周杰伦《晴天》官方 MV"]]
        await self.bridge.handle({"op": "found", "key": asked["key"], "results": found})
        self.assertIn("歌7mB", (await task)[0][0])
        task = asyncio.create_task(self.ask({"op": "play", "query": "没人听过的歌"}))
        asked = await self.expect("search")
        await self.bridge.handle({"op": "found", "key": asked["key"], "results": []})
        self.assertIn("歌7mD", (await task)[0][0])  # 都没搜到：用 B站自己的搜索
        task = asyncio.create_task(self.ask({"op": "play", "query": "再来一首"}))
        asked = await self.expect("search")
        await self.bridge.handle({"op": "found", "key": asked["key"], "refused": "今天的次数用完了"})
        self.assertEqual((await task)[0], ["今天的次数用完了"])

    async def test_a_channel_it_cannot_enter_is_explained(self):
        item = {"op": "play", "query": "BV1xx411c7mD", "voice": {"id": 10, "name": "密室", "problem": "我没有进「密室」的权限"}}
        texts, _ = await self.ask(item)
        self.assertEqual(texts, ["我没有进「密室」的权限"])
        texts, _ = await self.ask({"op": "play", "query": "BV1xx411c7mD"}, user=66)
        self.assertIn("要先进一个语音频道", texts[0])
        self.assertFalse(self.bridge.rooms)

    async def test_a_miscopied_link_is_fixed_from_the_original_message(self):
        self.playing()
        texts, _ = await self.ask({"op": "play", "query": "BV1xx411c7mX", "said": "放 BV1xx411c7mD 吧"})
        self.assertIn("歌7mD", texts[0])

    async def test_errors_reach_the_log_with_their_reason(self):
        record = logging.LogRecord("discord.voice_state", logging.WARNING, "", 0, "连不上 %s", ("语音",), None)
        with patch.object(worker, "emit") as sent:
            worker.Relay().emit(record)
            try:
                raise RuntimeError("断了")
            except RuntimeError as exc:
                record.exc_info = (type(exc), exc, None)
            worker.Relay().emit(record)
        self.assertEqual([c.kwargs["text"] for c in sent.call_args_list],
                         ["连不上 语音", "连不上 语音：RuntimeError('断了')"])

    async def test_it_leaves_when_nobody_listens(self):
        self.playing()
        clock = [0.0]
        self.bridge.player.clock = lambda: clock[0]
        await self.ask({"op": "play", "query": "BV1xx411c7mD"})
        await self.command("person", user_id=7, channel_id=None)
        await self.bridge.player.tick()
        clock[0] = music.ALONE_LEAVE + 1
        await self.bridge.player.tick()
        self.assertIn("没人了", (await self.expect("say"))["text"])
        self.assertFalse(self.bridge.rooms)


class Startup(unittest.TestCase):
    def test_json_lines_without_credentials_and_a_private_download_folder(self):
        with tempfile.TemporaryDirectory() as tmp:
            cache = Path(tmp) / "数据" / "music-cache"
            cache.mkdir(parents=True)
            (cache / "上次剩下的.m4a").write_bytes(b"old")
            for bot in ("42", "0"):
                env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "TMP", "TEMP", "TMPDIR") if k in os.environ}
                result = subprocess.run(
                    [sys.executable, "-I", "-B", "-X", "utf8", "-c", SOURCE.read_text(encoding="utf-8"), bot, str(ROOT), str(cache)],
                    input=b'not-json\n{"op":"state","guild_id":1}\n', env=env, capture_output=True, check=True, timeout=60,
                )
                first = json.loads(result.stdout.splitlines()[0])
                if bot == "42" and not music.missing_parts():
                    self.assertEqual(first, {"op": "ready"})
                else:
                    self.assertEqual(first["op"], "unavailable")
                    self.assertTrue(first["reason"])
            self.assertEqual(list(cache.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
