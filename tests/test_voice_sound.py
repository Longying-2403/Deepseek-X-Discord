"""放一首歌，对面真的听得到。

语音服务器和听歌的人是替身，都在本机；辅助进程的连接、discord.py 的播放线程、ffmpeg、两层加密都是真的。
只看“头像亮了”发现不了加密库不配套：davey 0.2 起换密钥要多走一步，discord.py 2.7.1 不会走，别人就什么都听不到。
"""

import array
import asyncio
import importlib.util
import json
import math
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import unittest

import aiohttp
import davey
import discord
import nacl.secret
from cryptography.hazmat.primitives import hashes, serialization
from cryptography.hazmat.primitives.asymmetric import ec

SOURCE = Path(__file__).resolve().parents[1] / "rust/src/voice/worker.py"
spec = importlib.util.spec_from_file_location("rust_voice_worker_sound", SOURCE)
worker = importlib.util.module_from_spec(spec)
spec.loader.exec_module(worker)

GUILD, CHANNEL, BOT, FRIEND = 1, 10, 42, 7
MODE = "aead_xchacha20_poly1305_rtpsize"
TRANSITION = 5
SECONDS = 1.5


def sized(data):
    """MLS 的变长长度前缀（RFC 9420 2.1.2）。"""
    n = len(data)
    if n < 0x40:
        return bytes([n]) + data
    return (n | 0x4000).to_bytes(2, "big") + data if n < 0x4000 else (n | 0x80000000).to_bytes(4, "big") + data


def u16(n):
    return n.to_bytes(2, "big")


class Friend:
    """已经在语音频道里的人。他的客户端会走完换密钥的每一步。"""

    def __init__(self, sender):
        self.dave = davey.DaveSession(davey.DAVE_PROTOCOL_VERSION, FRIEND, CHANNEL)
        self.dave.set_external_sender(sender)
        self.dave.get_serialized_key_package()
        self.pcm = discord.opus.Decoder()

    def admit(self, proposals):
        done = self.dave.process_proposals(davey.ProposalsOperationType.append, proposals)
        self.dave.process_commit(done.commit)
        if hasattr(self.dave, "prepare_transition"):
            self.dave.prepare_transition(TRANSITION, davey.DAVE_PROTOCOL_VERSION)
        return done.welcome

    def switch(self):
        if hasattr(self.dave, "execute_transition"):
            self.dave.execute_transition(TRANSITION)

    def hear(self, frame):
        """这一小段声音有多响，听不到就是 None。最前面两段是 Ogg 的文件头，本来就没有声音。"""
        try:
            samples = array.array("h", self.pcm.decode(self.dave.decrypt(BOT, davey.MediaType.audio, frame)))
        except Exception:
            return None
        return math.sqrt(sum(s * s for s in samples) / len(samples))


class Server(asyncio.DatagramProtocol):
    """Discord 的语音服务器：握手、让大家换密钥、收声音。"""

    def __init__(self):
        self.key = ec.generate_private_key(ec.SECP256R1())
        public = self.key.public_key().public_bytes(
            serialization.Encoding.X962, serialization.PublicFormat.UncompressedPoint
        )
        self.sender = sized(public) + u16(1) + sized(b"voice-server")
        self.secret = os.urandom(32)
        self.friend = Friend(self.sender)
        self.speaking = []
        self.packets = []
        self.inbox = asyncio.Queue()

    # 语音网关的那条连接，两头都在这个进程里。
    async def receive(self):
        return await self.inbox.get()

    async def close(self, code=1000):
        self.put(aiohttp.WSMsgType.CLOSED, None)

    def put(self, kind, data):
        self.inbox.put_nowait(aiohttp.WSMessage(kind, data, None))

    def tell(self, op, data):
        self.put(aiohttp.WSMsgType.TEXT, json.dumps({"op": op, "d": data}))

    def tell_binary(self, op, data):
        self.put(aiohttp.WSMsgType.BINARY, u16(1) + bytes([op]) + data)

    async def send_str(self, text):
        msg = json.loads(text)
        op, data = msg["op"], msg["d"]
        if op == 0:
            self.tell(8, {"heartbeat_interval": 41250})
            self.tell(2, {"ssrc": 99, "ip": "127.0.0.1", "port": self.port, "modes": [MODE]})
        elif op == 1:
            self.tell(4, {"mode": MODE, "secret_key": list(self.secret), "dave_protocol_version": davey.DAVE_PROTOCOL_VERSION})
            self.tell_binary(25, self.sender)
        elif op == 3:
            self.tell(6, data)
        elif op == 5:
            self.speaking.append(data["speaking"])
        elif op == 23:
            self.tell(22, data)
            self.friend.switch()

    async def send_bytes(self, data):
        if data[0] == 26:
            welcome = self.friend.admit(sized(self.add(data[1:])))
            self.tell_binary(30, u16(TRANSITION) + welcome)

    def add(self, key_package):
        """服务器以外部发送者的身份提议把 bot 加进来（RFC 9420 6.1、12.1.1）。"""
        content = sized(CHANNEL.to_bytes(8, "big")) + bytes(8) + b"\x02" + bytes(4) + sized(b"") + b"\x02" + u16(1) + key_package
        signed = sized(b"MLS 1.0 FramedContentTBS") + sized(u16(1) + u16(1) + content)
        return u16(1) + u16(1) + content + sized(self.key.sign(signed, ec.ECDSA(hashes.SHA256())))

    def connection_made(self, transport):
        self.udp = transport
        self.port = transport.get_extra_info("sockname")[1]

    def datagram_received(self, data, addr):
        if len(data) == 74 and data[:2] == u16(1):
            self.udp.sendto(u16(2) + data[2:8] + addr[0].encode().ljust(64, b"\0") + u16(addr[1]), addr)
        else:
            box = nacl.secret.Aead(self.secret)
            self.packets.append(box.decrypt(data[12:-4], data[:12], data[-4:] + bytes(20)))


