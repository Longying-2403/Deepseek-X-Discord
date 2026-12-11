"""3.1.0 主动读链接：没人叫它、它自己想接话时，大家聊的是某个链接里的内容，可以先打开那一个链接再说
（以前没人叫它时只看得到 Discord 的预览）。

- 主人的参数「主动读链接」，默认开；要开着读链接。关掉就和以前一样。
- 一轮只开一个链接，文件还是要有人叫它才看。和被叫到时共用每天打开链接的次数。
- 它不写 read 就不开：不会见到链接就开。冒泡、私信不受影响。"""

from __future__ import annotations

import json
import unittest

from helpers import CHANNEL, GUILD, make_engine, msg
from test_engine_files import doc
from test_links_images import PAGE, TWEET, FakeReader, link_msg, system_text, user_text
from test_proactive import PASS, Case, Shortest

from dsbot.config import SPECS, load_config
from dsbot.models import ChannelPlace
from dsbot.prompts import build_system_prompt

DM = 5000
OTHER_PAGE = "https://news.example.com/b/2"


def acts(*items):
    return json.dumps({"actions": list(items)}, ensure_ascii=False)


def read(to=1):
    return {"type": "read", "to": to}


def say(words, to=None):
    return {"type": "reply", "to": to, "messages": [words]}


def setup(answers, mode="all", engine_cfg=None, **defaults):
    left = list(answers)
    reader = FakeReader(mode)
    engine, llm, transport, clock = make_engine(
        lambda call: left.pop(0) if left else PASS, defaults={"proactive": True, **defaults}, link_reader=reader, engine_cfg=engine_cfg
    )
    engine.rng = Shortest()
    return engine, llm, transport, clock, reader


def opened(engine):
    return engine.store.count_usage(engine.ledger.day(engine.clock()), guild_id=GUILD, kind="link")


class Unasked(Case):
    async def post(self, engine, clock, mid=501, urls=(PAGE,), words="这篇讲得不错", **kw):
        await engine.handle_message(link_msg(mid, f"{words} {' '.join(urls)}", list(urls), **kw))
        await self.look(engine, clock, 31)

    async def test_opens_then_speaks(self):
        engine, llm, transport, clock, reader = setup([acts(read()), acts(say("看了，里面说的是 A 方案更省钱"))])
        await self.post(engine, clock)
        self.assertEqual([c[0] for c in reader.calls], [PAGE])
        self.assertEqual(len(llm.calls), 2)
        self.assertIn(f"{PAGE} 的正文", user_text(llm.calls[1]))  # 内容给它看了再说
        self.assertEqual([s[1] for s in transport.sent], ["看了，里面说的是 A 方案更省钱"])
        self.assertEqual(opened(engine), 1)

    async def test_does_not_open_unless_it_asks(self):
        engine, llm, transport, clock, reader = setup([PASS])
        await self.post(engine, clock)
        self.assertEqual((reader.calls, len(llm.calls)), ([], 1))  # 见到链接不会自己开：它写了 read 才开

    async def test_may_stay_silent_after_reading(self):
        engine, llm, transport, clock, reader = setup([acts(read()), PASS])
        await self.post(engine, clock)
        self.assertEqual((len(reader.calls), transport.sent), (1, []))

    async def test_off_means_preview_only(self):
        engine, llm, transport, clock, reader = setup([acts(read()), acts(say("不该有第二步"))], proactive_links=False)
        await self.post(engine, clock)
        self.assertEqual((reader.calls, len(llm.calls), transport.sent), ([], 1, []))

    async def test_needs_links_on(self):
        engine, llm, transport, clock, reader = setup([acts(read())], links=False)
        await self.post(engine, clock)
        self.assertEqual((reader.calls, len(llm.calls)), ([], 1))

    async def test_one_link_per_round(self):
        engine, llm, transport, clock, reader = setup([acts(read()), PASS])
        await self.post(engine, clock, urls=(PAGE, OTHER_PAGE))
        self.assertEqual([c[0] for c in reader.calls], [PAGE])
        self.assertIn("没人叫你时一次只打开一个链接", user_text(llm.calls[1]))

    async def test_one_message_per_round(self):
        engine, llm, transport, clock, reader = setup([acts(read(1), read(2)), PASS])
        await engine.handle_message(link_msg(501, PAGE, [PAGE]))
        await engine.handle_message(link_msg(502, OTHER_PAGE, [OTHER_PAGE], author=12))
        await self.look(engine, clock, 31)
        self.assertEqual([c[0] for c in reader.calls], [PAGE])

    async def test_files_still_need_a_call(self):
        engine, llm, transport, clock, reader = setup([acts(read()), PASS])
        seen = []

        async def no_read(*a, **kw):
            seen.append(a)
            raise AssertionError("没人叫它时不该读文件")

        engine.file_reader = no_read
        await engine.handle_message(msg(501, "周报发了", files=[doc("周报.docx")]))
        await self.look(engine, clock, 31)
        self.assertEqual(seen, [])
        self.assertIn("的文件要有人叫你才能看，这次没看", user_text(llm.calls[1]))

    async def test_file_and_link_in_one_message(self):
        engine, llm, transport, clock, reader = setup([acts(read()), PASS])
        await engine.handle_message(link_msg(501, f"看这个 {PAGE}", [PAGE], files=[doc("周报.docx")]))
        await self.look(engine, clock, 31)
        self.assertEqual([c[0] for c in reader.calls], [PAGE])  # 链接开了
        self.assertIn("的文件要有人叫你才能看，这次没看", user_text(llm.calls[1]))  # 文件没看

    async def test_shares_the_daily_limit(self):
        engine, llm, transport, clock, reader = setup([], engine_cfg={"daily_link_limit": 2})
        answers = iter([acts(read(1)), PASS, acts(read(2)), PASS, acts(read(3)), PASS])
        llm.responder = lambda call: next(answers, PASS)
        for i, url in enumerate((PAGE, OTHER_PAGE, "https://news.example.com/c/3")):
            clock.advance(10 * 60)
            await engine.handle_message(link_msg(600 + i, url, [url], author=12 + i))
            await self.look(engine, clock, 31)
        self.assertEqual(len(reader.calls), 2)  # 今天的 2 个用完了：第三次写了 read 也不开
        self.assertEqual(opened(engine), 2)
        self.assertEqual(len(llm.calls), 5)  # 第三轮只问一次：不为开不了的再问

    async def test_tweet_only_mode(self):
        engine, llm, transport, clock, reader = setup([acts(read()), PASS], mode="x")
        await self.post(engine, clock, urls=(TWEET,))
        self.assertEqual([c[0] for c in reader.calls], [TWEET])

    async def test_asked_round_is_unchanged(self):
        engine, llm, transport, clock, reader = setup([acts(read(1), read(2)), acts(say("都看了", 3))])
        await engine.handle_message(link_msg(501, PAGE, [PAGE], author=12))
        await engine.handle_message(link_msg(502, OTHER_PAGE, [OTHER_PAGE], author=13))
        clock.advance(200)
        await engine.handle_message(msg(503, "@小D 上面两个链接都看看", mentions_bot=True))
        await engine.drain()
        self.assertEqual(sorted(c[0] for c in reader.calls), sorted([PAGE, OTHER_PAGE]))  # 被叫到时照旧能开好几个

    async def test_bubble_round_is_left_alone(self):
        engine, llm, transport, clock, reader = setup([PASS])
        await self.post(engine, clock)
        st, view = engine.states[CHANNEL], engine.settings.view(GUILD, CHANNEL)
        self.assertTrue(engine._auto_links_ready(st, view, clock()))
        st.bubbling = True
        self.assertFalse(engine._auto_links_ready(st, view, clock()))


