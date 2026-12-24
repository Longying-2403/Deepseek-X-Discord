"""点歌和语音的辅助进程。只接受 Rust 的 JSON 行，主网关由 Rust 持有。

启动参数是 Bot ID、项目目录、下载目录。不传 Bot 令牌和任何密钥，也不加载 .env。
找歌、下载、队列、放歌都是 dsbot/music.py，和 Python 版是同一份代码。
按歌名找歌用的联网搜索、每日次数和预算在 Rust 那边，见 Source.search。
语音 WebSocket、UDP、DAVE、音频线程及重连由 discord.py 的 VoiceClient 管。
"""

import asyncio
import contextvars
import itertools
import json
import logging
import os
from pathlib import Path
import re
import sys
import tempfile
from types import SimpleNamespace

ENDPOINT = re.compile(r"(?:wss://)?(?:[a-z0-9-]+\.)+discord\.(?:media|gg|com)(?::[0-9]{1,5})?")
MAX_LINE = 1024 * 1024
JOIN_WAIT = 25.0  # 进语音频道最多等多久
ASK_WAIT = 60.0  # 请 Rust 搜歌最多等多久
TICK = 5.0  # 多久看一次：没人了、放完很久了就离开
ASKING = contextvars.ContextVar("asking", default={})  # 正在办的是谁在哪里点的歌，搜歌时按他记账


class MusicError(Exception):
    """启动时换成 dsbot.music 里的那一个。"""


class VoiceNotReady(MusicError):
    pass


def emit(op, **fields):
    print(json.dumps({"op": op, **fields}, separators=(",", ":")), flush=True)


def snowflake(value):
    if isinstance(value, str) and value.isascii() and value.isdigit() and len(value) <= 20:
        value = int(value)
    return value if type(value) is int and 0 < value < 2**64 else None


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
        self.online = False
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
                if not (cid := snowflake(data["channel_id"])):
                    return
                if not isinstance(data.get("session_id"), str) or not data["session_id"]:
                    return
                if self.next_channel is None:
                    self.target = cid  # 管理员把它拖到了别的语音频道：跟过去接着放
            await self.voice.on_voice_state_update(data)
        elif not self.closing:
            endpoint = data.get("endpoint")
            if not endpoint or not data.get("token"):
                return
            if not isinstance(endpoint, str) or not ENDPOINT.fullmatch(endpoint):
                self.leave()
                return
            await self.voice.on_voice_server_update(data)

    def play(self, path, after):
        if self.closing or not self.online or not self.voice.is_connected():
            raise VoiceNotReady("语音还没连好")  # 先留在队列里：连好了再放，断了由定时检查清掉
        if self.voice.is_playing() or self.voice.is_paused():
            self.voice.stop()
        self.voice.play(self.worker.decoder(path, bitrate=128), after=after)

    def leave(self, next_channel=None):
        self.next_channel = next_channel
        if self.current() and not self.closing:
            self.voice.stop()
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


class Voice:
    """music.MusicPlayer 要的语音接口。谁在哪个语音频道由 Rust 从主网关转来。"""

    def __init__(self, worker):
        self.worker = worker

    def _room(self, gid):
        room = self.worker.rooms.get(gid)
        return room if room is not None and not room.closing else None

    def user_channel(self, gid, uid):
        found = self.worker.people.get(gid, {}).get(uid)
        return found[0] if found else None

    def bot_channel(self, gid):
        room = self._room(gid)
        return room.target if room else None

    def connected_guilds(self):
        return [gid for gid, room in self.worker.rooms.items() if not room.closing]

    def listeners(self, gid):
        here = self.bot_channel(gid)
        return sum(1 for cid, bot in self.worker.people.get(gid, {}).values() if cid == here and not bot)

    def channel_name(self, cid):
        return self.worker.names.get(cid) or "语音频道"

    async def connect(self, gid, cid):
        problem = self.worker.problems.get(cid)
        if problem:
            raise MusicError(problem)
        room = self._room(gid)
        if room is not None and room.target == cid:
            return
        self.worker.join(gid, cid)
        for _ in range(int(JOIN_WAIT / 0.1)):
            room = self.worker.rooms.get(gid)
            if room is None:
                raise MusicError("进不了那个语音频道")
            if room.target == cid and room.online:
                return
            await asyncio.sleep(0.1)
        await self.disconnect(gid)
        raise MusicError("连语音频道超时了（可能是网络问题），再试一次")

    def play(self, gid, path, on_end):
        room = self._room(gid)
        if room is None:
            raise VoiceNotReady("语音还没连好")
        room.play(path, on_end)

    def pause(self, gid):
        if room := self._room(gid):
            room.voice.pause()

    def resume(self, gid):
        if room := self._room(gid):
            room.voice.resume()

    def stop(self, gid):
        if room := self._room(gid):
            room.voice.stop()

    async def disconnect(self, gid):
        if room := self.worker.rooms.get(gid):
            room.leave()
            if room.closing:
                await asyncio.wait([room.closing])


