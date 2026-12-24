"""从 Python 参考实现导出虚构的帖子、网页、搜索结果和备用服务响应，全程无网络。"""

import argparse
import asyncio
import json
import logging
import sys
import unittest
from dataclasses import asdict
from datetime import timezone
from pathlib import Path
from unittest.mock import patch

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot import dstools, links, search, tavily

PAGE = "https://www.example.com/chapter"
POST = "https://x.com/someone/status/12345"
STATUS = {
    "author": {"name": "松鼠 ", "screen_name": "forest"},
    "created_timestamp": 1791374400,
    "text": " 新的树屋要开张了\n来喝茶吧  ",
    "article": {"title": "树屋", "content": {"blocks": [{"text": "楼上\n楼下"}, {"text": "露台"}]}},
    "replying_to": {"screen_name": "neighbor"},
    "media": {
        "photos": [
            {"url": "https://pbs.twimg.com/media/a.jpg", "altText": "  红茶 "},
            {"url": "https://others.example.com/media/b.jpg", "altText": " 果汁\n与饼干"},
        ],
        "videos": [{"duration": 126.5}, {"type": "gif"}],
    },
    "card": {"title": "地点", "description": "地图", "domain": "example.com"},
    "poll": {"choices": [{"label": "红茶", "percentage": 75}, {"label": "咖啡", "percentage": 25}], "total_votes": 4},
    "quote": {"author": {"screen_name": "oak", "name": "老树"}, "text": " 树屋开张  ", "media": {"videos": [{}]}},
    "community_note": {"text": "明天\n才开业"},
    "likes": 12000,
    "views": 123_000_000,
    "replies": 22,
    "reposts": 0,
}

HITS = {
    "results": [
        {"title": "书店   信息", "url": PAGE, "summary": "# 标题\n正文", "site_name": "示例", "date": "2026-10-08T01:00:00+08:00"},
        {"title": "重复", "url": PAGE},
        {"url": "https://example.com/a", "snippet": " 替代摘要", "date": "garbage"},
        {"url": "https://example.com/b", "site_name": "杂志", "summary": "资料" * 200},
        {"url": "https://example.com/\n坏行"},
        None,
    ]
}
BAD_HITS = {"results": [{"url": "bad"}]}
BACKUP = {"answer": "  找到了  ", "results": [{"title": "资料", "url": PAGE, "content": "参考说明"}]}
PAGES = {"results": [{"raw_content": "## 从备用服务读到\n\n有[正文](https://example.com)"}]}


class Http:
    def __init__(self, responses):
        self.responses = iter(responses)
        self.calls = []

    async def api(self, method, url, *, payload=None, headers=None, timeout):
        self.calls.append([method, url, payload, float(timeout)])
        return next(self.responses)


