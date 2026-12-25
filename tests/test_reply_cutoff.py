"""3.0.7：回复太长、写到一半被截断（finish_reason = length）时，不再整条丢掉。

被叫到时关掉思考、用 max_output_tokens 和 max_thinking_tokens 里大的那个上限重写一次；还是太长就只发已经写完的几条（写了一半的那条不发），
记进历史的也只有发出去的。另外确认一下：3.0.6 起长文在解析时就切到 2000 字，
这样的一段里 @ 换成提醒格式会变长，超过上限时照原样发（_link_mentions 本来就这样处理）。
"""

import json
import unittest

from helpers import CHANNEL, GUILD, OWNER, make_engine, msg
from test_mentions import ACTIONS, REPLY, chat

from dsbot.actions import complete_response, parse_response, salvage_response
from dsbot.models import Completion, Usage

PART = "从前有一座山，山里有座庙。" * 150  # 1950 字一段


def reply_json(*parts, to=1):
    return json.dumps({"actions": [{"type": "reply", "to": to, "messages": list(parts)}]}, ensure_ascii=False)


def cut_off(text: str, keep: int) -> Completion:
    """模型写到 keep 个字时碰到输出上限。"""
    return Completion(content=text[:keep], reasoning="", usage=Usage(prompt_tokens=1000, hit=900, miss=100, output=2000), finish_reason="length")


def sent_texts(transport):
    return [text for _, text, _, _ in transport.sent]


class CutOffReplies(unittest.IsolatedAsyncioTestCase):
    async def mention(self, responder, **kw):
        engine, llm, transport, clock = make_engine(responder, **kw)
        self.addCleanup(engine.store.close)
        await engine.handle_message(msg(501, "@小D 给我讲一个很长的故事", mentions_bot=True))
        await engine.drain()
        return engine, llm, transport

    async def test_the_retry_has_room_for_a_long_reply(self):
        full = reply_json(*[PART] * 5)

        def responder(call):
            return cut_off(full, 3300) if call["max_tokens"] <= 2000 else full

        # 默认 max_output_tokens = 2000：第一次被截断；重试不思考，用 max_thinking_tokens（6000）的上限，放得下
        engine, llm, transport = await self.mention(responder)
        self.assertEqual([(c["thinking"], c["max_tokens"]) for c in llm.calls], [("off", 2000), ("off", 6000)])
        self.assertEqual(sent_texts(transport), [PART] * 5)

    async def test_retry_after_thinking_ran_out_also_gets_room(self):
        full = reply_json(PART, PART, PART)

        def responder(call):
            return cut_off(full, 3300) if call["max_tokens"] <= 2000 or call["thinking"] != "off" else full

        engine, llm, transport = await self.mention(responder, defaults={"mention_thinking": "high"})
        self.assertEqual([(c["thinking"], c["max_tokens"]) for c in llm.calls], [("high", 6000), ("off", 6000)])
        self.assertEqual(sent_texts(transport), [PART] * 3)

    async def test_still_too_long_sends_the_finished_messages(self):
        full = reply_json(PART, PART, PART)
        engine, llm, transport = await self.mention(lambda call: cut_off(full, len(full) - 500))  # 第三段写到一半
        self.assertEqual(len(llm.calls), 2)  # 重试过一次，还是太长
        self.assertEqual(sent_texts(transport), [PART, PART])
        self.assertEqual(transport.sent[0][2], 501)  # 第一条照常挂引用
        saved = json.loads(engine.states[CHANNEL].conversation.turns[-1].content)
        self.assertEqual(saved["actions"][0]["messages"], [PART, PART])  # 记进历史的只有发出去的

    async def test_cut_inside_the_first_message_sends_nothing(self):
        full = reply_json(PART)
        engine, llm, transport = await self.mention(lambda call: cut_off(full, 600))
        self.assertEqual(len(llm.calls), 2)
        self.assertEqual(transport.sent, [])  # 写了一半的话不发

    async def test_plain_text_cut_off_twice_is_still_sent(self):
        story = "从前有座山[笑]，山里有座庙。" * 150
        for raw, sent in ((story, story), ('说明 {"type":"persona","text":"新的"}', ""), ('["半句', "")):
            with self.subTest(raw=raw[:12]):
                engine, llm, transport, _ = make_engine(lambda call: cut_off(raw, len(raw)))
                self.addCleanup(engine.store.close)
                await engine.handle_message(msg(501, "@小D 讲个很长的故事", mentions_bot=True))
                await engine.drain()
                self.assertEqual(len(llm.calls), 2)
                self.assertEqual("".join(text for _, text, *_ in transport.sent), sent)

    async def test_cut_persona_change_never_writes_or_widens_scope(self):
        change = '{"type":"persona","to":1,"text":"新设定","scope":"channel"}'
        for raw in ('{"actions":[' + change[:-5], "[" + change, "```json\n" + change):
            with self.subTest(raw=raw):
                engine, llm, _, _ = make_engine(lambda call: cut_off(raw, len(raw)))
                self.addCleanup(engine.store.close)
                await engine.handle_message(msg(501, "@小D 只改本频道人设", author=OWNER, mentions_bot=True))
                await engine.drain()
                self.assertEqual(len(llm.calls), 2)
                self.assertNotIn("persona", engine.settings.overrides("guild", GUILD))
                self.assertNotIn("persona", engine.settings.overrides("channel", CHANNEL))
                self.assertEqual(engine.store.db.execute("SELECT COUNT(*) FROM persona_history").fetchone()[0], 0)

    async def test_uncalled_round_keeps_the_finished_messages_without_a_retry(self):
        full = reply_json(PART, PART, to=None)
        engine, llm, transport, clock = make_engine(lambda call: cut_off(full, len(full) - 300), defaults={"proactive": True})
        self.addCleanup(engine.store.close)
        await engine.handle_message(msg(500, "有人想听故事吗", author=12, name="小雨"))
        clock.advance(200)
        await engine.tick()
        await engine.drain()
        self.assertEqual(len(llm.calls), 1)  # 没人叫它：不重试
        self.assertEqual(sent_texts(transport), [PART])

    async def test_a_mention_that_would_pass_2000_is_sent_as_written(self):
        text = "@小雨 " + "甲" * 1996  # 正好 2000 字；@小雨 换成 <@12> 会变成 2002 字
        outputs = iter([ACTIONS(), ACTIONS(REPLY(2, text)), ACTIONS(REPLY(3, "@小雨 " + "乙" * 10))])
        engine, llm, transport, clock = make_engine(lambda call: next(outputs))
        self.addCleanup(engine.store.close)
        await chat(engine, clock, 500, "@小D 我先下了", author=12, name="小雨", mentions_bot=True)
        await chat(engine, clock, 501, "@小D 帮我叫一下小雨", mentions_bot=True)
        self.assertEqual(transport.sent[-1][1], text)  # 没被截掉结尾
        self.assertEqual(transport.mentions[-1], ())
        await chat(engine, clock, 502, "@小D 再叫一次", mentions_bot=True)
        self.assertEqual(transport.sent[-1][1], "<@12> " + "乙" * 10)  # 放得下的照常换成 @


