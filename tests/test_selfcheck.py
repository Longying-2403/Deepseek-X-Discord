"""离线自检的必检项失败时，部署脚本能从退出码辨认出来。"""

import io
import os
import sys
import unittest
from contextlib import redirect_stdout
from importlib.util import find_spec
from unittest.mock import patch

from dsbot.__main__ import main
from dsbot.models import FileText


@unittest.skipUnless(find_spec("discord"), "没装 discord.py")
class SelfCheck(unittest.TestCase):
    def run_check(self, **env):
        settings = dict(DISCORD_TOKEN="test", DEEPSEEK_API_KEY="test", OWNER_ID="1", CONTROL_GUILD_ID="1",
                        TAVILY_API_KEY="", DESKTOP_TOKEN="", DISCORD_PROXY="")
        output = io.StringIO()
        with (patch.dict(os.environ, settings | env), patch.object(sys, "argv", ["dsbot", "--check"]),
              patch("dsbot.__main__._load_dotenv"), redirect_stdout(output)):
            status = main()
        return status, output.getvalue()

    def test_optional_settings_allow_success(self):
        with patch("dsbot.__main__.check_files", return_value=True):
            status, out = self.run_check()
        self.assertIn("没填 TAVILY_API_KEY", out)
        self.assertEqual(status, 0)

    def test_missing_required_setting_still_checks_commands(self):
        with patch("dsbot.__main__.check_files", return_value=True):
            status, out = self.run_check(DISCORD_TOKEN="")
        self.assertIn("缺少环境变量", out)
        self.assertIn("✓ /dsadmin", out)
        self.assertNotEqual(status, 0)

    def test_word_parser_failure(self):
        with patch("dsbot.files.read_file", return_value=FileText(error="解析失败")):
            status, out = self.run_check()
        self.assertIn("✗ 文件解析子进程出问题", out)
        self.assertNotEqual(status, 0)

    def test_child_library_probe_failure(self):
        with (patch("dsbot.files.read_file", return_value=FileText(text="自检")),
              patch("dsbot.files._probe", return_value="other")):
            status, out = self.run_check()
        self.assertIn("✗ 文件解析子进程导入不了", out)
        self.assertNotEqual(status, 0)

    def test_missing_pdf_library(self):
        with (patch.dict(sys.modules, {"pypdf": None}), patch("dsbot.files.read_file", return_value=FileText(text="自检")),
              patch("dsbot.files._probe", return_value="ok")):
            status, out = self.run_check()
        self.assertIn("✗ 没装 pypdf", out)
        self.assertNotEqual(status, 0)
