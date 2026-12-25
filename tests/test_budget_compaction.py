"""3.0.2：每次付费请求之前先按估算占住额度以后，压缩旧记录、压缩前整理记忆跟点名一样算到 2 倍。

- 超了每日预算（还没到 2 倍）：点名照回，记录也照常压成摘要（不压的话越来越长，每次点名越来越贵，最后超过模型的上限）；
  压掉的原话照样整理进人设卡和长期记忆。
- 超过 2 倍：什么都不回，摘要也不压。
- 压缩前挑出来的那批，整理的时候额度不够（差一点也好、已经超了也好）：留着，等额度够了再整理，不直接放弃。"""

import json
import unittest

from helpers import CHANNEL, GUILD, make_engine, msg
from test_chatsync import HALL, connect, replies, say, world
from test_dm import OTHER
from test_memory import ACTIONS, REPLY, chat, is_review, stores, user_text

from dsbot.models import Completion, Usage
from dsbot.pricing import Pricing

FIRST = "第0句话"  # 压缩时压掉的那几轮里的一句


def summaries(llm):
    return [c for c in llm.calls if not c["json_mode"]]


def reviews(llm):
    return [c for c in llm.calls if is_review(c)]


def noting_the_first_words():
    """整理到压掉的那部分（有 FIRST 那一句）时记一条长期记忆；别的段不记。"""

    def review(call):
        hit = f"阿明：@小D {FIRST}" in user_text(call)  # 只认聊天记录里那一句（长期记忆里记下的那条不算）
        return json.dumps({"cards": [], "memory": [{"add": "阿明说了第0句话"}] if hit else []}, ensure_ascii=False)

    return review


async def long_chat(engine, clock, rounds=13):
    """点名聊几轮，每轮都很长（旧的一半够多了才压缩）。"""
    for i in range(rounds):
        await engine.handle_message(msg(501 + i, f"@小D 第{i}句话" + "很长" * 200, mentions_bot=True))
        await engine.drain()
        clock.advance(30)


async def overflow(engine, llm):
    """这一轮的上下文超过预算：回完以后压缩旧记录。"""
    llm.prompt_tokens = 40000
    await engine.handle_message(msg(600, "@小D 还在吗", mentions_bot=True))
    await engine.drain()


class SummaryCompletion(unittest.IsolatedAsyncioTestCase):
    async def test_truncated_summary_preserves_history_and_is_charged_once(self):
        answers = iter([Completion("聊到一半，接下来", None, Usage(output=2000), finish_reason="length"), "新的完整摘要"])
        engine, llm, transport, clock = make_engine(
            lambda call: ACTIONS(REPLY(None, "嗯")) if call["json_mode"] else next(answers)
        )
        llm.prompt_tokens = 10
        await long_chat(engine, clock, rounds=5)
        st = engine.states[CHANNEL]
        conv = st.conversation
        info = transport.channel_info(CHANNEL)
        engine.store.compact(conv, "先前完整摘要", 2)
        before = list(conv.turns)
        await engine._compact(st, conv, info, force=True)
        for current in (conv, engine.store.load_conversation(CHANNEL, GUILD)):
            self.assertEqual(current.turns, before)
            self.assertEqual(current.summary, "先前完整摘要")
        self.assertEqual(len(summaries(llm)), 1)
        day = engine.ledger.day(clock())
        self.assertEqual(engine.store.count_usage(day, guild_id=GUILD, kind="summary"), 1)

        await engine._compact(st, conv, info, force=True)
        self.assertLess(len(conv.turns), len(before))
        self.assertEqual(conv.summary, "新的完整摘要")
        self.assertEqual(engine.store.count_usage(day, guild_id=GUILD, kind="summary"), 2)

    async def test_overlong_or_twice_unfinished_summary_is_used(self):
        """写得太长的截短了用，连着两次没写完的也用：不能每次回复都再付一次压缩的钱。"""
        for text, tries in (("内容很长。" * 300, 1), ("聊到一半", 2)):
            engine, llm, transport, clock = make_engine(
                lambda call, text=text: ACTIONS(REPLY(None, "嗯"))
                if call["json_mode"]
                else Completion(text, None, Usage(output=2000), finish_reason="length")
            )
            llm.prompt_tokens = 10
            await long_chat(engine, clock, rounds=5)
            st = engine.states[CHANNEL]
            conv = st.conversation
            before = len(conv.turns)
            for n in range(1, tries + 1):
                await engine._compact(st, conv, transport.channel_info(CHANNEL), force=True)
                self.assertEqual(len(conv.turns) < before, n == tries)
            self.assertEqual(conv.summary, text[: engine.ec.summary_max_chars * 2])
            self.assertEqual(len(summaries(llm)), tries)