class Worker:
    def __init__(self, bot, http, voice_client, decoder, send=emit):
        self.bot = bot
        self.http = http
        self.voice_client = voice_client
        self.decoder = decoder
        self.send = send
        self.rooms = {}
        self.people = {}  # 服务器 -> 用户 -> (语音频道, 是不是 bot)
        self.names = {}  # 语音频道 -> 名字
        self.problems = {}  # 语音频道 -> 进不去的原因，每次点歌时更新
        self.player = None
        self.exiting = False
        self.asks = {}  # 请 Rust 搜歌，等它回
        self.keys = itertools.count(1)
        self.tasks = set()
        self.reported = {}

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

    def spawn(self, work):
        task = asyncio.ensure_future(work)
        self.tasks.add(task)
        task.add_done_callback(self.tasks.discard)

    async def ask(self, op, **fields):
        """请 Rust 办一件事，等它的结果。"""
        key = next(self.keys)
        self.asks[key] = asyncio.get_running_loop().create_future()
        try:
            self.send(op, key=key, **fields)
            return await asyncio.wait_for(self.asks[key], ASK_WAIT)
        except asyncio.TimeoutError:
            return {}
        finally:
            del self.asks[key]

    async def say(self, channel_id, text):
        self.send("say", channel_id=channel_id, text=text)

    def report(self):
        """在放什么变了就告诉 Rust，它写进给模型看的那一句。"""
        if self.player is None:
            return
        for gid in {*self.reported, *self.rooms}:
            text = self.player.status(gid)
            if text != self.reported.get(gid):
                self.reported[gid] = text
                self.send("status", guild_id=gid, text=text)

    async def request(self, msg):
        """一次点歌，或者模型一轮里的几个动作：按顺序办，编号都照这一轮开始时的队列算。"""
        gid, cid, key = msg["guild_id"], snowflake(msg.get("channel_id")), msg.get("key")
        texts = []
        state = self.player.round_state(gid) if msg.get("round") else None
        for item in msg.get("items") or []:
            try:
                uid = snowflake(item["user_id"])
                if place := item.get("voice"):
                    self.names[place["id"]], self.problems[place["id"]] = place["name"], place["problem"]
                ASKING.set({"guild_id": gid, "channel_id": cid, "user_id": uid})
                texts.append(await self.perform(gid, cid, uid, item, state))
            except Exception:
                logging.getLogger("dsbot.music").exception("服务器 %s：点歌出错", gid)
                texts.append("点歌的时候出错了")
        self.report()
        self.send("done", key=key, texts=texts, queued=self.player.queued(gid))

    async def perform(self, gid, cid, uid, item, state):
        player, op = self.player, item.get("op")
        if op == "play":
            query = str(item.get("query") or "")
            if item.get("said"):
                query = music.pick_link(query, item["said"])  # 模型抄的链接可能抄错一两个字
            return await player.play(gid, cid, uid, str(item.get("name") or "某人"), query, state=state)
        if op == "skip":
            return await player.skip(gid, uid, state=state)
        if op == "remove":
            return await player.remove(gid, uid, [str(t) for t in item.get("targets") or []], state=state)
        if op == "clear":
            return await player.clear(gid, uid, state=state)
        if op in ("pause", "resume", "stop"):
            return await getattr(player, op)(gid, uid)
        return player.queue_text(gid, sep=str(item.get("sep") or "\n"))

    async def handle(self, msg):
        if not isinstance(msg, dict):
            return
        op = msg.get("op")
        if op == "found":
            waiting = self.asks.get(msg.get("key"))
            if waiting is not None and not waiting.done():
                waiting.set_result(msg)
            return
        if op == "reset":
            # 主网关重新登录：原来的语音会话都没了，等新的快照。
            self.people.clear()
            for room in list(self.rooms.values()):
                room.leave()
            return
        if not (gid := snowflake(msg.get("guild_id"))):
            return
        msg["guild_id"] = gid
        room = self.rooms.get(gid)
        if op == "people":
            self.people[gid] = {uid: (cid, bool(bot)) for uid, cid, bot in msg.get("people") or []}
        elif op == "places":
            self.names.update({cid: name for cid, name in msg.get("names") or []})
        elif op == "person":
            cid, uid = snowflake(msg.get("channel_id")), snowflake(msg.get("user_id"))
            if cid:
                self.people.setdefault(gid, {})[uid] = (cid, bool(msg.get("bot")))
            else:
                self.people.get(gid, {}).pop(uid, None)
        elif op == "request" and self.player is not None:
            self.spawn(self.request(msg))
        elif op == "choices" and self.player is not None:
            found = self.player.choices(gid, str(msg.get("typed") or ""))
            self.send("done", key=msg.get("key"), choices=found)
        elif op == "join":
            if cid := snowflake(msg.get("channel_id")):
                self.join(gid, cid)
        elif room:
            if op in ("state", "server"):
                await room.update(op, msg.get("data"))
            elif op == "leave":
                room.leave()
        elif op == "leave":
            self.send("disconnected", guild_id=gid)

    async def tick(self):
        while True:
            await asyncio.sleep(TICK)
            try:
                if self.player is not None:
                    await self.player.tick()
                self.report()
            except Exception:
                logging.getLogger("dsbot.music").exception("点歌的定时检查出错")

    async def close(self):
        self.exiting = True
        if self.player is not None:
            await self.player.close()
        for task in list(self.tasks):
            task.cancel()
        rooms = list(self.rooms.values())
        for room in rooms:
            room.leave()
        await asyncio.gather(*(r.closing for r in rooms if r.closing), return_exceptions=True)


