"""电脑上的桌面小程序：只开关登记过的程序，只打开正常的网址。和 bot 的连接、签名由 rust/tests/desktop.rs 测。"""

import importlib.util
import sys
import tempfile
import unittest
from pathlib import Path
from types import SimpleNamespace as NS
from unittest.mock import Mock

ROOT = Path(__file__).resolve().parents[1]
TOKEN = "t" * 32


def load_agent():
    spec = importlib.util.spec_from_file_location("desktop_agent_under_test", ROOT / "desktop_agent" / "agent.py")
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod  # dataclass 要按模块名找到它
    spec.loader.exec_module(mod)
    return mod


agent = load_agent()


class AgentActions(unittest.TestCase):
    def make(self, returncode=0):
        self.opened, self.ran, self.spawned = [], [], []
        self.browser = Mock(return_value=True)
        apps = {
            "steam": agent.AppEntry("steam", "Steam", open="steam://open/main", process="steam.exe", aliases=["蒸汽"]),
            "tool": agent.AppEntry("tool", "工具", open="C:/tools/tool.exe", args=["--quiet"]),
        }
        return agent.Actions(
            apps,
            runner=lambda cmd, **kw: (self.ran.append(cmd), NS(returncode=returncode, stdout="", stderr="拒绝访问"))[1],
            popen=lambda cmd, **kw: self.spawned.append(cmd),
            opener=self.opened.append,
            browser=self.browser,
        )

    def test_open_and_close(self):
        actions = self.make()
        self.assertEqual(actions.do("open", "蒸汽"), (True, "打开了「Steam」"))
        self.assertEqual(self.opened, ["steam://open/main"])
        self.assertTrue(actions.do("open", "工具")[0])
        self.assertEqual(self.spawned, [["C:/tools/tool.exe", "--quiet"]])  # 不经过命令行解释，参数原样传
        self.assertTrue(actions.do("close", "steam")[0])
        self.assertEqual(self.ran, [["taskkill", "/IM", "steam.exe"]])  # 不加 /F：正常关闭
        self.assertEqual(actions.do("close", "工具"), (False, "「工具」没登记进程名，不能关"))
        self.assertFalse(actions.do("open", "cmd")[0])
        self.assertEqual(actions.do("open", "C:/Windows/System32/cmd.exe"), (False, "白名单里没有「C:/Windows/System32/cmd.exe」"))

    def test_close_results(self):
        self.assertEqual(self.make(128).do("close", "steam"), (True, "「Steam」本来就没开"))
        ok, text = self.make(1).do("close", "steam")
        self.assertFalse(ok)
        self.assertIn("拒绝访问", text)

    def test_urls(self):
        actions = self.make()
        self.assertTrue(actions.do("url", "https://example.com/a b")[0] is False)
        for bad in ("file:///C:/Windows/win.ini", "javascript:alert(1)", "ms-settings:", "http://x\nshutdown"):
            self.assertFalse(actions.do("url", bad)[0], bad)
        self.assertTrue(actions.do("url", "https://example.com/a?b=1")[0])
        self.browser.assert_called_once_with("https://example.com/a?b=1")
        self.browser.return_value = False
        ok, message = actions.do("url", "https://example.com")
        self.assertFalse(ok)
        self.assertIn("未能打开", message)
        self.assertEqual(actions.do("format", "C:"), (False, "不认识的操作"))

    def test_config(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "agent.toml"
            path.write_text((ROOT / "desktop_agent" / "agent.example.toml").read_text(encoding="utf-8").replace("在这里填 DESKTOP_TOKEN", TOKEN), encoding="utf-8")
            cfg = agent.load_config(path)
            self.assertEqual(cfg.servers, ["ws://192.168.31.13:8765/desktop", "ws://10.147.17.58:8765/desktop"])
            self.assertEqual(sorted(cfg.apps), ["notepad", "steam"])
            path.write_text('servers = ["ws://x:1/desktop"]\ntoken = "short"\n', encoding="utf-8")
            with self.assertRaises(SystemExit):
                agent.load_config(path)


if __name__ == "__main__":
    unittest.main()