class Prompt(Case):
    def build(self, **kw):
        return build_system_prompt(guild="服", channel="频道", name="小D", persona="", summary=None, **kw)

    def test_tools_line(self):
        self.assertIn("- 打开链接：能用（没人叫你时也能打开）\n", self.build(links="all", auto_links=True))
        self.assertIn("- 打开链接：能用\n", self.build(links="all"))
        self.assertIn("别的网站只看得到 Discord 的预览（没人叫你时也能打开）\n", self.build(links="x", auto_links=True))
        self.assertNotIn("没人叫你时也能打开）\n", self.build(links="off", auto_links=True))  # 打不开：写了也没用

    def test_rules(self):
        rules = self.build(links="all", auto_links=True)
        self.assertIn("不打算接话就不开，别见到链接就开", rules)
        self.assertIn("文件还是要有人叫你才看", rules)

    async def test_engine_tells_the_model(self):
        engine, llm, transport, clock, reader = setup([PASS])
        await self.say(engine, 501, "有人吗")
        await self.look(engine, clock, 31)
        self.assertIn("- 打开链接：能用（没人叫你时也能打开）\n", system_text(llm.calls[0]))

    async def test_engine_does_not_say_so_when_off(self):
        engine, llm, transport, clock, reader = setup([PASS], proactive_links=False)
        await self.say(engine, 501, "有人吗")
        await self.look(engine, clock, 31)
        self.assertIn("- 打开链接：能用\n", system_text(llm.calls[0]))

    async def test_dm_is_unchanged(self):
        engine, llm, transport, clock, reader = setup([acts(say("在", 1))])
        transport.places[DM] = ChannelPlace(guild_id=GUILD, name="私信", dm=True)
        transport.dm_with[DM], transport.dm_users[DM] = "阿明", 11
        engine.store.set_dm_home(11, GUILD, DM)
        await engine.handle_message(msg(501, "在吗", channel_id=DM, mentions_bot=True, private=True))
        await engine.drain()
        self.assertIn("- 打开链接：能用\n", system_text(llm.calls[0]))  # 私信里每句都算叫它


class Settings(unittest.TestCase):
    def test_spec_and_default(self):
        import os
        import tempfile

        self.assertEqual((SPECS["proactive_links"].label, SPECS["proactive_links"].level), ("主动读链接", "owner"))
        with tempfile.TemporaryDirectory(ignore_cleanup_errors=True) as tmp:
            path = os.path.join(tmp, "config.toml")
            with open(path, "w", encoding="utf-8") as fh:
                fh.write("[bot]\n")
            cfg = load_config(path)
        self.assertIs(cfg.defaults["proactive_links"], True)  # 默认开

    def test_status(self):
        engine, llm, transport, clock, reader = setup([])
        self.assertTrue(engine.status(GUILD, CHANNEL, None, None)["auto_links"])
        engine.settings.set("guild", GUILD, "proactive_links", "关")
        self.assertFalse(engine.status(GUILD, CHANNEL, None, None)["auto_links"])


if __name__ == "__main__":
    unittest.main()
