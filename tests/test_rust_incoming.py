"""虚构 Discord 消息，离线核对 Python 与 Rust 对正文、引用、点名和附件的处理。"""

import argparse
import json
import sys
import unittest
from dataclasses import asdict
from pathlib import Path
from types import SimpleNamespace as NS

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot.convert import convert_message, parse_aliases

ALIASES = " DS，小D,, x_1 , A+B "
PAGE = "https://example.org/article"
CDN = "https://media.discordapp.net/"


async def no_download(*args):
    raise AssertionError("消息转换时不应开始下载")


def ns(obj):
    return json.loads(json.dumps(obj), object_hook=lambda d: NS(**d))


def reference(raw):
    data = ns(raw)
    msg = NS(
        id=501,
        channel=NS(id=100),
        guild=NS(id=1),
        author=NS(id=11, display_name="阿明", bot=False),
        clean_content=data.content,
        mentions=[],
        role_mentions=[],
        reference=None,
        attachments=getattr(data, "attachments", []),
        stickers=[],
        embeds=getattr(data, "embeds", []),
    )
    for att in msg.attachments:
        att.read = no_download
    for st in getattr(data, "sticker_items", []):
        msg.stickers.append(NS(name=st.name, format=NS(value=st.format_type), url=CDN + "sticker"))
    if hasattr(data, "message_reference"):
        ref = data.message_reference
        msg.reference = NS(type=NS(value=ref.type), channel_id=int(ref.channel_id),
                           message_id=int(ref.message_id), resolved=None)
        msg.message_snapshots = [s.message for s in getattr(data, "message_snapshots", [])]
    result = asdict(convert_message(
        msg, me_id=999, aliases=parse_aliases(ALIASES), is_ours=lambda mid: mid == 400,
        fetch_url=no_download, dm_guild=None if "guild_id" in raw else 1,
    ))
    for field in ("images", "files"):
        for file in result[field]:
            file["fetch"] = file["fetch"] is not None
    return result


def messages():
    base = dict(id="501", channel_id="100", guild_id="1", type=0, author=dict(id="11", username="阿明"))
    for content in ("你好", "DS!", "the kids need sleep", "words", "dsl", "小d你说呢", "问问ds", "@DS",
                    "文x_1字", "x_1_", "x_10", "a+b!", "ba+b", "a+b_", "<:cat:12345678>", PAGE):
        yield dict(base, content=content)
    direct = dict(base, content="私信")
    del direct["guild_id"]
    yield direct
    for channel, mid in [(100, 400), (101, 400), (100, 401)]:
        yield dict(base, type=19, content="引用", message_reference=dict(type=0, message_id=str(mid), channel_id=str(channel)))
    yield dict(base, content="", message_reference=dict(type=1, message_id="400", channel_id="100"),
               message_snapshots=[dict(message=dict(content="DS " + PAGE))])
    yield dict(base, content="附件", attachments=[
        dict(filename=f, size=n, url=CDN + f, content_type=t)
        for f, n, t in [("cat.PNG", 11, None), ("foo", 15, "Image/Jpeg; charset=binary"),
                        ("file.txt", 200, "text/plain"), ("old.bmp", 42, "image/bmp")]],
        sticker_items=[dict(id=str(i), name=f"贴图{i}", format_type=i) for i in range(1, 5)])
    for kind in ["image", "gifv", "rich", "video"]:
        yield dict(base, content="看 " + PAGE, embeds=[
            dict(type=kind, url=PAGE, provider=dict(name="示例网站"), title="文章   标题", description="内容\n预览",
                 thumbnail=dict(url="https://example.org/photo.png", proxy_url=CDN + "p.png"))])
    yield dict(base, content="网页", embeds=[
        dict(type="rich", url=f"{PAGE}/{i}", author=dict(name="作者"), footer=dict(text="示例"), description="说明" * 200,
             image=dict(url=CDN + f"p{i}.png")) for i in [1, 1, 2, 3]])
    yield dict(base, content="https://x.com/a/status/12345", embeds=[
        dict(type="rich", url="https://twitter.com/a/status/12345?s=20", title="标题", thumbnail=dict(url=CDN + "photo.jpg"))])


def examples():
    return {"aliases": ALIASES, "expected": parse_aliases(ALIASES),
            "cases": [[m, reference(m)] for m in messages()]}


class Incoming(unittest.TestCase):
    def test_forward_alias_and_preview_count(self):
        rows = examples()["cases"]
        forward = next(result for m, result in rows if m.get("message_snapshots"))
        self.assertFalse(forward["mentions_bot"] or forward["reply_to_bot"])
        self.assertEqual(len(rows[-2][1]["images"]), 2)
        self.assertTrue(rows[-1][1]["links"][0]["preview_image"])


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(examples(), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