class OverDailyBudget(unittest.IsolatedAsyncioTestCase):
    async def test_mentions_keep_the_history_short(self):
        engine, llm, transport, clock = make_engine(
            lambda call: "摘要" if not call["json_mode"] else ACTIONS(REPLY(None, "嗯嗯")),
            defaults={"context_budget_tokens": 4000, "daily_budget_usd": 1.0},
        )
        llm.prompt_tokens = 5000
        engine.ledger.add(GUILD, 1.5, clock())  # 今天这个服务器已经花了 1.5 美元：超了，还没到 2 倍
        for i in range(14):
            await engine.handle_message(msg(501 + i, f"@小D 第{i}轮", mentions_bot=True))
            await engine.drain()
            clock.advance(30)
        self.assertEqual(len(transport.sent), 14)  # 点名照回
        self.assertGreaterEqual(len(summaries(llm)), 1)  # 记录照常压
        self.assertLessEqual(len(engine.states[CHANNEL].conversation.turns), 20)  # 没压的话是 28 条，还在涨
        day = engine.ledger.day(clock())
        self.assertGreaterEqual(engine.store.count_usage(day, guild_id=GUILD, kind="summary"), 1)  # 照样记账

    async def test_compacted_words_are_still_reviewed(self):
        cards, memory = stores()
        engine, llm, transport, clock = make_engine(
            chat([ACTIONS(REPLY(1, "嗯"))], review=noting_the_first_words()), cards=cards, memory=memory
        )
        llm.prompt_tokens = 10
        await long_chat(engine, clock)
        engine.ledger.add(GUILD, 1.5, clock())  # 超了每日预算，还没到 2 倍
        await overflow(engine, llm)
        self.assertEqual(len(summaries(llm)), 1)
        self.assertEqual([m.text for m in memory.entries(GUILD)], ["阿明说了第0句话"])  # 压掉的原话照样整理了
        self.assertIn(f"#1 阿明：@小D {FIRST}", user_text(reviews(llm)[0]))
        self.assertFalse(engine.states[CHANNEL].reviewing)

    async def test_nothing_is_compacted_past_the_hard_stop(self):
        engine, llm, transport, clock = make_engine(chat([ACTIONS(REPLY(1, "嗯"))]), defaults={"daily_budget_usd": 1.0})
        llm.prompt_tokens = 10
        await long_chat(engine, clock)
        engine.ledger.add(GUILD, 2.5, clock())  # 超过 2 倍
        st = engine.states[CHANNEL]
        conv = st.conversation
        before = len(conv.turns)
        await engine._compact(st, conv, engine.transport.channel_info(CHANNEL), force=True)
        self.assertEqual(summaries(llm), [])  # 没问模型
        self.assertEqual(len(conv.turns), before)
        clock.advance(86400)  # 对照：第二天预算重新算，同样压得了
        await engine._compact(st, conv, engine.transport.channel_info(CHANNEL), force=True)
        self.assertEqual(len(summaries(llm)), 1)
        self.assertLess(len(conv.turns), before)


