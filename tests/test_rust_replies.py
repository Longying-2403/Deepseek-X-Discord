"""命令的回复：Python 版说的，Rust 版也要说。

逐个函数拿出 Python 源码里给人看的文字，按标点切成短句，到 Rust 源码里找。Python 改了说法、Rust 没跟上就会报错。
只查有数字、有提醒的那些；故意不一样的写在 DIFFERENT 里。
"""

import ast
import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
FUNCTIONS = {
    "memory_list_text", "meme_list_text", "guild_reminders_text", "area_list_text", "interests_text",
    "share_text", "setting_notes", "bubble_text", "status_text", "announce_line", "reach_text", "news_text",
    "groups_text", "link_preview_text", "linked_text", "unlink_preview_text", "unlinked_text",
    "syncs_text", "sync_link_preview", "sync_unlink_preview", "switch_note", "set_area",
}
DIFFERENT = {
    "删除时也在那里选", "输入几个字能筛选",  # 截短了才说的，Rust 版分页列全文
    "见 README 的“十一”",
}
CJK = re.compile("[\u4e00-\u9fff]")


def plain(text):
    """去掉标点、空白和 Markdown，只比字。"""
    return re.sub(r"[^0-9A-Za-z\u4e00-\u9fff]", "", text)


def said(function):
    """函数里给人看的短句（注释、文档字符串不算）。"""
    docs = {
        id(node.body[0].value)
        for node in ast.walk(function)
        if isinstance(node, (ast.FunctionDef, ast.AsyncFunctionDef)) and ast.get_docstring(node) is not None
    }
    for node in ast.walk(function):
        if isinstance(node, ast.Constant) and isinstance(node.value, str) and id(node) not in docs:
            for piece in re.split("[\n，。；：！？（）()、「」…]", node.value):
                if len(CJK.findall(piece)) >= 5:
                    yield piece.strip()


class RustReplies(unittest.TestCase):
    def test_every_hint_in_the_python_replies_is_in_the_rust_source(self):
        source = "".join(p.read_text(encoding="utf-8") for p in sorted((ROOT / "rust/src").rglob("*.rs")))
        source = plain(re.sub(r"\\n", "", source))
        tree = ast.parse((ROOT / "dsbot/commands.py").read_text(encoding="utf-8"))
        found = {n.name: n for n in ast.walk(tree) if isinstance(n, (ast.FunctionDef, ast.AsyncFunctionDef)) and n.name in FUNCTIONS}
        self.assertEqual(set(found), FUNCTIONS)
        allowed = {plain(text) for text in DIFFERENT}
        missing = {
            name: gone
            for name, function in found.items()
            if (gone := [s for s in said(function) if plain(s) not in source and plain(s) not in allowed])
        }
        self.assertEqual(missing, {})


if __name__ == "__main__":
    unittest.main()
