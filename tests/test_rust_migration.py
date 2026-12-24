"""P10 仅在临时目录演练停服备份和回退，原目录不交给 SQLite 打开。"""

import os
import sqlite3
import stat
import subprocess
import sys
import tempfile
import unittest
from contextlib import ExitStack, closing
from fnmatch import fnmatch
from pathlib import Path
from unittest.mock import patch

from tools import rust_migration as migration


def contents(root):
    return {p.relative_to(root): p.read_bytes() if p.is_file() else None for p in root.rglob("*")}


class MigrationTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.source = self.root / "原 库#1"
        self.source.mkdir()
        self.db = self.source / "dsbot.sqlite3"
        with closing(sqlite3.connect(self.db)) as db:
            db.execute("CREATE TABLE t(value TEXT)")
        self.snapshot = self.root / "回退点"
        self.new = self.root / "恢复"
        (self.source / "服务器表情包" / "空目录").mkdir(parents=True)
        (self.source / "服务器表情包" / "示例.png").write_bytes(b"sample")
        # Windows 和群晖会在图片文件夹里放自己的 .db，不是 SQLite，照样复制。
        (self.source / "服务器表情包" / "Thumbs.db").write_bytes(b"thumbnails")

    def command(self, *args, ok=True):
        result = subprocess.run([sys.executable, "-I", "-B", migration.__file__, *args],
                                capture_output=True, timeout=20)
        self.assertEqual(result.returncode, 0 if ok else 1, result.stderr)
        return result

    def test_wal_on_readonly_source_and_exact_restore(self):
        # 保持连接不写入，模拟停服后残留的 WAL、SHM。仅主库有待合并的已提交记录。
        with ExitStack() as stack:
            for name in ("cards.sqlite3", "memory.sqlite3", self.db.name):
                db = stack.enter_context(closing(sqlite3.connect(self.source / name)))
                db.execute("PRAGMA journal_mode=WAL")
                db.execute("CREATE TABLE IF NOT EXISTS t(value TEXT)")
                db.execute("PRAGMA wal_checkpoint(TRUNCATE)")
            db.execute("INSERT INTO t VALUES ('只存在于日志的已提交数据')")
            db.commit()
            original = contents(self.source)
            self.assertEqual(sum(p.name.endswith("-shm") for p in original), 3)
            self.assertEqual(sum(p.name.endswith("-wal") and bool(b) for p, b in original.items()), 1)
            self.assertEqual(sum(p.name.endswith("-wal") and not b for p, b in original.items()), 2)
            self.command("backup", self.source, self.snapshot)
            self.assertEqual(contents(self.source), original)
        before = contents(self.snapshot)
        self.command("verify", self.snapshot)
        self.command("restore", self.snapshot, self.new)
        self.assertEqual(contents(self.snapshot), before)
        self.assertEqual(contents(self.new), contents(self.snapshot / "data"))
        self.assertFalse(any(p.name.endswith(("-shm", "-wal")) for p in before))
        self.assertTrue((self.new / "服务器表情包" / "空目录").is_dir())
        self.assertEqual((self.new / "服务器表情包" / "示例.png").read_bytes(), b"sample")
        if os.name != "nt":
            for folder in (self.snapshot, self.new):
                for path in [folder, *folder.rglob("*")]:
                    self.assertEqual(stat.S_IMODE(path.stat().st_mode), 0o700 if path.is_dir() else 0o600)
        with closing(sqlite3.connect(self.new / self.db.name)) as db:
            self.assertEqual(db.execute("SELECT * FROM t").fetchall(), [("只存在于日志的已提交数据",)])

    @unittest.skipUnless(os.name == "posix", "需要 POSIX 权限")
    def test_shared_directory_permissions_must_be_private_before_copy(self):
        def inherited(path, mode):
            os.chmod(path, 0o755)

        with patch.object(Path, "chmod", inherited), patch.object(migration, "_copy") as copy:
            with self.assertRaises(migration.InvalidSnapshot):
                migration.migrate("backup", self.source, self.snapshot)
            copy.assert_not_called()
        self.assertFalse(self.snapshot.exists())

    def test_reject_existing_or_nested_targets(self):
        original = contents(self.source)
        for target in (self.source, self.root, self.source / "子目录", self.db):
            with self.assertRaises(migration.InvalidSnapshot):
                migration.migrate("backup", self.source, target)
        migration.migrate("backup", self.source, self.snapshot)
        for target in (self.source, self.snapshot / "子目录", self.db):
            with self.assertRaises(migration.InvalidSnapshot):
                migration.migrate("restore", self.snapshot, target)
        self.assertEqual(contents(self.source), original)

    def test_modified_snapshot_cannot_be_restored(self):
        migration.migrate("backup", self.source, self.snapshot)
        (self.snapshot / "data" / "服务器表情包" / "示例.png").write_bytes(b"changed")
        self.command("verify", self.snapshot, ok=False)
        self.command("restore", self.snapshot, self.new, ok=False)
        self.assertFalse(self.new.exists())
        self.assertFalse(list(self.root.glob(".dsbot-*")))

    def test_failure_cleans_stage_and_does_not_disclose_data(self):
        self.db.write_bytes(b"private content")
        result = self.command("backup", self.source, self.snapshot, ok=False)
        for secret in (b"private content", self.db.name.encode()):
            self.assertNotIn(secret, result.stderr + result.stdout)
        self.assertEqual(list(self.root.iterdir()), [self.source])

    def test_refuse_orphan_wal(self):
        (self.source / "missing.sqlite3-wal").touch()
        with self.assertRaises(migration.InvalidSnapshot):
            migration.migrate("backup", self.source, self.snapshot)
        self.assertFalse(self.snapshot.exists())

    def test_changes_during_copy_abort(self):
        def copy(reader, writer):
            writer.write(reader.read())
            (self.source / "new").touch()

        with patch.object(migration.shutil, "copyfileobj", copy):
            with self.assertRaises(migration.InvalidSnapshot):
                migration.migrate("backup", self.source, self.snapshot)
        self.assertFalse(self.snapshot.exists())

    def test_refuse_hard_link(self):
        os.link(self.db, self.root / "external")
        with self.assertRaises(migration.InvalidSnapshot):
            migration.migrate("backup", self.source, self.snapshot)

    @unittest.skipIf(os.name == "nt", "Windows 创建符号链接需要额外权限")
    def test_refuse_links_in_source_snapshot_and_target_parent(self):
        link = self.root / "link"
        link.symlink_to(self.root, target_is_directory=True)
        for src, target in ((link / self.source.name, self.snapshot), (self.source, link / "result")):
            with self.assertRaises(migration.InvalidSnapshot):
                migration.migrate("backup", src, target)
        nested = self.source / "directory"
        nested.symlink_to(self.root, target_is_directory=True)
        with self.assertRaises(migration.InvalidSnapshot):
            migration.migrate("backup", self.source, self.snapshot)
        nested.unlink()
        migration.migrate("backup", self.source, self.snapshot)
        (self.snapshot / "data" / "link").symlink_to(self.db)
        with self.assertRaises(migration.InvalidSnapshot):
            migration.migrate("restore", self.snapshot, self.new)
        self.assertFalse(self.new.exists())


class BuildContextTests(unittest.TestCase):
    def test_both_ignore_files_allow_everything_the_image_copies(self):
        """旧版 Docker（群晖）只认根目录的 .dockerignore，新版只认 Dockerfile 旁边的那份：两份要放行同样的文件。"""
        root = Path(migration.__file__).resolve().parents[1]
        rules = [
            [line for line in (root / name).read_text(encoding="utf-8").splitlines() if line and line[0] != "#"]
            for name in (".dockerignore", "rust/Dockerfile.dockerignore")
        ]
        self.assertEqual(*rules)
        allowed = [line[1:] for line in rules[0] if line[0] == "!"]
        copied = [
            source
            for line in (root / "rust/Dockerfile").read_text(encoding="utf-8").splitlines()
            if line.startswith("COPY ") and "--from=" not in line
            for source in line.split()[1:-1]
        ]
        self.assertIn("requirements.txt", copied)
        for source in copied:
            self.assertTrue(any(fnmatch(source, rule) for rule in allowed), source)
