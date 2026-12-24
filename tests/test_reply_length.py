"""群聊和私信用同一套回复条数限制，保留模型选择的长短和分段。"""

import json
import unittest

from helpers import CHANNEL, make_engine, msg
from test_dm import DM, dm, dm_engine
from test_memory import ACTIONS, REPLY


class ReplyLength(unittest.IsolatedAsyncioTestCase):
    async def send_round(self, response, *, private=False):
        factory = dm_engine if private else make_engine
        engine, _, transport, _ = factory(lambda call: response)
        self.addCleanup(engine.store.close)
        if not private:
            transport.stickers = ["撒花"]
        incoming = dm(501, "接着说") if private else msg(501, "@小D 接着说", mentions_bot=True)
        await engine.handle_message(incoming)
        await engine.drain()
        return engine

    async def test_one_to_five_in_order_and_stop_at_five(self):
        for private in (False, True):
            for count in range(1, 7):
                with self.subTest(private=private, count=count):
                    parts = [f"第{i}段" for i in range(1, count + 1)]
                    engine = await self.send_round(ACTIONS(REPLY(1, *parts)), private=private)
                    self.assertEqual([text for _, text, _, _ in engine.transport.sent], parts[:5])

    async def test_multiple_reply_actions_share_the_round_limit(self):
        response = ACTIONS(REPLY(1, "一", "二", "三"), REPLY(1, "四", "五", "六"))
        for private, channel in ((False, CHANNEL), (True, DM)):
            with self.subTest(private=private):
                engine = await self.send_round(response, private=private)
                sent = [text for _, text, _, _ in engine.transport.sent]
                self.assertEqual(sent, ["一", "二", "三", "四", "五"])
                saved = json.loads(engine.states[channel].conversation.turns[-1].content)
                self.assertEqual([text for action in saved["actions"] for text in action["messages"]], sent)

    async def test_sticker_counts_toward_five_but_reaction_does_not(self):
        response = ACTIONS(
            {"type": "react", "to": 1, "emoji": "👍"},
            {"type": "sticker", "to": 1, "name": "撒花"},
            REPLY(1, "一", "二", "三", "四", "五"),
        )
        engine = await self.send_round(response)
        self.assertEqual(engine.transport.reactions, [(CHANNEL, 501, "👍")])
        self.assertEqual(len(engine.transport.stickers_sent), 1)
        self.assertEqual([text for _, text, _, _ in engine.transport.sent], ["一", "二", "三", "四"])

    async def test_long_multiline_message_stays_intact(self):
        text = "甲" * 975 + "\n" + "乙" * 974
        for private in (False, True):
            with self.subTest(private=private):
                engine = await self.send_round(ACTIONS(REPLY(1, text)), private=private)
                self.assertEqual([sent for _, sent, _, _ in engine.transport.sent], [text])

    async def test_long_json_and_plain_text_replies_keep_the_end(self):
        text = "甲" * 1900 + "乙" * 400
        for private in (False, True):
            for plain in (False, True):
                with self.subTest(private=private, plain=plain):
                    engine = await self.send_round(text if plain else ACTIONS(REPLY(1, text)), private=private)
                    parts = [sent for _, sent, _, _ in engine.transport.sent]
                    self.assertTrue(2 <= len(parts) <= 5)
                    self.assertTrue(all(0 < len(part) <= 2000 for part in parts))
                    self.assertEqual("".join(parts), text)

    async def test_split_dm_counts_each_part_and_only_quotes_the_first(self):
        # 首条长文需要两条 Discord 消息，后面只剩三个名额。
        text = "甲" * 2300
        reply = {**REPLY(1, text, "三", "四", "五", "六"), "quote": True}
        engine = await self.send_round(ACTIONS(reply), private=True)
        self.assertEqual([ref for _, _, ref, _ in engine.transport.sent], [501, None, None, None, None])
        self.assertEqual("".join(part for _, part, _, _ in engine.transport.sent[:2]), text)

    async def test_can_still_react_or_stay_silent(self):
        for private, channel in ((False, CHANNEL), (True, DM)):
            with self.subTest(private=private):
                reacted = await self.send_round(ACTIONS({"type": "react", "to": 1, "emoji": "👍"}), private=private)
                self.assertEqual(reacted.transport.sent, [])
                self.assertEqual(reacted.transport.reactions, [(channel, 501, "👍")])
                quiet = await self.send_round(ACTIONS(), private=private)
                self.assertEqual((quiet.transport.sent, quiet.transport.reactions), ([], []))
