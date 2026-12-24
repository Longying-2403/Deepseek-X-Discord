"""把 Python 文本工具和人设卡照念判断的结果交给 Rust 离线测试。"""

import argparse
import json
import random
import sys
import unittest
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot import textutil as tu
from dsbot.hanzi import T2S

LOOKUP = {
    "DogE": "<:DogE:12345>",
    "doge": "<a:doge:23456>",
    "fish_1": "<:fish_1:34567>",
    "f" * 32: "<:long:45678>",
}
CARD = "我在戏里是一只叫奶糖的猫娘，说话会带喵。"
WORDS = "".join(chr(0x4E00 + 3 * i) for i in range(60))


def texts():
    yield ""
    yield "\x1c 你好　世界🐟\t甲\n乙\x1f"
    yield "ＡＢＣ Straße Σς ﬁ abc_12 かな 한글 你妳牠祂臺灣 𠮷"
    yield "Ａ:A: :f: :" + "f" * 32 + ": :" + "f" * 33 + ":"
    yield "哈 <:pepe:12345> <a:跳舞:12345678> <:太短:1234> <:e\u0301:99999>"
    yield "笑死:doge:666 :DOGE: :fish_1: :none: <:DogE:12345> <a:doge:23456>"
    yield "`:doge:` :doge: ```py\n:doge:\n```:doge:"
    yield "<:abc:doge: <a:abc:doge: :unknown:doge: :DogE::DOGE:"
    yield "e\u0301" * 36 + "👩\u200d💻"
    # 一次覆盖整份字表，防止其中一行丢失时静默放过照念。
    yield "".join(map(chr, T2S))
    rng = random.Random(2026)
    pool = ["中", "𠮷", "ß", "㍑", "🐟", "\x1f", "\t", " ", "``", "\n", ":DogE:", "<", ":DOGE:", ":doge:"]
    for _ in range(32):
        yield "".join(rng.choices(pool, k=24))


def text_cases():
    for i, text in enumerate(texts()):
        limit = (32, 0, 1, 12)[i % 4]
        cps = (4.0, 0.0, 12.0)[i % 3]
        jitter = random.Random(i)
        yield dict(
            text=text, limit=limit, cps=cps, factor=random.Random(i).uniform(0.8, 1.2),
            delay=tu.typing_delay(text, cps, 0.5, 30.0, jitter),
            clean=tu.clean_custom_emoji(text), rendered=tu.render_custom_emoji(text, LOOKUP),
            line=tu.one_line(text, limit), truncated=tu.truncate(text, limit), tokens=tu.quote_tokens(text),
        )


def card_inputs():
    yield CARD, [CARD], [CARD]
    yield "她在戲裡是一隻叫奶糖的貓娘，說話會帶喵。", [CARD], []
    yield " ".join(CARD), [CARD, CARD.replace("奶糖", "布丁")], []
    yield WORDS + CARD, [CARD, WORDS, CARD], []
    yield WORDS, [WORDS], [WORDS[:20]]
    for size in (7, 8, 9, 10, 12, 15, 16, 24, 32, 60):
        for n in (size - 1, size):
            yield WORDS[:n], [WORDS[:size]], []
            yield WORDS[:n], [WORDS], []
    for end in (28, 29):
        yield "嗯".join((WORDS[:15], WORDS[20:end], WORDS[30:38])), [WORDS], []
    yield "嗯".join([WORDS[:15]] * 4), [WORDS], []
    yield "", [], []


def card_cases():
    for text, cards, public in card_inputs():
        said = tu.Said(lambda: public)
        yield dict(
            text=text, cards=cards, public=public,
            matches=tu.quoted_cards(text, cards, said=said),
            touches=tu.touches_card(text, cards, said=said),
        )


class TextExamples(unittest.TestCase):
    def test_boundaries(self):
        self.assertEqual(tu.one_line("甲 \x1f 乙丙", 3), "甲 …")
        self.assertEqual(tu.render_custom_emoji(":DOGE: :doge:", LOOKUP), "<:DogE:12345> <a:doge:23456>")
        self.assertTrue(tu.quotes_card("她在戲裡是一隻叫奶糖的貓娘，說話會帶喵。", [CARD]))
        self.assertFalse(tu.quotes_card(CARD, [CARD], said=[CARD]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        data = dict(lookup=list(LOOKUP.items()), texts=list(text_cases()), cards=list(card_cases()))
        args.export.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
