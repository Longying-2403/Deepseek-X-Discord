"""为 Rust 提供配置、环境变量和多级设置的离线参考结果。只使用虚构环境。"""

import argparse
import json
import sys
import tempfile
import unittest
from dataclasses import asdict, fields
from pathlib import Path

if __name__ == "__main__":
    sys.path.insert(0, str(Path(__file__).resolve().parents[1]))

from dsbot import config
from dsbot.settings import Settings


def configuration(text):
    with tempfile.TemporaryDirectory() as folder:
        path = Path(folder) / "config.toml"
        path.write_text(text, encoding="utf-8")
        try:
            cfg = config.load_config(path)
        except ValueError as exc:
            return {"toml": text, "error": str(exc)}
    expected = asdict(cfg)
    # TOML 允许把 5.0 写作 5。对照时按声明的浮点类型统一表示。
    for name in ("deepseek", "bot", "engine", "pricing"):
        for field in fields(getattr(cfg, name)):
            if field.type == "float":
                expected[name][field.name] = float(expected[name][field.name])
    return {"toml": text, "config": expected, "note": config.unknown_note(cfg)}


def values():
    for spec in config.SPECS.values():
        if spec.key == "bubble":
            inputs = ["关", "低", "medium", "开", "高", "MID", True, False, 1, "5"]
        elif spec.kind is bool:
            inputs = [True, False, 1, 0, " 是 ", "关闭", "NO", "y", "也许", ""]
        elif spec.kind in (float, int):
            inputs = [spec.min, spec.max, spec.min - 1, spec.max + 1, "nan", "inf", "3.7", "abc", "１_５", "1e-6"]
        else:
            inputs = ["", " 中文🐟 ", "HIGH", "low", True]
        for raw in inputs:
            try:
                value = config.parse_value(spec, raw)
                yield [spec.key, raw, value, config.format_value(spec, value), None]
            except ValueError as exc:
                yield [spec.key, raw, None, None, str(exc)]


def fake_envs():
    base = {"DISCORD_TOKEN": " t ", "DEEPSEEK_API_KEY": " k ", "OWNER_ID": " 42 "}
    for env in (
        {}, {"OWNER_ID": "  "}, base,
        {**base, "OWNER_ID": "abc"},
        {**base, "CONTROL_GUILD_ID": "１１１，222 、 0；111  333", "DESKTOP_TOKEN": " d ",
         "DISCORD_PROXY": " ", "TAVILY_API_KEY": " mock "},
        *({**base, "CONTROL_GUILD_ID": bad} for bad in ("1.5", "111,abc", "-5")),
    ):
        try:
            yield [env, asdict(config.load_secrets(env)), None]
        except SystemExit as exc:
            yield [env, None, str(exc)]


class FakeStore:
    def load_overrides(self):
        return []

    def set_override(self, *args):
        pass

    def delete_override(self, *args):
        pass


def overrides():
    settings = Settings(config.BUILTIN_DEFAULTS, FakeStore())
    scopes = [("global", 0), ("guild", 1), ("category", 2), ("channel", 3), ("channel", 4)]
    context = dict(guild_id=1, channel_id=4, parent_id=3, category_id=2)
    for raw, (scope, sid) in [
        *enumerate(scopes, start=12), *((None, pair) for pair in reversed(scopes))
    ]:
        key = "check_minutes"
        if raw is None:
            settings.unset(scope, sid, key)
        else:
            settings.set(scope, sid, key, raw)
        yield {
            "scope": scope, "id": sid, "raw": raw,
            "value": settings.get(key, **context),
            "source": settings.source(key, **context),
            "origin": settings.origin(key, **context),
            "other_server": settings.get(key, guild_id=9),
            "overrides": settings.overrides(scope, sid),
            "scoped": settings.scoped(scope, key),
        }


def examples():
    configs = [
        "",
        "[bot]\nshared_cards='开'\ntick_seconds=4\n[deepseek]\nmodel='test'\n[engine]\nmax_output_tokens=2222",
        "[defaults]\nproactive='是'\ncheck_minutes='46'\nbubble=true\nmention_thinking='HIGH'",
        "[pricing]\npeak_hours_utc=[['1','2'],[3,5]]\ncache_hit=0.002\nsearch_per_1000=1",
        "[defaults]\nextra=1\n[bot]\nnew_field=2\nalso_new=3\n[deepseek]\nunk=4\n[other]\na=2",
        "[defaults]\nquota_capacity=2\nbubble_hours=2\n[deepseek]\nsearch_base_url='old'\n[engine]\nreact_cost=4",
        "[bot]\nshared_cards='未知'",
        "[defaults]\ncheck_minutes=0",
        "[defaults]\ndaily_budget_usd=nan",
        "[defaults]\nproactive='未知'",
    ]
    return {
        "configs": [configuration(text) for text in configs],
        "values": list(values()), "envs": list(fake_envs()), "steps": list(overrides()),
        "specs": [[s.key, s.label, s.level, s.help] for s in config.SPECS.values()],
        "presets": [[name, v["check_minutes"], v["follow"]] for name, v in config.PRESETS.items()],
        "bubble_levels": list(config.BUBBLE_LEVELS.items()), "reach_levels": list(config.REACH_LEVELS.items()),
        "ranges": [config.check_range(n) for n in (1, 3, 5, 10, 720)],
    }


class ConfigReference(unittest.TestCase):
    def test_scope_order_and_invalid_values(self):
        self.assertEqual([s["source"] for s in overrides()], [
            "全局", "本服务器", "所在类别", "所在频道", "本频道",
            "所在频道", "所在类别", "本服务器", "全局", "默认",
        ])
        self.assertIn("error", configuration("[bot]\nshared_cards='未知'"))
        self.assertEqual({row[0] for row in values()}, set(config.SPECS))


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--export", type=Path)
    args = parser.parse_args()
    if args.export:
        args.export.write_text(json.dumps(examples(), ensure_ascii=False), encoding="utf-8")
    else:
        unittest.main()
