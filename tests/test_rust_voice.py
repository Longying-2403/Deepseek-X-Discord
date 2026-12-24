"""语音桥离线测试。使用 discord.py 的握手状态机，不连接 Discord，不启动音频编码。"""

import asyncio
import importlib.util
import json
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

SOURCE = Path(__file__).resolve().parents[1] / "rust/src/voice/worker.py"
spec = importlib.util.spec_from_file_location("rust_voice_worker", SOURCE)
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)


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
        self.root = Path(self.enterContext(tempfile.TemporaryDirectory())).resolve()
        self.bridge = worker.Worker(42, self.root, self, discord.VoiceClient, self.decoder, self.emit)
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
                    if data["op"] == op and data["guild_id"] == gid:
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

    async def test_reject_foreign_endpoint_and_move(self):
        await self.command("join", channel_id=10)
        await self.state()
        await self.server(endpoint="example.discord.media.other.invalid")
        await self.expect("disconnected")
        self.start_patch.assert_not_called()
        await self.joined()
        await self.state(channel=999)
        await self.expect("disconnected")
        self.assertNotIn("fake-voice-token", json.dumps(self.events))
        self.assertFalse(self.bridge.rooms)

    async def test_stop_ignores_stale_playback_callback(self):
        voice = await self.joined()
        (self.root / "本地.MP3").write_bytes(b"fixture")
        with patch.object(voice, "play") as play, patch.object(voice, "pause") as pause, patch.object(voice, "resume") as resume:
            await self.command("play", id=7, path="本地.MP3")
            first = play.call_args.kwargs["after"]
            stream = self.decoder.call_args.args[0]
            self.assertIn("-protocol_whitelist pipe -f mp3", self.decoder.call_args.kwargs["before_options"])
            self.assertTrue(self.decoder.call_args.kwargs["pipe"])
            await self.command("pause")
            await self.command("resume")
            pause.assert_called_once()
            resume.assert_called_once()
            await self.command("stop")
            await self.command("play", id=8, path="本地.MP3")
            second = play.call_args.kwargs["after"]
            await asyncio.to_thread(first, None)
            self.assertTrue(stream.closed)
            self.assertFalse(any(e["op"] == "ended" for e in self.events))
            await asyncio.to_thread(second, RuntimeError("不得回显的解码错误"))
            self.assertEqual(await self.expect("ended"), {"op": "ended", "guild_id": 1, "id": 8, "ok": False})

    async def test_only_local_regular_files(self):
        voice = await self.joined()
        track = self.root / "file.mp3"
        track.write_bytes(b"fixture")
        unsafe = ["file.m3u8", "https://example.org/x.mp3", "../file.mp3", r"..\file.mp3", "-test.mp3",
                  str(track), "file.mp3:ads", "file\n.mp3", ".private.mp3", "list.txt", "missing.webm"]
        try:
            (self.root / "sym.mp3").symlink_to(track)
            unsafe.append("sym.mp3")
        except OSError:
            pass
        if os.name == "posix":
            (self.root / "hard.mp3").hardlink_to(track)
            unsafe.extend(["hard.mp3", "file.mp3"])
        with patch.object(voice, "play") as play:
            for name in unsafe:
                await self.command("play", id=9, path=name)
                self.assertFalse((await self.expect("ended"))["ok"])
            self.bridge.root = None
            await self.command("play", id=10, path="file.mp3")
            self.assertFalse((await self.expect("ended"))["ok"])
            self.decoder.assert_not_called()
            play.assert_not_called()


class Startup(unittest.TestCase):
    def test_json_lines_and_missing_credentials(self):
        for bot, want in (("42", "ready"), ("0", "unavailable")):
            env = {k: os.environ[k] for k in ("PATH", "SYSTEMROOT", "TMP", "TEMP", "TMPDIR") if k in os.environ}
            result = subprocess.run(
                [sys.executable, "-I", "-B", "-X", "utf8", "-c", SOURCE.read_text(encoding="utf-8"), bot, ""],
                input=b'not-json\n{"op":"state","guild_id":1}\n', env=env, capture_output=True, check=True, timeout=10,
            )
            self.assertEqual(json.loads(result.stdout), {"op": want})


if __name__ == "__main__":
    unittest.main()
