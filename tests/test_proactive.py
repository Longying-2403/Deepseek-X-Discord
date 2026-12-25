"""2.10.0 主动发言：平时隔几分钟看一眼，聊起来了就跟着。

- 平时：每 check_minutes～1.5 倍分钟（随机）看一眼。最近 5 分钟没人说话就不问模型；有人在聊就等停一下再判断，
  更早攒下的消息只当背景（写明是几分钟以前说的）。
- 它开了口（或者有人叫了它、它回了）以后跟着这场聊天：有人说话，停 5 秒就看要不要接；两次判断之间隔 30～45 秒。
- 5 分钟没人说话、或者连着 3 次都决定不说，就回到平时。
- 安静档不跟着；主动发言没开的频道，被叫了也不跟着。"""

from __future__ import annotations

import json
import random
import re
import unittest

from helpers import CHANNEL, GUILD, OWNER, make_engine, msg
from test_engine import REPLY

from dsbot.config import PRESETS, check_range
from dsbot.engine import FOLLOW_PASSES, FRESH_SECONDS, SPEAK_GAP
from dsbot.llm import LLMError
from dsbot.memory import CardStore, MemoryStore
from dsbot.models import FileAttachment, LinkRef
from dsbot.prompts import HINT_FOLLOW, HINT_PROACTIVE, STALE_NOTE

PASS = '{"actions": []}'


class Shortest(random.Random):
    """随机的间隔都取最短的那头（测试里好算）。"""

    def uniform(self, a, b):
        return a


def setup(answers, **defaults):
    """answers：模型依次答什么（用完了就一直不说）。主动发言开着。"""
    left = list(answers)
    engine, llm, transport, clock = make_engine(lambda call: left.pop(0) if left else PASS, defaults={"proactive": True, **defaults})
    engine.rng = Shortest()
    return engine, llm, transport, clock


def text(call):
    content = call["messages"][-1]["content"]
    return content if isinstance(content, str) else "\n".join(p.get("text", "") for p in content)


class Case(unittest.IsolatedAsyncioTestCase):
    async def say(self, engine, mid, words="嗯", author=11, **kw):
        await engine.handle_message(msg(mid, words, author=author, **kw))

    async def look(self, engine, clock, seconds):
        clock.advance(seconds)
        await engine.tick()
        await engine.drain()