def examples():
    urls = [POST, PAGE, "https://www.x.com/u", "https://b23.tv/d", "https://bilibili.com/zh-hans/video/1234",
            "https://example.com/s.MP4", "https://www.example.com/a.gif?q=1", "https://discord.com/channels/a/b/c",
            "https://example.com/报告.pdf", "http://192.168.1.1/unsafe", "https://nas.local/", "https://example.com:5001",
            "https://example.com/a?q=123", "https://pbs.twimg.com/media/foo.png", "https://tenor.com/abc"]
    for host in sorted(links.X_HOSTS):
        urls.extend(f"https://{host}/{path}" for path in ("u/statuses/1234", "i/web/status/12?s=4", "user/status/1", "u"))
    data = {"urls": [[u, links.openable(u), links.tweet_id(u), links.site_name(u)] for u in urls]}
    messages = [f"看看 <{POST}> 和 [文章]({PAGE})。还有 {POST}", f"{PAGE}。\n||{POST}||", "https://en.wikipedia.org/wiki/Foo_(bar))……。",
                "https://e.org/a](https://e.org/b)？", " ".join(urls)]
    data["found"] = [[s, links.find_urls(s)] for s in messages]
    posts = [STATUS, {}, {"author": "坏数据", "quote": {"type": "tombstone", "message": "已删除"}},
             {"article": {"preview_text": "预览"}, "likes": -1, "reposts": True, "created_at": "前天"},
             {"media": {"photos": [{"url": f"https://pbs.twimg.com/{i}.jpg"} for i in range(5)]}}]
    with patch.object(links, "ZoneInfo", lambda _: timezone.utc):
        data["posts"] = [[post, links.format_tweet(post), links.tweet_photos(post)] for post in posts]
    blob = "QUJD" * 150
    markdown = ["# 标题\n\n![图](abc)\n正文有[链接](https://e.com/b)。\n\n\n\n| --- |\n<div>结尾</div>",
                "短句[维基](https://e.com/one_(two))。", "长" * 1600,
                "图 ![封面](data:image/png;base64," + blob + ")后文",
                "Metadata:," + blob, "文data:," + blob, "data:," + blob, "数据 data:text/plain," + blob,
                "中文https://example.com/?" + "u=x&" * 95 + "后文", "[甲](一)[乙](二)![丙](三)", "### 测试 ####"]
    data["markdown"] = [[s, limit, *links.tidy_markdown(s, limit), links.page_title(links.clean_markdown(s, limit))]
                        for s in markdown for limit in (5, None)]
    with patch.object(search, "ZoneInfo", lambda _: timezone.utc):
        data["search"] = []
        for raw in [HITS, BAD_HITS, {"results": []}]:
            hits, charged = dstools.parse_hits(raw)
            for size in (3, 200, 2000):
                summary, used = search.format_hits(hits, size, "UTC")
                data["search"].append([raw, size, summary, len(used), charged])
    images = {"images": ["https://e.com/1.png", {"url": "https://e.com/2.jpg", "description": " 红茶\n牛奶 "},
                         "https://e.com/img.SVG?q=1", "https://e.com/thumb.jpg\nfake", "https://e.com/1.png"],
              "results": [{"images": [{"url": "https://e.com/3.png"}]}]}
    data["images"] = [[v, tavily.parse_images(v)] for v in (images, {}, [], {"images": [None, "bad"]})]
    return data


async def replies():
    result = []
    with patch.object(links, "ZoneInfo", lambda _: timezone.utc), patch.object(search, "ZoneInfo", lambda _: timezone.utc):
        for url, pay, responses in [
            (POST, True, [(200, {"status": STATUS})]),
            (POST, False, [(200, {"status": dict(STATUS, possibly_sensitive=True)})]),
            (POST, False, [(403, {})]),
            (POST, True, [(200, {"status": {"type": "tombstone", "message": "已删除"}})]),
            (PAGE, True, [(200, {"content": "# 标题\n朴素的内容"})]),
            (PAGE, False, [(200, PAGES)]),
            (PAGE, True, [(200, {"content": "![only](img)"}), (200, PAGES)]),
            (PAGE, True, [(200, {"content": "![only](img)"}), (503, {})]),
            (PAGE, True, [(404, {"error": {"type": "not_found_error"}}), (200, PAGES)]),
            (PAGE, True, [(401, {}), (400, {})]),
            (PAGE, True, [(404, {}), (400, {})]),
            (PAGE, False, [(400, {})]),
            (PAGE, True, [(200, {"content": "图" * 2000, "title": "长篇"})]),
        ]:
            http = Http(responses)
            reader = links.LinkReader(http, tavily.Tavily(http, "fake"), tools=dstools.DeepSeekTools(http, "fake"))
            reply = await reader.read(url, max_chars=100, pay=pay)
            result.append([url, pay, responses, http.calls, asdict(reply)])
        for pay, responses in [
            (True, [(200, HITS)]), (True, [(200, BAD_HITS), (200, BACKUP)]),
            (True, [(401, {}), (200, BACKUP)]), (False, [(200, BACKUP)]),
        ]:
            http = Http(responses)
            web = search.WebSearch(dstools.DeepSeekTools(http, "fake"), tavily.Tavily(http, "fake"))
            reply = await web.search("书店", max_chars=200, pay=pay)
            result.append(["search", pay, responses, http.calls, asdict(reply)])
    return result


class Reference(unittest.TestCase):
    def test_charged_fallback(self):
        with self.assertLogs("dsbot", level=logging.WARNING):
            cases = asyncio.run(replies())
        charged = [r for kind, _, _, _, r in cases if kind == "search" and r["provider"] == "Tavily"]
        self.assertEqual([r["paid"] for r in charged], [1, 0, 0])
        self.assertTrue(any(v[1] for v in examples()["urls"]))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        logging.disable(logging.WARNING)
        data = examples()
        data["flows"] = asyncio.run(replies())
        args.export.write_text(json.dumps(data, ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