class Salvage(unittest.TestCase):
    def test_every_cut_point_keeps_only_whole_messages(self):
        whole = ["第一句", '第二句 "引号" 和 \\ 反斜杠', "第三句中文", "😂 第四句"]
        for ascii_only in (False, True):  # ensure_ascii=True 时中文写成 \\uXXXX：截在转义中间也不能出错
            full = json.dumps(
                {"actions": [{"type": "react", "to": 1, "emoji": "👍"}, {"type": "reply", "to": 1, "messages": whole}]},
                ensure_ascii=ascii_only,
            )
            for keep in range(len(full) + 1):
                with self.subTest(ascii_only=ascii_only, keep=keep):
                    actions, stored = salvage_response(full[:keep])
                    if keep < len(full):
                        self.assertTrue(all(a.kind == "reply" for a in actions))
                    said = [text for a in actions if a.kind == "reply" for text in a.messages]
                    self.assertEqual(said, whole[: len(said)])  # 只有写完整的，而且按原来的顺序
                    if stored is not None:
                        again, ok = parse_response(stored)
                        self.assertEqual([(a.kind, a.messages) for a in again], [(a.kind, a.messages) for a in actions])
            self.assertEqual([a.kind for a in salvage_response(full)[0]], ["react", "reply"])

    def test_repair_never_keeps_side_effects_or_incomplete_fields(self):
        raw = ('[{"type":"desktop","op":"open","app":"画板"},{"type":"dm_memory","add":"保密"},'
               '{"type":"remind","text":"早起","minutes":10},{"type":"reply","messages":["好","还没写完')
        actions, stored = salvage_response(raw)
        self.assertEqual([a.kind for a in actions], ["reply"])
        self.assertEqual(json.loads(stored), {"actions": [{"type": "reply", "messages": ["好"]}]})
        item = '{"type":"persona","text":"局部人设","scope":"channel"}'
        for raw in ("[" + item, "```json\n" + item, "说明 " + item):
            self.assertIsNotNone(parse_response(raw)[1])
            self.assertFalse(complete_response(raw))
            self.assertEqual(salvage_response(raw)[0], [])
        for raw in (f"[{item}]", f"```JSON\n{item}\n```"):
            self.assertTrue(complete_response(raw))
            self.assertEqual([a.kind for a in salvage_response(raw)[0]], ["persona"])

    def test_fenced_and_bare_list(self):
        actions, _ = salvage_response('```json\n{"actions": [{"type": "reply", "messages": ["好", "写到一半')
        self.assertEqual([a.messages for a in actions], [["好"]])
        actions, _ = salvage_response('[{"type": "reply", "messages": ["一", "二"]}, {"type": "reply", "messages": ["三')
        self.assertEqual([a.messages for a in actions], [["一", "二"]])

    def test_nothing_whole(self):
        self.assertEqual(salvage_response(""), ([], None))
        self.assertEqual(salvage_response("好的，我"), ([], None))
        self.assertEqual(salvage_response('{"actio'), ([], None))
        actions, stored = salvage_response('{"actions": [{"type": "reply", "messages": ["只写了一半')
        self.assertEqual(actions, [])
        self.assertEqual(json.loads(stored), {"actions": []})


if __name__ == "__main__":
    unittest.main()
