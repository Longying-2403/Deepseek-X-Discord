"""Discord 语音适配。只接受 Rust 的 JSON 行，主网关和队列由 Rust 持有。

启动参数是 Bot ID 和可选的只读曲库目录。不要传入 Bot 令牌或加载 .env。
discord.py 的 VoiceClient 管理语音 WebSocket、UDP、DAVE、音频线程及重连。
"""

import asyncio
import json
import logging
import os
from pathlib import Path
import re
import shutil
import stat
import subprocess
import sys
from types import SimpleNamespace

# 指定解复用器，防止把伪装成本地音频的播放列表交给 FFmpeg。
FORMATS = {
    "mp3": "mp3", "flac": "flac", "wav": "wav", "ogg": "ogg", "opus": "ogg",
    "m4a": "mov", "aac": "aac", "webm": "matroska",
}
ENDPOINT = re.compile(r"(?:wss://)?(?:[a-z0-9-]+\.)+discord\.(?:media|gg|com)(?::[0-9]{1,5})?")
MAX_LINE = 65536


def emit(op, **fields):
    print(json.dumps({"op": op, **fields}, separators=(",", ":")), flush=True)


def snowflake(value):
    if isinstance(value, str) and value.isascii() and value.isdigit() and len(value) <= 20:
        value = int(value)
    return value if type(value) is int and 0 < value < 2**64 else None


def audio_source(root, name, decoder):
    if (root is None or not isinstance(name, str) or not name or name[0] in ".-"
            or any(c in "/\\:" or not c.isprintable() for c in name)):
        raise ValueError
    fmt = FORMATS.get(Path(name).suffix[1:].lower())
    if not fmt:
        raise ValueError
    path = root / name
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1 or path.resolve(strict=True).parent != root:
        raise ValueError
    # 二次核对打开的文件。解码器只读这个管道，不接收文件名、网址或任意选项。
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0) | getattr(os, "O_BINARY", 0)
    stream = os.fdopen(os.open(path, flags), "rb")
    try:
        opened = os.fstat(stream.fileno())
        if not os.path.samestat(info, opened) or opened.st_nlink != 1:
            raise ValueError
        source = decoder(
            stream, pipe=True, bitrate=128, stderr=subprocess.DEVNULL,
            before_options=f"-nostdin -protocol_whitelist pipe -f {fmt}",
            options="-map 0:a:0 -vn -sn -dn",
        )
        return source, stream
    except Exception:
        stream.close()
        raise


class Channel:
    def __init__(self, guild, channel_id):
        self.guild = guild
        self.id = channel_id

    def _get_voice_client_key(self):
        return self.guild.id, "guild_id"


class Room:
    """每服一个 VoiceClient。只提供它访问的频道、成员和网关接口。"""

    def __init__(self, worker, gid, cid):
        self.worker = worker
        self.id = gid
        self.target = cid
        self.user = SimpleNamespace(id=worker.bot)
        self.me = SimpleNamespace(voice=SimpleNamespace(self_deaf=True, self_mute=False))
        self.loop = asyncio.get_running_loop()
        self.http = worker
        self.track = None
        self.online = False
        self.join_sent = False
        self.closing = None
        self.next_channel = None
        self.requested = asyncio.Event()
        client = SimpleNamespace(loop=self.loop, _connection=self)
        self.voice = worker.voice_client(client, self.get_channel(cid))
        self.task = self.loop.create_task(self.connect())

    def get_channel(self, cid):
        return Channel(self, cid)

    def current(self):
        return self.worker.rooms.get(self.id) is self

    def send(self, op, **fields):
        if self.current():
            self.worker.send(op, guild_id=self.id, **fields)

    async def change_voice_state(self, *, channel, **_):
        if channel is None:
            # 语音 websocket 与外部离开可能同时走清理。重复的 null 会误踢下一次连接。
            if not self.join_sent:
                return
            self.reconnecting()
        elif self.closing or channel.id != self.target:
            return
        self.join_sent = channel is not None
        self.requested.clear()
        self.send("gateway", channel_id=None if channel is None else channel.id)
        # discord.py 在 change_voice_state 返回后才创建事件等待任务。
        self.loop.call_soon(self.requested.set)

    def reconnecting(self):
        if self.online and not self.closing:
            self.send("reconnecting")
        self.online = False

    def _remove_voice_client(self, gid):
        # discord.py 在主动离开、被移出或连接失败时都会清理自己的缓存。
        if gid != self.id or not self.current():
            return
        self.requested.set()
        self.track = None
        del self.worker.rooms[gid]
        if self.next_channel and not self.worker.exiting:
            self.worker.join(gid, self.next_channel)
        else:
            self.worker.send("disconnected", guild_id=gid)

    async def connect(self):
        try:
            await self.voice.connect(reconnect=True, timeout=30.0, self_deaf=True)
            while self.current() and not self.closing:
                if not self.voice.is_connected():
                    self.reconnecting()
                elif not self.online:
                    self.online = True
                    self.send("connected", channel_id=self.target)
                await asyncio.sleep(0.25)
        except Exception:
            self.leave()
        finally:
            self.requested.set()

    async def update(self, op, data):
        if not isinstance(data, dict) or snowflake(data.get("guild_id")) != self.id:
            return
        # connect 发出 op 4 后才能交给库。两条网关事件谁先到都可以。
        await self.requested.wait()
        if not self.current():
            return
        if op == "state":
            if snowflake(data.get("user_id")) != self.user.id or "channel_id" not in data:
                return
            if data["channel_id"] is not None:
                if self.closing:
                    return
                if snowflake(data["channel_id"]) != self.target:
                    self.leave()  # 不跟随管理员移动到其他频道
                    return
                if not isinstance(data.get("session_id"), str) or not data["session_id"]:
                    return
            await self.voice.on_voice_state_update(data)
        elif not self.closing:
            endpoint = data.get("endpoint")
            if not endpoint or not data.get("token"):
                return
            if not isinstance(endpoint, str) or not ENDPOINT.fullmatch(endpoint):
                self.leave()
                return
            await self.voice.on_voice_server_update(data)

    def stop(self):
        self.track = None
        self.voice.stop()

    def play(self, key, name):
        self.stop()
        if self.closing or not self.online or not self.voice.is_connected():
            self.send("ended", id=key, ok=False)
            return
        ticket = object()
        self.track = ticket

        def finished(ok):
            if self.track is ticket:
                self.track = None
                self.send("ended", id=key, ok=ok)

        try:
            source, stream = audio_source(self.worker.root, name, self.worker.decoder)

            def after(error):
                # VoiceClient 的回调来自音频线程。切歌、停止或离开后旧回调失效。
                stream.close()
                if not self.loop.is_closed():
                    self.loop.call_soon_threadsafe(finished, error is None)

            try:
                self.voice.play(source, after=after)
            except Exception:
                source.cleanup()
                stream.close()
                raise
        except Exception:
            finished(False)

    def leave(self, next_channel=None):
        self.next_channel = next_channel
        if self.current() and not self.closing:
            self.stop()
            self.closing = self.loop.create_task(self.disconnect())

    async def disconnect(self):
        try:
            self.task.cancel()
            await asyncio.gather(self.task, return_exceptions=True)
            # 等主网关确认退出，避免下一次连接收到上一轮的离开事件。
            if self.current():
                await asyncio.wait_for(self.voice.disconnect(force=True), timeout=3.0)
        except Exception:
            pass
        finally:
            self._remove_voice_client(self.id)