def ready():
    """镜像里必须真的听一遍，不能跳过（DSBOT_NEED_SOUND）。别的机器上不一定装了 ffmpeg 和 libopus。"""
    if os.environ.get("DSBOT_NEED_SOUND"):
        return True
    return bool(shutil.which("ffmpeg")) and (discord.opus.is_loaded() or discord.opus._load_default())


@unittest.skipUnless(ready(), "没有 ffmpeg 或 libopus")
class Sound(unittest.IsolatedAsyncioTestCase):
    async def asyncSetUp(self):
        if not discord.opus.is_loaded():
            discord.opus._load_default()
        loop = asyncio.get_running_loop()
        self.udp, self.server = await loop.create_datagram_endpoint(Server, local_addr=("127.0.0.1", 0))
        self.addCleanup(self.udp.close)
        self.online = asyncio.Event()
        self.bridge = worker.Worker(BOT, self, discord.VoiceClient, discord.FFmpegOpusAudio, self.emit)
        self.addAsyncCleanup(self.bridge.close)

    async def ws_connect(self, url, **_):
        return self.server

    def emit(self, op, **msg):
        if op == "gateway":
            asyncio.ensure_future(self.entered(msg["channel_id"]))
        elif op == "connected":
            self.online.set()

    async def entered(self, channel):
        channel = channel and str(channel)
        await self.bridge.handle({"op": "state", "guild_id": GUILD, "data": {
            "guild_id": str(GUILD), "user_id": str(BOT), "channel_id": channel, "session_id": "session"}})
        if channel:
            await self.bridge.handle({"op": "server", "guild_id": GUILD, "data": {
                "guild_id": str(GUILD), "token": "fake", "endpoint": "test.discord.media:443"}})

    async def test_a_friend_already_in_the_channel_hears_the_song(self):
        with tempfile.TemporaryDirectory() as folder:
            song = os.path.join(folder, "song.m4a")
            tone = f"sine=frequency=440:duration={SECONDS}"
            subprocess.run(["ffmpeg", "-loglevel", "error", "-f", "lavfi", "-i", tone, "-c:a", "aac", song], check=True)
            await self.bridge.handle({"op": "join", "guild_id": GUILD, "channel_id": CHANNEL})
            async with asyncio.timeout(20):
                await self.online.wait()
                ended = asyncio.Event()
                loop = asyncio.get_running_loop()
                errors = []

                def after(error):
                    errors.append(error)
                    loop.call_soon_threadsafe(ended.set)

                self.bridge.rooms[GUILD].play(song, after)
                await ended.wait()
                await asyncio.sleep(0.2)
        self.assertEqual(errors, [None])
        self.assertIn(1, self.server.speaking)  # 头像亮了
        heard = [self.server.friend.hear(p) for p in self.server.packets]
        loud = [v for v in heard if v is not None and v > 500]
        self.assertGreater(len(heard), SECONDS * 50 * 0.8)
        self.assertGreater(len(loud), len(heard) * 0.8, f"发了 {len(heard)} 段，对面只听到 {len(loud)} 段有声音的")


if __name__ == "__main__":
    unittest.main()