class Glance(Case):
    async def test_judges_once_then_waits_minutes(self):
        engine, llm, transport, clock = setup([PASS, PASS])
        await self.say(engine, 501, "今晚吃啥")
        await self.look(engine, clock, 31)  # 第一次：有人说话、停了 30 秒就看
        self.assertEqual(len(llm.calls), 1)
        self.assertTrue(text(llm.calls[0]).endswith(HINT_PROACTIVE))
        st = engine.states[CHANNEL]
        self.assertFalse(st.following)  # 没开口：不跟着
        self.assertEqual(st.next_check_at, clock() + 5 * 60)  # 普通档：5～8 分钟后再看（这里取最短）
        await self.say(engine, 502, "火锅吧", author=12)
        await self.look(engine, clock, 120)
        await self.look(engine, clock, 120)
        self.assertEqual(len(llm.calls), 1)  # 还没到下一眼：有人说话也不判断
        await self.say(engine, 503, "那就火锅", author=13)
        await self.look(engine, clock, 61)
        self.assertEqual(len(llm.calls), 2)  # 到点了，最近有人在聊：看一眼
        self.assertIn("#2 小雨：火锅吧" if "小雨" in text(llm.calls[1]) else "火锅吧", text(llm.calls[1]))

    async def test_nothing_new_costs_nothing(self):
        engine, llm, transport, clock = setup([PASS])
        await self.say(engine, 501, "有人吗")
        await self.look(engine, clock, 31)
        self.assertEqual(len(llm.calls), 1)
        await self.say(engine, 502, "没人啊", author=12)
        await self.look(engine, clock, 5 * 60 + FRESH_SECONDS + 10)  # 到点了，但最后一句已经是 5 分钟多以前的
        self.assertEqual(len(llm.calls), 1)  # 不问模型
        st = engine.states[CHANNEL]
        self.assertEqual(len(st.pending), 1)  # 那句留着当背景
        self.assertEqual(st.next_check_at, clock() + 5 * 60)  # 过几分钟再看

    async def test_old_messages_are_only_background(self):
        engine, llm, transport, clock = setup([PASS, REPLY(None, "我也想吃")])
        await self.say(engine, 501, "早安")
        await self.look(engine, clock, 31)
        await self.say(engine, 502, "十分钟前的话", author=12)
        clock.advance(600)
        await self.say(engine, 503, "刚说的话", author=13)
        await self.look(engine, clock, 31)
        self.assertEqual(len(llm.calls), 2)
        user = text(llm.calls[1])
        note = STALE_NOTE.format(minutes=5)
        self.assertIn(note, user)
        self.assertLess(user.index("十分钟前的话"), user.index(note))  # 旧的在说明上面
        self.assertLess(user.index(note), user.index("刚说的话"))  # 最近的在下面
        self.assertNotIn(STALE_NOTE.split("{")[0], text(llm.calls[0]))  # 没有旧消息时不写

    async def test_waits_for_a_lull_and_not_forever(self):
        engine, llm, transport, clock = setup([])
        for i in range(40):
            await self.say(engine, 600 + i, f"刷屏{i}", author=11 + i % 2)
            await engine.tick()
            await engine.drain()
            if llm.calls:
                break
            clock.advance(10)
        self.assertEqual(len(llm.calls), 1)
        self.assertGreaterEqual(i * 10, engine.cfg.defaults["max_wait_seconds"])  # 一直有人说：等够了也看一次

    async def test_interval_is_random_within_the_range(self):
        engine, llm, transport, clock = setup([])
        engine.rng = random.Random(7)
        view = engine.view(engine.state(CHANNEL, GUILD))
        got = [engine._check_interval(view) for _ in range(200)]
        self.assertTrue(all(5 * 60 <= g <= 8 * 60 for g in got))
        self.assertGreater(max(got) - min(got), 60)
        self.assertEqual([check_range(m) for m in (10, 5, 3, 1)], [(10, 15), (5, 8), (3, 5), (1, 2)])
        self.assertEqual(PRESETS, {"安静": {"check_minutes": 10, "follow": False}, "普通": {"check_minutes": 5, "follow": True}, "话痨": {"check_minutes": 3, "follow": True}})


