"""文本小工具。"""

from __future__ import annotations


def clean_text(text: str) -> str:
    """去掉不成对的代理字符（\\ud800 之类）。它们存数据库、发请求时都会出错。"""
    try:
        text.encode("utf-8")
        return text
    except UnicodeEncodeError:
        return text.encode("utf-8", "replace").decode("utf-8")


def one_line(text: str, limit: int = 32) -> str:
    text = " ".join(text.split())
    return text if len(text) <= limit else text[: limit - 1] + "…"