class Worker:
    def __init__(self, bot, root, http, voice_client, decoder, send=emit):
        self.bot = bot
        self.root = root
        self.http = http
        self.voice_client = voice_client
        self.decoder = decoder
        self.send = send
        self.rooms = {}
        self.exiting = False

    async def ws_connect(self, url, *, compress=0):
        return await self.http.ws_connect(url, compress=compress, autoclose=False)

    def join(self, gid, cid):
        old = self.rooms.get(gid)
        if not old:
            try:
                self.rooms[gid] = Room(self, gid, cid)
            except Exception:
                self.send("disconnected", guild_id=gid)
        elif old.closing or old.target != cid:
            old.leave(cid)
        elif old.online:
            old.send("connected", channel_id=cid)

    async def handle(self, msg):
        if not isinstance(msg, dict) or not (gid := snowflake(msg.get("guild_id"))):
            return
        room = self.rooms.get(gid)
        op = msg.get("op")
        if op == "join":
            if cid := snowflake(msg.get("channel_id")):
                self.join(gid, cid)
        elif op == "play":
            key = msg.get("id")
            if type(key) is int and 0 <= key < 2**64:
                if room:
                    room.play(key, msg.get("path"))
                else:
                    self.send("ended", guild_id=gid, id=key, ok=False)
        elif room:
            if op in ("state", "server"):
                await room.update(op, msg.get("data"))
            elif op == "leave":
                room.leave()
            elif op == "stop":
                room.stop()
            elif op == "pause":
                room.voice.pause()
            elif op == "resume":
                room.voice.resume()
        elif op == "leave":
            self.send("disconnected", guild_id=gid)

    async def close(self):
        self.exiting = True
        rooms = list(self.rooms.values())
        for room in rooms:
            room.leave()
        await asyncio.gather(*(r.closing for r in rooms if r.closing), return_exceptions=True)


async def main():
    if os.name == "posix" and os.geteuid() == 0:
        os.setgroups([])
        os.setgid(65534)
        os.setuid(65534)
    import aiohttp
    import discord

    if (len(sys.argv) != 3 or not (bot := snowflake(sys.argv[1]))
            or discord.VoiceClient.warn_nacl or discord.VoiceClient.warn_dave):
        raise ValueError
    root = None
    if sys.argv[2]:
        root = Path(sys.argv[2])
        if not root.is_absolute() or root.is_symlink() or not root.is_dir() or not shutil.which("ffmpeg"):
            raise ValueError
        root = root.resolve(strict=True)
    async with aiohttp.ClientSession() as http:
        worker = Worker(bot, root, http, discord.VoiceClient, discord.FFmpegOpusAudio)
        emit("ready")
        try:
            while True:
                raw = await asyncio.to_thread(sys.stdin.buffer.readline, MAX_LINE + 1)
                if not raw or len(raw) > MAX_LINE:
                    break
                try:
                    msg = json.loads(raw)
                except (ValueError, RecursionError):
                    continue
                try:
                    await worker.handle(msg)
                except Exception:
                    if isinstance(msg, dict) and (room := worker.rooms.get(snowflake(msg.get("guild_id")))):
                        room.leave()
        finally:
            await worker.close()


if __name__ == "__main__":
    logging.disable(logging.CRITICAL)
    try:
        asyncio.run(main())
    except Exception:
        emit("unavailable")
