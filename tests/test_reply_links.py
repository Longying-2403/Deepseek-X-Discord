"""主动读完群聊链接再接话，分段仍计入同一轮的五条上限。"""

import json

from helpers import CHANNEL, GUILD
from test_auto_links import DM, acts, opened, read, setup
from test_dm_memory import all_text
from test_dm_prompt import PREFERENCE
from test_links_images import PAGE, link_msg, user_text
from test_memory import REPLY
from test_proactive import Case


class ReplyAfterLink(Case):
    async def test_unasked_read_then_long_and_short_replies(self):
        long_text = "甲" * 1900 + "乙" * 400
        answer = acts(REPLY(None, long_text, "三", "四", "五", "六"))
        engine, llm, transport, clock, reader = setup([acts(read()), answer])
        self.addCleanup(engine.store.close)
        engine.store.set_dm_home(11, GUILD, DM)
        engine.store.set_dm_prompt(11, GUILD, PREFERENCE)

        await engine.handle_message(link_msg(501, f"这篇讲得不错 {PAGE}", [PAGE], author=11))
        await self.look(engine, clock, 31)

        self.assertEqual([call[0] for call in reader.calls], [PAGE])
        self.assertEqual(opened(engine), 1)
        self.assertEqual(len(llm.calls), 2)
        self.assertIn(f"{PAGE} 的正文", user_text(llm.calls[1]))
        for call in llm.calls:
            self.assertNotIn(PREFERENCE, all_text(call))

        parts = [text for _, text, _, _ in transport.sent]
        self.assertEqual(len(parts), 5)
        self.assertTrue(all(0 < len(part) <= 2000 for part in parts))
        self.assertEqual("".join(parts[:2]), long_text)
        self.assertEqual(parts[2:], ["三", "四", "五"])
        saved = json.loads(engine.states[CHANNEL].conversation.turns[-1].content)
        self.assertEqual(saved["actions"][0]["messages"], parts)
