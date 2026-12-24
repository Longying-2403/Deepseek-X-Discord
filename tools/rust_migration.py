"""停服后复制整个 data 目录。只在私有副本中恢复 SQLite 日志，原目录可只读挂载。"""

import argparse
import hashlib
import json
import os
import shutil
import sqlite3
import stat
import sys
import tempfile
from contextlib import closing
from pathlib import Path


class InvalidSnapshot(Exception):
    """可直接显示给管理员，不包含文件名或聊天数据。"""


def _inspect(path):
    info = path.lstat()
    if stat.S_ISLNK(info.st_mode) or getattr(info, "st_file_attributes", 0) & stat.FILE_ATTRIBUTE_REPARSE_POINT:
        raise InvalidSnapshot("不允许符号链接或目录联接")
    directory = stat.S_ISDIR(info.st_mode)
    if not directory and (not stat.S_ISREG(info.st_mode) or info.st_nlink != 1):
        raise InvalidSnapshot("不允许硬链接或特殊文件")
    return directory, info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns, info.st_ctime_ns


def _directory(path):
    path = Path(path).absolute()
    for part in (*reversed(path.parents), path):
        if not _inspect(part)[0]:
            raise InvalidSnapshot("需要已有目录")
    return path.resolve(strict=True)


def _tree(root):
    files = {}

    def visit(folder):
        for path in folder.iterdir():
            info = _inspect(path)
            files[path.relative_to(root)] = info
            if info[0]:
                visit(path)

    visit(root)
    return files


def _restrict(path, mode):
    # 部分 NAS 共享目录的继承权限会覆盖 mkdir 和 umask，写入数据前再核对。
    if os.name == "posix":
        path.chmod(mode)
        if stat.S_IMODE(path.lstat().st_mode) != mode:
            raise InvalidSnapshot("无法设置私有权限，请改用支持权限控制的目录")


def _copy(source, target):
    before = _tree(source)
    for rel, info in before.items():
        src, dst = source / rel, target / rel
        if info[0]:
            dst.mkdir(mode=0o700)
            _restrict(dst, 0o700)
            continue
        if _inspect(src) != info:
            raise InvalidSnapshot("数据发生变化，请先停止所有写入")
        with src.open("rb") as reader, dst.open("xb") as writer:
            _restrict(dst, 0o600)
            shutil.copyfileobj(reader, writer)
    if _tree(source) != before:
        raise InvalidSnapshot("数据发生变化，请先停止所有写入")


def _databases(root):
    databases = []
    for rel, info in _tree(root).items():
        if info[0]:
            continue
        path = root / rel
        with path.open("rb") as f:
            if f.read(16) == b"SQLite format 3\x00":
                databases.append(path)
            elif path.suffix.lower() in (".sqlite3", ".sqlite", ".db"):
                raise InvalidSnapshot("数据库文件头无效")
    if not databases:
        raise InvalidSnapshot("目录中没有 SQLite 数据库")
    return databases


def _check_databases(root, *, recover=False):
    databases = _databases(root)
    for path in databases:
        # 原目录可能有尚未写回主库的 WAL。只让 SQLite 在新的可写副本中处理它。
        if recover:
            Path(str(path) + "-shm").unlink(missing_ok=True)
        uri = path.as_uri() + ("?mode=rw" if recover else "?mode=ro&immutable=1")
        with closing(sqlite3.connect(uri, uri=True)) as db:
            db.execute("PRAGMA trusted_schema=OFF")
            if recover and db.execute("PRAGMA wal_checkpoint(TRUNCATE)").fetchone()[0]:
                raise InvalidSnapshot("无法合并数据库日志")
            if db.execute("PRAGMA integrity_check").fetchone() != ("ok",):
                raise InvalidSnapshot("数据库完整性检查失败")
    if any(rel.name.endswith(("-wal", "-shm", "-journal")) for rel in _tree(root)):
        raise InvalidSnapshot("存在未合并的数据库日志，请检查原库及停服状态")
    return len(databases)


def _manifest(root):
    entries = {}
    for rel, info in _tree(root).items():
        value = None
        if not info[0]:
            with (root / rel).open("rb") as f:
                value = hashlib.file_digest(f, "sha256").hexdigest()
        entries[rel.as_posix()] = value
    return {"version": 1, "entries": entries}


def _read_manifest(snapshot):
    data = snapshot / "data"
    manifest = snapshot / "manifest.json"
    if set(snapshot.iterdir()) != {data, manifest} or not _inspect(data)[0] or _inspect(manifest)[0]:
        raise InvalidSnapshot("快照目录结构不正确")
    return json.loads(manifest.read_text(encoding="utf-8"))


def migrate(action, source, destination=None):
    source = _directory(source)
    if action not in ("backup", "restore", "verify"):
        raise InvalidSnapshot("未知操作")
    if action != "backup":
        expected = _read_manifest(source)
        if action == "verify":
            if _manifest(source / "data") != expected:
                raise InvalidSnapshot("快照校验失败")
            return _check_databases(source / "data")

    requested = Path(destination)
    parent = _directory(requested.parent)
    dest = parent / requested.name
    if parent.is_relative_to(source) or os.path.lexists(dest):
        raise InvalidSnapshot("请指定原目录以外、尚不存在的新目录")
    # 在目标文件系统中暂存，只有复制和校验都成功才一次性发布。
    with tempfile.TemporaryDirectory(dir=parent, prefix=".dsbot-") as tmp:
        stage = Path(tmp)
        _restrict(stage, 0o700)
        data = stage / "data"
        data.mkdir(mode=0o700)
        _restrict(data, 0o700)
        if action == "backup":
            _copy(source, data)
            count = _check_databases(data, recover=True)
            manifest = stage / "manifest.json"
            with manifest.open("x", encoding="utf-8") as stream:
                _restrict(manifest, 0o600)
                json.dump(_manifest(data), stream, sort_keys=True)
            result = stage
        else:
            _copy(source / "data", data)
            if _manifest(data) != expected:
                raise InvalidSnapshot("快照校验失败")
            count = _check_databases(data)
            result = data
        if os.path.lexists(dest):
            raise InvalidSnapshot("目标已存在，未覆盖")
        result.rename(dest)
    return count


def main():
    cli = argparse.ArgumentParser(description=__doc__)
    sub = cli.add_subparsers(dest="action", required=True)
    for name, args in (("backup", ("data", "snapshot")), ("verify", ("snapshot",)),
                       ("restore", ("snapshot", "new_data"))):
        cmd = sub.add_parser(name)
        cmd.add_argument("source", metavar=args[0].upper())
        if len(args) == 2:
            cmd.add_argument("destination", metavar=args[1].upper())
    try:
        count = migrate(**vars(cli.parse_args()))
    except InvalidSnapshot as exc:
        print(f"操作失败，{exc}", file=sys.stderr)
        return 1
    except (OSError, ValueError, sqlite3.Error) as exc:
        print(f"操作失败（{type(exc).__name__}），请检查路径、权限、空间及数据完整性", file=sys.stderr)
        return 1
    print(f"操作成功，已校验 {count} 个 SQLite 数据库及目录资源")
    return 0


if __name__ == "__main__":
    sys.exit(main())
