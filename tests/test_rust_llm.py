"""以虚构的模型请求、响应和两轮对话核对 Rust，完全离线。"""

import argparse
import itertools
import json
import sys
import tempfile
import unittest
from dataclasses import asdict
from datetime import timezone
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot import llm, render
from dsbot.actions import parse_response
from dsbot.config import load_config
from dsbot.models import IncomingMessage
from dsbot.prompts import build_system_prompt
from dsbot.settings import Settings

CONFIG = """
[deepseek]
model = "test-chat"
[bot]
timezone = "UTC"
[engine]
max_output_tokens = 1501
max_thinking_tokens = 4200
[defaults]
persona = "默认人设"
mention_thinking = "off"
"""
ASSISTANT = ' { "actions": [{"type": "reply", "messages": ["收到"]}] } \n'
PREFERENCE = "只在私信使用 <测试偏好>"


def dialogue(private):
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "config.toml"
        path.write_text(CONFIG, encoding="utf-8")
        cfg = load_config(path)
    store = SimpleNamespace(load_overrides=lambda: [], set_override=lambda *args: None)
    settings = Settings(cfg.defaults, store)
    settings.set("guild", 42, "persona", "服务器人设")
    settings.set("channel", 7, "persona", "频道人设")
    settings.set("channel", 7, "mention_thinking", "high")
    view = settings.view(42, None if private else 7)
    system = build_system_prompt(
        guild="茶会", channel="闲聊", name="小D", persona=view.persona, summary=None,
        dm_with="甲" if private else None, dm_prompt=render.neutralize_record(PREFERENCE),
    )
    thinking = view.mention_thinking
    limit = cfg.engine.max_output_tokens if thinking == "off" else cfg.engine.max_thinking_tokens
    history = []
    requests = []
    for sid, text in enumerate(["早上好", "刚才说了什么？"], 1):
        message = IncomingMessage(sid, 7, 42, 11, "甲", text, mentions_bot=True, private=private)
        # Windows 下 -S 不加载 tzdata。这个场景固定使用 UTC，其他时区在 round 组测试。
        with patch.object(render, "ZoneInfo", lambda _: timezone.utc):
            content = render.render_round(
                [(sid, message)], sid_by_msg={}, kind="mention", targets=[sid],
                now=1700000000 + sid * 3600, tz=cfg.bot.timezone, max_chars=cfg.engine.max_chars_per_message,
            )
        messages = [{"role": "system", "content": system}, *history, {"role": "user", "content": content}]
        requests.append(llm.build_payload(
            cfg.deepseek.model, messages, thinking=thinking, json_mode=True,
            max_tokens=limit, user_id="guild-42",
        ))
        if sid == 1:
            _, stored = parse_response(ASSISTANT)
            history.extend([messages[-1], {"role": "assistant", "content": stored}])
    return requests


def cases():
    messages = [
        {"role": "system", "content": "角色"},
        {"role": "user", "content": "第一轮"},
        {"role": "assistant", "content": ASSISTANT},
        {"role": "user", "content": [
            {"type": "text", "text": "图片🐟"},
            {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}},
        ]},
    ]
    requests = []
    for thinking, json_mode, (limit, user), size in itertools.product(
        ("off", "low", "high"), (True, False), ((None, ""), (0, None), (123, "guild-5")), (0, 2, 4),
    ):
        options = dict(thinking=thinking, json_mode=json_mode, max_tokens=limit, user_id=user)
        payload = llm.build_payload("test", messages[:size], **options)
        requests.append([options, payload, asdict(llm.estimate_usage(messages[:size], limit))])

    choice = {"message": {"content": "一段回答", "reasoning_content": "推理"}, "finish_reason": "stop"}
    responses = []
    for data in [
        {"choices": [choice], "usage": {
            "prompt_tokens": 18, "prompt_cache_hit_tokens": 7, "prompt_cache_miss_tokens": 2,
            "prompt_tokens_details": {"cached_tokens": 11}, "completion_tokens": 17,
            "completion_tokens_details": {"reasoning_tokens": 8},
        }},
        {"choices": [choice], "usage": {"prompt_tokens": "9", "prompt_tokens_details": {"cached_tokens": 3}}},
        {"choices": [choice], "usage": {"prompt_tokens": 2, "prompt_cache_hit_tokens": 7}},
        {"choices": [{"message": {"content": None}, "finish_reason": "length"}]},
        {"choices": [{}], "usage": {}},
        {"choices": [choice], "usage": None},
        {"choices": [choice], "usage": {"completion_tokens": 12}},
        {"choices": [choice], "usage": {"prompt_tokens": "", "completion_tokens": ""}},
        {"choices": [choice], "usage": {"prompt_tokens": "0", "completion_tokens": "0"}},
        {"choices": [choice], "usage": {"prompt_tokens": 10000, "total_tokens": 10030}},
        {"choices": [choice], "usage": {"completion_tokens": 25, "total_tokens": 140}},
        {"choices": [choice], "usage": {"prompt_tokens_details": {"cached_tokens": 8000}, "prompt_cache_miss_tokens": 2000, "completion_tokens": 30}},
        {"choices": [choice], "usage": {"prompt_cache_miss_tokens": 2000}},
        {"choices": [choice], "usage": {"total_tokens": 20}},
        {"choices": [choice], "usage": {"prompt_tokens": 0, "completion_tokens": 0}},
        {"choices": [choice], "usage": {"prompt_cache_hit_tokens": 12, "prompt_cache_miss_tokens": 8, "completion_tokens": 5}},
        {"choices": []},
        {"usage": {"prompt_tokens": 123}},
        {"choices": [choice], "usage": {"prompt_tokens": "?"}},
        {"choices": [choice], "usage": {"completion_tokens_details": "?"}},
        {"choices": [{"message": {"content": ["错误类型"]}}]},
    ]:
        try:
            completion = asdict(llm.parse_completion(data))
        except llm.LLMError:
            completion = None
        responses.append([data, completion, asdict(llm._billed_usage(data, messages, 123))])
    return dict(requests=requests, messages=messages, responses=responses, config=CONFIG,
                assistant=ASSISTANT, preference=PREFERENCE, dialogues=[dialogue(False), dialogue(True)])


class RequestReference(unittest.TestCase):
    def test_history_and_private_preferences(self):
        for private in (False, True):
            first, second = dialogue(private)
            self.assertEqual(first["messages"], second["messages"][:2])
            self.assertEqual(second["messages"][2]["content"], ASSISTANT)
            system = first["messages"][0]["content"]
            self.assertEqual("测试偏好" in system, private)
            self.assertIn("服务器人设" if private else "频道人设", system)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(cases(), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
