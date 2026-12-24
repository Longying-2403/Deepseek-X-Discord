"""用虚构数据生成当前 Python 参考结果，在同一轮 Cargo 测试中逐项核对。"""

import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]


def main():
    env = {**os.environ, "PYTHONUTF8": "1"}
    with tempfile.TemporaryDirectory(prefix="dsbot-compare-") as folder:
        for group in (
            "split", "models", "text", "rates", "actions",
            "config", "prompts", "round", "history", "llm",
            "engine", "reminders", "engine_memory", "compact", "web", "incoming",
        ):
            path = Path(folder) / f"{group}.json"
            subprocess.run(
                [sys.executable, "-S", f"tests/test_rust_{group}.py", "--export", str(path)],
                cwd=ROOT, env=env, check=True,
            )
            env[f"DSBOT_{group.upper()}_CASES"] = str(path)
        databases = Path(folder) / "databases"
        bridge = [sys.executable, "-S", "tests/test_rust_store.py"]
        subprocess.run([*bridge, "--export", str(databases)], cwd=ROOT, env=env, check=True)
        env["DSBOT_STORE_CASES"] = str(databases)
        subprocess.run(
            ["cargo", "test", "--locked", "--manifest-path", "rust/Cargo.toml", "--", "--nocapture"],
            cwd=ROOT, env=env, check=True,
        )
        subprocess.run([*bridge, "--verify", str(databases)], cwd=ROOT, env=env, check=True)


if __name__ == "__main__":
    main()