class Follow(Case):
    async def start(self, answers, **defaults):
        """它平时看一眼时开了口：开始跟着。"""
        engine, llm, transport, clock = setup([REPLY(None, "我也想吃火锅"), *answers], **defaults)
        await self.say(engine, 501, "今晚吃啥")
        await self.look(engine, clock, 31)
        self.assertEqual(len(llm.calls), 1)
        return engine, llm, transport, clock

    async def test_keeps_up_once_it_spoke(self):
        engine, llm, transport, clock = await self.start([REPLY(None, "辣锅")])
        st = engine.states[CHANNEL]
        self.assertTrue(st.following)
        await self.say(engine, 502, "那你要什么锅", author=12)
        await self.look(engine, clock, 10)
        self.assertEqual(len(llm.calls), 1)  # 刚说过话：隔 30～45 秒才再判断
        await self.look(engine, clock, SPEAK_GAP[0] - 10)
        self.assertEqual(len(llm.calls), 2)  # 不用等下一个“几分钟”
        user = text(llm.calls[1])
        self.assertTrue(user.endswith(HINT_FOLLOW))
        self.assertNotIn(STALE_NOTE.split("{")[0], user)
        self.assertTrue(st.following)

    async def test_judges_soon_after_someone_stops_talking(self):
        engine, llm, transport, clock = await self.start([PASS])
        clock.advance(60)
        await self.say(engine, 502, "对了", author=12)
        await self.look(engine, clock, 2)
        self.assertEqual(len(llm.calls), 1)  # 刚说完，可能还要接着说：等一下
        await self.look(engine, clock, 4)
        self.assertEqual(len(llm.calls), 2)  # 停了 5 秒：看要不要接

    async def test_not_every_sentence_is_judged(self):
        engine, llm, transport, clock = await self.start([PASS, PASS])
        clock.advance(60)
        await self.say(engine, 502, "第一句", author=12)
        await self.look(engine, clock, 6)
        self.assertEqual(len(llm.calls), 2)  # 判断了一次（没接）
        await self.say(engine, 503, "第二句", author=13)
        await self.look(engine, clock, 10)
        self.assertEqual(len(llm.calls), 2)  # 刚判断过：隔 30～45 秒才再看，不是每句话都问模型
        await self.look(engine, clock, SPEAK_GAP[0] - 10)
        self.assertEqual(len(llm.calls), 3)

    async def test_goes_back_after_passing_several_times(self):
        engine, llm, transport, clock = await self.start([PASS] * FOLLOW_PASSES)
        st = engine.states[CHANNEL]
        for i in range(FOLLOW_PASSES):
            self.assertTrue(st.following)
            await self.say(engine, 510 + i, f"他们自己聊{i}", author=12 + i)
            await self.look(engine, clock, 50)
        self.assertEqual(len(llm.calls), 1 + FOLLOW_PASSES)
        self.assertFalse(st.following)  # 连着几次没话说：回到平时
        self.assertEqual(st.next_check_at, clock() + 5 * 60)
        await self.say(engine, 520, "还在聊", author=12)
        await self.look(engine, clock, 50)
        self.assertEqual(len(llm.calls), 1 + FOLLOW_PASSES)  # 平时：要等几分钟

    async def test_a_reply_resets_the_count(self):
        engine, llm, transport, clock = await self.start([PASS, PASS, REPLY(None, "哈哈"), PASS, PASS])
        st = engine.states[CHANNEL]
        for i in range(5):
            await self.say(engine, 510 + i, f"聊{i}", author=12 + i)
            await self.look(engine, clock, 50)
        self.assertTrue(st.following)  # 中间接了一句：重新数
        self.assertEqual(st.passes, 2)

    async def test_goes_back_after_five_quiet_minutes(self):
        engine, llm, transport, clock = await self.start([])
        st = engine.states[CHANNEL]
        await self.look(engine, clock, 200)
        self.assertTrue(st.following)
        await self.say(engine, 502, "等等", author=12)  # 有人说话：重新算 5 分钟
        await self.look(engine, clock, 10)
        self.assertEqual(len(llm.calls), 2)
        clock.advance(301)
        await self.say(engine, 503, "过了很久才有人说话", author=13)
        st.last_activity_at = clock() - 301  # 这句到之前已经安静了 5 分钟多
        await engine.tick()
        await engine.drain()
        self.assertFalse(st.following)
        self.assertEqual(len(llm.calls), 2)  # 回到平时：这句等下一眼

    async def test_called_and_answered_starts_following(self):
        engine, llm, transport, clock = setup([REPLY(1, "在"), REPLY(None, "可以啊")])
        await self.say(engine, 501, "@小D 在吗", mentions_bot=True)
        await engine.drain()
        st = engine.states[CHANNEL]
        self.assertTrue(st.following)  # 有人叫了它、它回了：接着留意
        await self.say(engine, 502, "那一起打游戏不", author=12)
        await self.look(engine, clock, SPEAK_GAP[0] + 1)
        self.assertEqual(len(llm.calls), 2)
        self.assertTrue(text(llm.calls[1]).endswith(HINT_FOLLOW))

    async def test_mentions_are_never_held_back(self):
        engine, llm, transport, clock = await self.start([REPLY(2, "在")])
        await self.say(engine, 502, "@小D 你说呢", author=12, mentions_bot=True)
        await engine.drain()
        self.assertEqual(len(llm.calls), 2)  # 叫它的马上回，不管 30～45 秒

    async def test_not_where_proactive_is_off(self):
        engine, llm, transport, clock = make_engine(lambda call: REPLY(1, "在"))
        engine.rng = Shortest()
        await self.say(engine, 501, "@小D 在吗", mentions_bot=True)
        await engine.drain()
        st = engine.states[CHANNEL]
        self.assertFalse(st.following)  # 主动发言没开：被叫了也不跟着
        await self.say(engine, 502, "然后呢", author=12)
        await self.look(engine, clock, 600)
        self.assertEqual(len(llm.calls), 1)

    async def test_quiet_preset_does_not_follow(self):
        engine, llm, transport, clock = await self.start([], **PRESETS["安静"])
        st = engine.states[CHANNEL]
        self.assertFalse(st.following)  # 安静档：说完就回到平时
        self.assertEqual(st.next_check_at, clock() + 10 * 60)
        await self.say(engine, 502, "然后呢", author=12)
        await self.look(engine, clock, 9 * 60)
        self.assertEqual(len(llm.calls), 1)

    async def test_turning_follow_off_takes_effect_at_once(self):
        engine, llm, transport, clock = await self.start([])
        st = engine.states[CHANNEL]
        engine.settings.set("guild", GUILD, "follow", False)
        await self.say(engine, 502, "然后呢", author=12)
        await self.look(engine, clock, 50)
        self.assertFalse(st.following)
        self.assertEqual(len(llm.calls), 1)

    async def test_status_says_what_it_is_doing(self):
        engine, llm, transport, clock = await self.start([])
        status = engine.status(GUILD, CHANNEL, None)
        self.assertTrue(status["following"])
        st = engine.states[CHANNEL]
        engine._stop_following(st, engine.view(st), clock())
        status = engine.status(GUILD, CHANNEL, None)
        self.assertFalse(status["following"])
        self.assertEqual(status["next_check_in"], 5 * 60)


