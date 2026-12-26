"""几个测试共用的小东西。"""

from __future__ import annotations

import re
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(ROOT))

GUILD = 1
CHANNEL = 100


class FakeClock:
    def __init__(self, t: float = 1_791_374_400.0):  # 2026-10-07 周三 12:00 UTC
        self.t = t

    def __call__(self) -> float:
        return self.t

    def advance(self, seconds: float) -> None:
        self.t += seconds


def system_rules() -> str:
    """给模型看的规则（在 Rust 源码里）：里面举的点歌例子，要和真的回复一模一样。"""
    source = (ROOT / "rust/src/prompts/templates.rs").read_text(encoding="utf-8")
    found = re.search(r'pub const SYSTEM_RULES: &str = r(#+)"(.*?)"\1;', source, re.S)
    assert found is not None
    return found[2]
