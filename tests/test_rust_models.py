"""用 Python 原有数据类生成 Rust 的离线对照输入和预期值。"""

import argparse
import json
import sys
import unittest
from dataclasses import asdict
from itertools import product
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot.models import (
    ChannelInfo, ChannelPlace, DocBlock, FileText, ImageAttachment, IncomingMessage,
    LinkRef, LinkResult, Picture, SearchResult, Usage,
)


def examples():
    documents = [
        None,
        ["无效"],
        {},
        {"kind": "文本", "text": "一行\n🐟", "truncated": True},
        {"error": "下载失败", "transient": True},
        {"kind": "PDF", "detail": "共 3 页", "images": [
            "data:image/png;base64,AA==", 3, "data:text/plain,xx", "https://example.org/",
            "data:image/jpeg;base64,AQ==",
        ]},
        {"kind": 0, "text": 123, "detail": True, "error": None, "transient": [], "truncated": "0"},
        {"kind": "", "images": None, "transient": {"retry": 1}, "truncated": 0.0},
    ]
    mimes = ("image/png", "image/jpeg", "image/gif", "image/webp", "image/bmp", "IMAGE/JPEG", "")
    addressed = []
    for bot, mention, reply in product((False, True), repeat=3):
        msg = IncomingMessage(1, 2, 3, 4, "阿明", "好", is_bot=bot, mentions_bot=mention, reply_to_bot=reply)
        addressed.append((bot, mention, reply, msg.addressed))
    return {
        "files": [(doc, asdict(FileText.from_dict(doc))) for doc in documents],
        "pictures": [(mime, Picture(b"", mime, "").filename) for mime in mimes],
        "addressed": addressed,
        "defaults": {
            "info": asdict(ChannelInfo("", "", "")),
            "place": asdict(ChannelPlace(0, "")),
            "doc": asdict(DocBlock("", "", FileText())),
            "image_kind": ImageAttachment("", None, 0).kind,
            "link": asdict(LinkRef("")),
            "result": asdict(LinkResult("", FileText())),
            "search": asdict(SearchResult("")),
            "usage": asdict(Usage()),
        },
    }


class ModelExamples(unittest.TestCase):
    def test_privacy_and_billing_defaults(self):
        defaults = examples()["defaults"]
        self.assertFalse(defaults["place"]["public"])
        self.assertIsNone(defaults["info"]["dm_user"])
        self.assertEqual(defaults["result"]["paid"], 0)
        self.assertEqual(defaults["search"]["paid"], 0)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(examples(), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