class Jukebox:
    def __init__(self):
        self.asked = []

    async def tick(self):
        return None

    def status(self, guild_id):
        return None

    def round_state(self, guild_id):
        return None

    async def play(self, guild_id, channel_id, user_id, user_name, query, **kw):
        self.asked.append((user_id, query))
        return "开始播放：《晴天》"


class AskedWhileFollowing(Case):
    """正跟着聊的时候，有人没 @ 它、接着让它办事：不能只在嘴上说办了，按他叫了它真的去办。"""

    CLAIM = {"type": "reply", "messages": ["办好了"]}

    async def start(self, answers, **defaults):
        engine, llm, transport, clock = setup([REPLY(1, "在"), *answers], **defaults)
        await self.say(engine, 501, "@小D 在吗", mentions_bot=True)
        await engine.drain()
        self.assertTrue(engine.states[CHANNEL].following)
        clock.advance(50)
        return engine, llm, transport, clock

    def answer(self, *actions):
        return json.dumps({"actions": list(actions)}, ensure_ascii=False)

    def called(self, call, words):
        """这次请求里，说这话的那条是不是写着在叫它（重来一轮时编号会往后排）。"""
        user = text(call)
        return f"（{re.search(rf'^(#[0-9]+) [^：]*：{words}', user, re.M)[1]} 在叫你" in user

    async def test_a_song_is_really_requested(self):
        play = {"type": "music", "op": "play", "query": "晴天", "to": 2}
        engine, llm, transport, clock = await self.start([self.answer(play, self.CLAIM), self.answer(play), REPLY(2, "放上了")])
        engine.music = box = Jukebox()
        await self.say(engine, 502, "进语音频道放首晴天")
        await self.say(engine, 503, "哈哈", author=12)
        await self.look(engine, clock, 10)
        self.assertEqual(box.asked, [(11, "晴天")])
        self.assertEqual([s[1] for s in transport.sent], ["在", "放上了"])  # 那句空话没发
        self.assertTrue(text(llm.calls[1]).endswith(HINT_FOLLOW))
        self.assertTrue(self.called(llm.calls[2], "进语音频道放首晴天"))
        rows = [r[0] for r in engine.store.db.execute("SELECT outcome FROM usage ORDER BY id")]
        self.assertEqual(rows, ["reply", "discarded", "music", "reply"])

    async def test_what_counts_as_being_asked(self):
        called, silent, said = "当成叫了它", "办不了，也不说办了", "和让它办事无关，照常说"
        cases = [
            ({"type": "music", "op": "skip"}, called),
            ({"type": "remind", "in_minutes": 10, "text": "关火"}, called),
            ({"type": "remind", "op": "cancel", "text": "关火"}, silent),  # 说“取消了”是空话，要明确叫它
            ({"type": "memory", "add": "周五聚餐"}, called),
            ({"type": "card", "to": 3, "text": "叫他老大"}, said),  # 改人设卡要本人明确叫它。话照说，定期整理时会记下来
            ({"type": "read", "to": 2}, called),
            ({"type": "persona", "to": 3, "text": "改成海盗"}, silent),  # 改人设、操作电脑要明确叫它
            ({"type": "desktop", "op": "open", "target": "steam"}, silent),
            ({"type": "who", "name": "群友11"}, said),  # 它自己想查的，不是别人让它办的
            ({"type": "recall", "channel": "游戏"}, said),
            ({"type": "read", "to": 3}, said),  # 带链接的不是文件：另有“主动读链接”管着
            ({"type": "read", "to": 99}, said),
            ({"type": "react", "to": 3, "emoji": "👍"}, said),
        ]
        for action, fate in cases:
            with self.subTest(action=action):
                engine, llm, transport, clock = await self.start([self.answer(action, self.CLAIM)], links=False, proactive_links=False)
                await self.say(engine, 502, "这份", author=OWNER, files=[FileAttachment("笔记.txt", "text/plain", 8)])
                await self.say(engine, 503, "帮个忙 https://example.org/a", author=OWNER, links=[LinkRef(url="https://example.org/a")])
                await self.look(engine, clock, 10)
                self.assertEqual("办好了" in [s[1] for s in transport.sent], fate == said)
                self.assertEqual(len(llm.calls), 3 if fate == called else 2)
                if fate == called:  # 只有一个人在说话，就是他要的，算在他最后那句上
                    self.assertTrue(self.called(llm.calls[2], "帮个忙"))

    async def test_a_bystander_is_never_taken_for_the_one_who_asked(self):
        called, silent, said = "算在 #2 上", "分不清：谁都不算，也不说办了", "照常说话"
        song = {"type": "music", "op": "play", "query": "晴天"}
        stop = {"type": "music", "op": "stop"}
        remind = {"type": "remind", "in_minutes": 10, "text": "关火"}
        cancel = {"type": "remind", "op": "cancel", "text": "关火"}
        card = {"type": "card", "text": "笨蛋"}
        note = {"type": "memory", "add": "周五聚餐"}
        to = lambda n: {**self.CLAIM, "to": n}
        cases = [  # 群友11 说了 #2，群友12 接着说了 #3
            ([{**song, "to": 2}, self.CLAIM], called),
            ([song, to(2)], called),  # 没写是谁要的：看它在回谁
            ([song, self.CLAIM], silent),
            ([song, to(2), to(3)], silent),
            ([{**remind, "to": 2}, self.CLAIM], called),
            ([remind, self.CLAIM], silent),
            ([{**stop, "to": 2}, self.CLAIM], called),
            ([stop, to(2)], silent),  # 停歌要看他在不在那个语音频道里：它在回谁，不等于是谁要停
            ([{**card, "to": 3}, to(2)], said),  # 改谁的卡、取消谁的提醒，不能凭它写的编号
            ([{**cancel, "to": 3}, to(2)], silent),
            ([note, to(2)], called),
            ([note, self.CLAIM], said),  # 它顺手想记一条，不耽误说话
        ]
        for actions, fate in cases:
            with self.subTest(actions=actions):
                engine, llm, transport, clock = await self.start([self.answer(*actions)])
                await self.say(engine, 502, "有件事")
                await self.say(engine, 503, "哈哈", author=12)
                await self.look(engine, clock, 10)
                self.assertEqual("办好了" in [s[1] for s in transport.sent], fate == said)
                self.assertEqual(len(llm.calls), 3 if fate == called else 2)
                if fate == called:
                    self.assertTrue(self.called(llm.calls[2], "有件事"))

    async def test_a_request_from_an_earlier_round_stays_with_the_one_who_made_it(self):
        play = {"type": "music", "op": "play", "query": "晴天", "to": 2}
        for later, asked in ((12, False), (11, True)):  # 先是群友11 要的，它那时没理：后来说话的是别人，或者还是他自己
            with self.subTest(later=later):
                engine, llm, transport, clock = await self.start([PASS, self.answer(play, {**self.CLAIM, "to": 2})])
                await self.say(engine, 502, "放首晴天")
                await self.look(engine, clock, 10)
                await self.say(engine, 503, "在听吗", author=later)
                await self.look(engine, clock, 50)
                self.assertEqual([s[1] for s in transport.sent], ["在"])
                self.assertEqual(len(llm.calls), 4 if asked else 3)
                if asked:
                    self.assertTrue(self.called(llm.calls[3], "在听吗"))

    async def beside(self, *done, **kw):
        """群友11 说了 #2，群友12 说了 #3，后者按叫了它重来一轮（编号往后排：#4、#5）。那一轮它写了 done。"""
        note = {"type": "memory", "add": "周五聚餐"}
        engine, llm, transport, clock = await self.start([self.answer(note, {**self.CLAIM, "to": 3}), self.answer(*done)])
        for key, value in kw.items():
            setattr(engine, key, value)
        await self.say(engine, 502, "会议那条提醒取消吧")
        await self.say(engine, 503, "记一下周五聚餐", author=12, name="小雨")
        for uid in (11, 12):
            engine.store.db.execute(
                "INSERT INTO reminders(owner_id,owner_name,guild_id,channel_id,dm,private,targets,text,due_at,created_at,status) "
                "VALUES (?,'某人',?,?,0,0,'[]','会议',?,0,'set')", (uid, GUILD, CHANNEL, clock() + 9000)
            )
        await self.look(engine, clock, 10)
        self.assertTrue(self.called(llm.calls[2], "记一下周五聚餐"))
        return engine, transport

    async def test_in_the_round_that_follows_everyone_keeps_their_own_name(self):
        engine, transport = await self.beside({"type": "remind", "op": "cancel", "text": "会议", "to": 4}, {"type": "reply", "messages": ["好"]})
        self.assertIn("⏰ 阿明，查看、取消提醒要 @ 我说", str(transport.cards))
        left = engine.store.db.execute("SELECT COUNT(*) FROM reminders WHERE status='set'").fetchone()[0]
        self.assertEqual(left, 2)  # 谁的提醒都不该取消

    async def test_a_new_reminder_in_that_round_belongs_to_the_one_who_said_it(self):
        engine, transport = await self.beside({"type": "remind", "in_minutes": 10, "text": "关火", "to": 4}, {"type": "reply", "messages": ["好"]})
        owner = engine.store.db.execute("SELECT owner_id FROM reminders WHERE text='关火'").fetchone()[0]
        self.assertEqual(owner, 11)

    async def test_songs_in_that_round_are_asked_for_by_the_one_who_said_it(self):
        box = Jukebox()
        stop = {"type": "music", "op": "stop"}  # 停歌没写是谁要的，旁边又有别人说话：不停
        await self.beside(stop, {"type": "music", "op": "play", "query": "晴天", "to": 4}, {"type": "music", "op": "play", "query": "稻香"}, music=box)
        self.assertEqual(box.asked, [(11, "晴天"), (12, "稻香")])

    async def test_an_older_reminder_of_someone_else_is_not_claimed_to_be_set(self):
        note = {"type": "memory", "add": "周五聚餐"}
        late = {"type": "remind", "in_minutes": 10, "text": "关火", "to": 2}
        engine, llm, transport, clock = await self.start([PASS, self.answer(note), self.answer(late, {"type": "reply", "messages": ["都记下了"]})])
        await self.say(engine, 502, "十分钟后提醒我关火")  # 它那时没理
        await self.look(engine, clock, 10)
        await self.say(engine, 503, "记一下周五聚餐", author=12)
        await self.look(engine, clock, 50)
        self.assertIn("分不清是谁要的提醒，这次没设", str(transport.cards))
        self.assertEqual(engine.store.db.execute("SELECT COUNT(*) FROM reminders").fetchone()[0], 0)

    async def test_notes_and_confirm_buttons_count_as_doing_something(self):
        for kind in ("memory", "remind"):
            with self.subTest(kind=kind):
                engine, llm, transport, clock = await self.start([])
                engine.memory = memory = MemoryStore(":memory:")
                self.addCleanup(memory.close)
                things = iter(range(100))

                def respond(call):
                    what = f"第{next(things)}件事"
                    return self.answer({"type": "memory", "add": what} if kind == "memory" else {"type": "remind", "in_minutes": 10, "text": what})

                llm.responder = respond
                for i in range(5):
                    await self.say(engine, 510 + i, "再记一件")
                    before = len(llm.calls)
                    await self.look(engine, clock, 50)
                    self.assertGreaterEqual(len(llm.calls), before + 2, i)
                self.assertTrue(engine.states[CHANNEL].following)

    async def test_a_card_in_that_round_is_left_alone(self):
        cards = CardStore(":memory:")
        self.addCleanup(cards.close)
        await self.beside({"type": "card", "to": 5, "text": "笨蛋"}, {"type": "reply", "messages": ["好"]}, cards=cards)
        self.assertIsNone(cards.get(GUILD, 12))

    async def test_requests_that_were_carried_out_do_not_end_the_conversation(self):
        engine, llm, transport, clock = await self.start([])
        play = {"type": "music", "op": "play", "query": "晴天"}

        def respond(call):
            called = re.search(r"（#([0-9]+) 在叫你", text(call))
            return self.answer({"type": "react", "to": int(called[1]), "emoji": "👌"} if called else play)

        llm.responder = respond
        for i in range(5):  # 每次都只加个表情，不说话
            await self.say(engine, 510 + i, "再放一首")
            before = len(llm.calls)
            await self.look(engine, clock, 50)
            self.assertEqual(len(llm.calls), before + 2, i)
        self.assertTrue(engine.states[CHANNEL].following)

    async def test_two_people_asking_at_once_are_both_heard(self):
        play = {"type": "music", "op": "play", "query": "晴天", "to": 2}
        remind = {"type": "remind", "in_minutes": 10, "text": "关火", "to": 3}
        engine, llm, transport, clock = await self.start([self.answer(play, remind, self.CLAIM)])
        await self.say(engine, 502, "放首晴天")
        await self.say(engine, 503, "十分钟后提醒我关火", author=12)
        await self.say(engine, 504, "哈哈", author=13)
        await self.look(engine, clock, 10)
        self.assertRegex(text(llm.calls[2]), r"（#[0-9]+、#[0-9]+ 在叫你")  # 各算各的，提醒不会记到点歌的人头上

    async def test_calling_too_often_cannot_be_worked_around_by_chatting_on(self):
        play = {"type": "music", "op": "play", "query": "晴天", "to": 2}
        engine, llm, transport, clock = await self.start([self.answer(play, self.CLAIM)], mention_rate_limit=1)
        await self.say(engine, 502, "@小D 放首晴天", mentions_bot=True)  # 一分钟里第二次 @ 它：这次先不理
        await self.look(engine, clock, 9)
        self.assertEqual(([s[1] for s in transport.sent], len(llm.calls)), (["在"], 2))

    async def test_a_failed_request_is_not_tried_again_and_again(self):
        engine, llm, transport, clock = await self.start([])

        def respond(call):
            if "在叫你" in text(call):
                raise LLMError("超时", timeout=True)
            asked = re.search(r"^#([0-9]+) [^：]*：放首晴天", text(call), re.M)
            return self.answer({"type": "music", "op": "play", "query": "晴天", "to": int(asked[1])}, self.CLAIM) if asked else PASS

        llm.responder = respond
        await self.say(engine, 502, "放首晴天")
        await self.look(engine, clock, 10)
        self.assertEqual(len(llm.calls), 3)  # 看了一眼，按叫了它办，没办成
        self.assertEqual([r[2] for r in transport.reactions], ["⚠️"])
        for i in range(8):
            await self.say(engine, 510 + i, "怎么没反应")
            await self.look(engine, clock, 65)
        failed = [c for c in llm.calls if "在叫你" in text(c)]
        self.assertEqual(len(failed), 1 + 1)  # 最开始那句“在吗”，和这一次

    async def test_asking_and_then_saying_nothing_does_not_look_again_at_once(self):
        engine, llm, transport, clock = await self.start([])
        notes = iter(range(100))
        llm.responder = lambda call: PASS if "在叫你" in text(call) else self.answer({"type": "memory", "add": f"第{next(notes)}件事"})
        looks = []
        for i in range(30):
            await self.say(engine, 510 + i, "他们自己聊")
            before = len(llm.calls)
            await self.look(engine, clock, 10)
            if len(llm.calls) > before:
                looks.append(i)
        self.assertGreaterEqual(min(b - a for a, b in zip(looks, looks[1:])), SPEAK_GAP[0] // 10)
        self.assertFalse(engine.states[CHANNEL].following)  # 连着几次都没话说：回到平时
        self.assertEqual(len(looks), FOLLOW_PASSES)

    async def test_private_notes_come_along_only_when_really_called(self):
        play = {"type": "music", "op": "play", "query": "晴天"}
        engine, llm, transport, clock = await self.start([self.answer(play, self.CLAIM), REPLY(None, "放上了"), REPLY(None, "嗯")])
        engine.memory = memory = MemoryStore(":memory:")
        self.addCleanup(memory.close)
        memory.dm_add(11, "养了一只叫团子的猫", sensitive=False, via="chat", now=clock())
        engine.store.set_dm_home(11, GUILD, 900)
        await self.say(engine, 502, "放首晴天")
        await self.look(engine, clock, 10)
        self.assertTrue(self.called(llm.calls[2], "放首晴天"))
        self.assertNotIn("团子", str(llm.calls[2]["messages"]))
        await self.say(engine, 503, "@小D 你觉得呢", mentions_bot=True)
        await engine.drain()
        self.assertIn("团子", str(llm.calls[3]["messages"]))

    async def test_a_late_link_preview_does_not_lose_the_request(self):
        engine, llm, transport, clock = await self.start([])
        await self.say(engine, 502, "放这个 https://b23.tv/abc")
        st = engine.states[CHANNEL]
        st.pending[0].trigger = True  # 刚按叫了它处理，还没轮到
        self.assertTrue(engine.refresh_message(msg(502, "放这个 https://b23.tv/abc [链接预览: 晴天]")))
        self.assertTrue(st.pending[0].trigger)
        engine.refresh_message(msg(502, "@小D 放这个", mentions_bot=True))
        engine.refresh_message(msg(502, "不放了"))  # 本来 @ 了它、又把 @ 去掉：不算叫它了
        self.assertFalse(st.pending[0].trigger)

    async def test_a_glance_is_never_a_call(self):
        play = {"type": "music", "op": "play", "query": "晴天", "to": 1}
        engine, llm, transport, clock = setup([self.answer(play, self.CLAIM)])
        engine.music = box = Jukebox()
        await self.say(engine, 501, "谁来放首歌")
        await self.look(engine, clock, 31)
        self.assertEqual((box.asked, len(llm.calls), transport.sent), ([], 1, []))  # 不去放，也不说放了

    async def test_deleted_while_it_was_thinking(self):
        for to in ({"to": 2}, {}):  # 撤回以后只剩旁人说的话：不能算到旁人头上
            with self.subTest(to=to):
                play = {"type": "music", "op": "play", "query": "晴天", **to}
                engine, llm, transport, clock = await self.start([self.answer(play, {**self.CLAIM, **to})])
                engine.music = box = Jukebox()
                await self.say(engine, 502, "放首晴天")
                await self.say(engine, 503, "哈哈", author=12)

                async def gone(call):
                    engine.handle_delete(GUILD, CHANNEL, [502])

                llm.hook = gone
                await self.look(engine, clock, 10)
                self.assertEqual(([s[1] for s in transport.sent], box.asked, len(llm.calls)), (["在"], [], 2))
                self.assertEqual(engine.states[CHANNEL].pending, [])  # 看过就算看过了，不留着再看一遍


if __name__ == "__main__":
    unittest.main()