class Relay(logging.Handler):
    """点歌的日志交给 Rust 一起写。"""

    def emit(self, record):
        try:
            text = record.getMessage()[:500]
            if record.exc_info and record.exc_info[1] is not None:
                text += f"：{record.exc_info[1]!r}"[:300]
            emit("log", level=record.levelname, text=text)
        except Exception:
            pass


def source_type(worker):
    from dsbot.net import HttpClient

    class Source(music.BiliSource):
        """按歌名找歌时先请 Rust 用 DeepSeek、Tavily 搜，都没有再用 B站自己的搜索。"""

        async def search(self, query, *, paid=None, pay=True):
            reply = await worker.ask("search", query=query[:200], **ASKING.get())
            if reply.get("refused"):
                raise MusicError(str(reply["refused"]), retry=False)
            found = music.rank(query, [(str(url), str(title)) for url, title in reply.get("results") or []])
            return found or music.rank(query, await self._call(self._bilisearch, query))

    return Source, HttpClient


def prepare_cache(path):
    """下载目录在数据目录里，那里只有 root 进得去：先进到里面再降权，之后只用相对路径。
    下载目录写不了时退回临时目录。"""
    for folder in (path, os.path.join(tempfile.gettempdir(), "dsbot-music")):
        try:
            os.makedirs(folder, exist_ok=True)
            for name in os.listdir(folder):  # 上次没来得及删的音频
                os.unlink(os.path.join(folder, name))
            os.chmod(folder, 0o777)
            os.chdir(folder)
            return True
        except OSError:
            continue
    return False


def drop_privileges():
    if os.name == "posix" and os.geteuid() == 0:
        os.setgroups([])
        os.setgid(65534)
        os.setuid(65534)


async def main():
    global music, MusicError, VoiceNotReady
    bot, project, cache = snowflake(sys.argv[1]), sys.argv[2], sys.argv[3]
    if not bot:
        raise ValueError
    ready = prepare_cache(cache)
    drop_privileges()
    sys.path.insert(0, project)
    from dsbot import music

    MusicError, VoiceNotReady = music.MusicError, music.VoiceNotReady
    problem = music.missing_parts()
    if not problem and not ready:
        problem = "建不了下载目录"
    if problem:
        emit("unavailable", reason=problem)
        return
    import aiohttp
    import discord

    if discord.VoiceClient.warn_nacl or discord.VoiceClient.warn_dave:
        emit("unavailable", reason="缺少语音加密用的库（用新的 Dockerfile 重新构建镜像）")
        return
    for name, level in (("dsbot", logging.INFO), ("discord", logging.WARNING)):
        log = logging.getLogger(name)
        log.setLevel(level)
        log.addHandler(Relay())
        log.propagate = False
    async with aiohttp.ClientSession() as http:
        worker = Worker(bot, http, discord.VoiceClient, discord.FFmpegOpusAudio)
        source, client = source_type(worker)
        worker.player = music.MusicPlayer(source(".", http=client()), Voice(worker), announce=worker.say)
        worker.spawn(worker.tick())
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
    logging.getLogger().addHandler(logging.NullHandler())
    try:
        asyncio.run(main())
    except Exception:
        emit("unavailable", reason="点歌的辅助进程启动失败")