class CompactedWordsWaitForBudget(unittest.IsolatedAsyncioTestCase):
    async def test_summary_settlement_reaches_the_hard_stop(self):
        cards, memory = stores()
        normal = chat([ACTIONS(REPLY(1, "嗯"))], review=noting_the_first_words())

        def responder(call):
            if not call["json_mode"]:
                return Completion("摘要", None, Usage(output=call["max_tokens"]))
            return normal(call)

        engine, llm, _, clock = make_engine(
            responder, cards=cards, memory=memory, engine_cfg={"max_output_tokens": 60, "max_thinking_tokens": 60}
        )
        llm.prompt_tokens = 10
        await long_chat(engine, clock)
        # 只按输出计费。还剩 0.0015 美元，点名花 0.00003；摘要预估 0.001，结算 0.002。
        engine.pricing = Pricing(cache_hit=0, cache_miss=0, output=1, offpeak_factor=1)
        engine.ledger.add(GUILD, 2 - 0.0015 - engine.ledger.guild_spent(GUILD, clock()), clock())
        await overflow(engine, llm)
        self.assertEqual(len(summaries(llm)), 1)
        self.assertIn(FIRST, user_text(summaries(llm)[0]))
        self.assertGreater(engine.ledger.guild_spent(GUILD, clock()), 2)
        self.assertEqual(engine.states[CHANNEL].conversation.summary, "摘要")
        self.assertEqual(reviews(llm), [])

        for seconds in (86400, engine.ec.review_idle_seconds + 1):
            clock.advance(seconds)
            await engine.tick()
            await engine.drain()
        self.assertEqual([m.text for m in memory.entries(GUILD)], ["阿明说了第0句话"])
        self.assertEqual(sum(f"#1 阿明：@小D {FIRST}" in user_text(c) for c in reviews(llm)), 1)

    async def test_shared_channel_spends_its_budget_while_summary_is_in_flight(self):
        cards, memory = stores()
        engine, llm, transport, clock = world(
            replies(), cards=cards, memory=memory, engine_cfg={"review_min_rounds": 1000}
        )
        connect(engine)
        await say(engine, clock, 1, "@小D 主服的约定")
        await say(engine, clock, 2, "@小D 别服的约定", channel=HALL, author=21, name="小红")
        for i in range(4):
            await say(engine, clock, 3 + i, f"@小D 新的一轮{i}", channel=HALL, author=21, name="小红")

        async def spend_during_summary(call):
            if not call["json_mode"]:
                engine.ledger.add(GUILD, 2.1, clock())

        llm.hook = spend_during_summary
        st = engine.states[HALL]
        await engine._compact(st, engine._conversation(st), transport.channel_info(HALL), force=True)
        await engine.drain()
        self.assertEqual(len(summaries(llm)), 1)
        for phrase in ("主服的约定", "别服的约定"):
            self.assertIn(phrase, user_text(summaries(llm)[0]))
        self.assertEqual([c["user_id"] for c in reviews(llm)], [f"guild-{OTHER}"])
        self.assertIn("别服的约定", user_text(reviews(llm)[0]))
        self.assertNotIn("主服的约定", user_text(reviews(llm)[0]))

        clock.advance(engine.ec.review_idle_seconds + 1)
        await engine.tick()
        await engine.drain()
        self.assertEqual(len(reviews(llm)), 1)
        for seconds in (86400, engine.ec.review_idle_seconds + 1):
            clock.advance(seconds)
            await engine.tick()
            await engine.drain()
        self.assertEqual([c["user_id"] for c in reviews(llm)], [f"guild-{OTHER}", f"guild-{GUILD}"])
        self.assertIn("主服的约定", user_text(reviews(llm)[1]))
        self.assertNotIn("别服的约定", user_text(reviews(llm)[1]))

    async def test_already_over_when_the_review_starts(self):
        """挑的时候还没超，开始整理之前超过了 2 倍（别的频道刚花掉）：留着，第二天预算重新算了再整理。"""
        cards, memory = stores()
        engine, llm, transport, clock = make_engine(
            chat([ACTIONS(REPLY(1, "嗯"))], review=noting_the_first_words()), cards=cards, memory=memory
        )
        llm.prompt_tokens = 10
        await long_chat(engine, clock)
        real = engine._start_jobs

        def spent_meanwhile(target, jobs=()):
            engine._start_jobs = real
            engine.ledger.add(GUILD, 5.0, clock())  # 挑完了、还没开始整理：今天的预算（连 2 倍）都花完了
            return real(target, jobs)

        engine._start_jobs = spent_meanwhile
        await overflow(engine, llm)
        st = engine.states[CHANNEL]
        self.assertEqual(len(summaries(llm)), 1)  # 压缩了
        self.assertEqual(reviews(llm), [])  # 额度不够：没问模型
        self.assertEqual(memory.entries(GUILD), [])
        self.assertEqual(len(st.review_jobs), 1)  # 留着，没放弃
        clock.advance(engine.ec.review_idle_seconds + 1)
        await engine.tick()
        await engine.drain()
        self.assertEqual((reviews(llm), len(st.review_jobs)), ([], 1))  # 还是今天：照样等着，也不问模型
        clock.advance(86400)  # 第二天
        await engine.tick()
        await engine.drain()
        self.assertEqual([m.text for m in memory.entries(GUILD)], ["阿明说了第0句话"])
        self.assertTrue(any(f"#1 阿明：@小D {FIRST}" in user_text(c) for c in reviews(llm)))
        self.assertEqual(st.review_jobs, [])


if __name__ == "__main__":
    unittest.main()
