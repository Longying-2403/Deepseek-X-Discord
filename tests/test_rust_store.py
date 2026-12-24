"""P4 双向对照。建库、故障注入和重开全部使用独立的临时目录。"""

import argparse
import json
import sqlite3
import sys
import tempfile
import unittest
from contextlib import ExitStack, closing, contextmanager
from pathlib import Path
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[1]
if __name__ == "__main__":
    sys.path.insert(0, str(ROOT))

from dsbot import groups, render
from dsbot.memory import CARD_SCHEMA, MEMORY_SCHEMA, CardStore, MemoryStore
from dsbot.reminders import Reminder
from dsbot.store import SCHEMA, Store

SCHEMAS = {"chat": SCHEMA, "cards": CARD_SCHEMA, "memory": MEMORY_SCHEMA}
RAW = ' { "actions": [{"type":"reply","messages":["保留原文🐟"]}] } \n'
BLOCKS = [{"type": "text", "text": "#1 甲：测试图片"}, {"type": "image_url", "image_url": {"url": "data:image/png;base64,AA=="}}]
DAY = "2025-01-03"


@contextmanager
def databases(folder, at):
    with ExitStack() as stack:
        stack.enter_context(patch("time.time", return_value=at))
        yield tuple(stack.enter_context(closing(cls(str(folder / f"{name}.sqlite3"))))
                    for name, cls in zip(SCHEMAS, (Store, CardStore, MemoryStore)))


def seed(folder):
    folder.mkdir()
    with databases(folder, 10) as (store, cards, memory):
        store.set_override("guild", 1, "persona", "初始设定")
        store.set_dm_prompt(11, 1, "A 偏好")
        store.set_dm_prompt(11, 2, "B 偏好")
        store.set_dm_home(11, 2, 999)
        store.set_dm_home(12, 1, None)
        chat = store.load_conversation(100, 1)
        chat.next_short_id = 2
        store.append_round(chat, BLOCKS, RAW, [(1, 1001, 11, "甲")], now=4)
        attached = "\n".join(render.render_dm_memory("甲", ["仅原组可见"]) +
                             render.render_dm_memory("乙", ["仍可见"]) + ["#2 乙：普通发言"])
        chat.next_short_id = 3
        store.append_round(chat, attached, "{}", [(2, 1002, 12, "乙")], now=5)
        for user, name in [(11, "甲"), (12, "乙")]:
            store.note_dm_memory(chat.turns[2].id, 100, user, name)
        store.record_usage(ts=8, day=DAY, guild_id=1, channel_id=100, kind="mention",
                           outcome="pending", hit=88, miss=11, output=10, reasoning=4, cost=0.125)
        for status in ("sending", "set"):
            store.add_reminder(Reminder(0, 11, "甲", 1, 100, False, False, targets=[(12, "乙")],
                                        text="提醒", due_at=15, created_at=5, status=status))
        cards.put(1, 12, "乙", "初版", via="chat", now=1)
        cards.put(1, 12, "乙", "新版", via="command", now=2)
        cards.put(2, 11, "甲", "只属于乙服", via="chat", now=3)
        memory.add(1, "第一件事", via="chat", now=2, origin=1)
        memory.add(2, "第二件事", via="chat", now=3, origin=2)
        memory.dm_add(11, "私密", sensitive=True, via="chat", now=4)
        memory.dm_add(11, "不敏感", sensitive=False, via="chat", now=5)
        memory.dm_share(11, 2, "甲")
        groups.link(store, cards, memory, 2, 1, now=6)
        key, _ = store.link_channels((202, 2, "二"), (201, 1, "一"), now=7)
        sync = store.load_conversation(key, 0)
        sync.next_short_id = 2
        card = "\n".join(render.render_cards([("甲", "原服务器卡")]) + ["#1 甲：跨服可见"])
        store.append_round(sync, card, '{"actions":[{"type":"who","name":"甲"}]}',
                           [(1, 2001, 11, "甲")], now=8, origin=202)
        store.mark_scrub(key, lookups=True, whole=False)
        # 故障点：已写退出意图，卡、记忆尚未复制，Discord 也没有确认发送结果。
        store.start_leaving(2, now=9)


def expected(folder):
    """由 Python 执行同一轮恢复与追加，作为重开时的全表比对基准。"""
    with databases(folder, 30) as (store, cards, memory):
        groups.recover(store, cards, memory, now=30)
        for turn, _, uid, name in store.dm_memory_turns(user_id=11):
            store.update_turn(turn, render.drop_dm_memory(store.turn_content(turn), name))
            store.forget_dm_memory([(turn, uid)])
        # 与 Engine.scrub_cross 相同，此处只构造了一个 who 动作。
        from dsbot.actions import dump_actions
        for turn, role, content, _ in store.record_turns(-1):
            store.update_turn(turn, render.drop_local(content, keep_cards=False) if role == "user" else dump_actions([]))
        store.clear_scrub(-1)
        store.set_override("guild", 1, "persona", "新设定")
        store.set_dm_prompt(11, 1, " 修改 A ")
        chat = store.load_conversation(100, 1)
        chat.next_short_id = 4
        store.append_round(chat, "#3 甲：追加", RAW, [(3, 1003, 11, "甲")], now=32)
        store.record_usage(ts=32, day=DAY, guild_id=1, channel_id=100, kind="mention",
                           outcome="reply", hit=12, miss=4, output=8, reasoning=2, cost=0.25)
        store.move_reminder(2, "set", "done")
        store.add_reminder(Reminder(0, 11, "甲", 1, 100, False, False, targets=[(12, "乙")],
                                    text="提醒", due_at=50, created_at=31, status="set"))
        cards.put(1, 12, "乙", "第三版", via="command", now=32)
        memory.add(2, "续写", via="chat", now=32, origin=2)
        memory.dm_share(11, 2, None)
        cards.set_shared(True, scope_of=store.memory_scope, alive=set(), now=35)


def snapshot(path):
    with closing(sqlite3.connect(path)) as db:
        if db.execute("PRAGMA integrity_check").fetchall() != [("ok",)]:
            raise AssertionError("数据库完整性检查失败")
        rows = {}
        for (table,) in db.execute("SELECT name FROM sqlite_master WHERE type='table'"):
            records = []
            for row in db.execute('SELECT * FROM "' + table.replace('"', '""') + '"'):
                if table == "reminders":
                    columns = [c[1] for c in db.execute("PRAGMA table_info(reminders)")]
                    row = tuple(json.loads(v) if col == "targets" else v for col, v in zip(columns, row))
                records.append(row)
            rows[table] = sorted(records, key=repr)
        return rows


def legacy(folder):
    """仅建立旧版已有的表，确保 Rust 补列、回填和旧索引清理不依赖 Python 启动。"""
    folder.mkdir()
    scripts = {
        "chat": """
            CREATE TABLE conversations(channel_id INTEGER PRIMARY KEY, guild_id INTEGER NOT NULL, summary TEXT,
                next_short_id INTEGER NOT NULL DEFAULT 1, updated_at REAL);
            CREATE TABLE turns(id INTEGER PRIMARY KEY AUTOINCREMENT, channel_id INTEGER NOT NULL,
                role TEXT NOT NULL, content TEXT NOT NULL, created_at REAL NOT NULL);
            CREATE TABLE msgmap(channel_id INTEGER NOT NULL, short_id INTEGER NOT NULL, message_id INTEGER NOT NULL,
                PRIMARY KEY(channel_id,short_id));
            CREATE TABLE dm_memory_attached(turn_id INTEGER NOT NULL, channel_id INTEGER NOT NULL,
                user_id INTEGER NOT NULL, name TEXT NOT NULL, PRIMARY KEY(turn_id,user_id));
            INSERT INTO conversations VALUES(5,1,'旧摘要',9,1);
            INSERT INTO conversations VALUES(6,1,NULL,1,1);
            INSERT INTO turns VALUES(7,5,'user','"旧原文"',1);
            INSERT INTO msgmap VALUES(5,3,333);
            INSERT INTO dm_memory_attached VALUES(7,5,11,'甲'),(888,5,12,'乙');
        """,
        "cards": """
            CREATE TABLE card_versions(id INTEGER PRIMARY KEY AUTOINCREMENT, guild_id INTEGER NOT NULL,
                user_id INTEGER NOT NULL, text TEXT NOT NULL, replaced_at REAL NOT NULL);
            INSERT INTO card_versions VALUES(1,1,11,'旧卡',1);
        """,
        "memory": """
            CREATE TABLE memories(guild_id INTEGER NOT NULL, no INTEGER NOT NULL, text TEXT NOT NULL,
                created_at REAL NOT NULL, updated_at REAL NOT NULL, via TEXT NOT NULL, PRIMARY KEY(guild_id,no));
            CREATE TABLE dm_memories(user_id INTEGER NOT NULL, no INTEGER NOT NULL, text TEXT NOT NULL,
                sensitive INTEGER NOT NULL, created_at REAL NOT NULL, updated_at REAL NOT NULL,
                via TEXT NOT NULL, PRIMARY KEY(user_id,no));
            INSERT INTO memories VALUES(1,1,'旧记忆',1,1,'chat');
            INSERT INTO dm_memories VALUES(11,1,'旧私信',0,1,1,'chat');
        """,
    }
    for name, script in scripts.items():
        with closing(sqlite3.connect(folder / f"{name}.sqlite3")) as db:
            db.executescript(script)


def export(folder):
    folder.mkdir()
    legacy(folder / "legacy")
    seed(folder / "input")
    seed(folder / "reference")
    expected(folder / "reference")
    (folder / "cases.json").write_text(json.dumps({"raw": RAW, "blocks": BLOCKS}, ensure_ascii=False), encoding="utf-8")


def verify(folder):
    result, reference = folder / "input", folder / "reference"
    test = unittest.TestCase()
    tables = 0
    # 在 Python 启动恢复可能补写任何记录之前先核对磁盘内容。
    for label in SCHEMAS:
        ref = snapshot(reference / f"{label}.sqlite3")
        got = snapshot(result / f"{label}.sqlite3")
        test.assertEqual(got.keys(), ref.keys())
        for key in ref:
            test.assertEqual(got[key], ref[key], f"{label}.{key}")
            tables += 1
    with databases(result, 60) as (store, cards, memory):
        test.assertEqual(store.load_conversation(100, 1).turns[-1].content, RAW)
        test.assertEqual(store.load_authors(100, [3]), {3: (11, "甲")})
        test.assertEqual([r.id for r in store.reminders_due(60)], [3])
        test.assertEqual(store.reminder(1).status, "uncertain")
        test.assertEqual(store.spend_by_guild(DAY), {1: 0.375})
        test.assertEqual(store.dm_prompt(11, 2), "B 偏好")
        test.assertTrue(cards.shared)
        test.assertEqual(cards.get(0, 12).text, "第三版")
        test.assertEqual(memory.entries(2)[-1].text, "续写")
        test.assertEqual(memory.dm_shared(), [])
        test.assertEqual(groups.recover(store, cards.for_groups(), memory, now=60), [])
    with databases(folder / "legacy", 60) as (store, cards, memory):
        conv = store.load_conversation(5, 1)
        test.assertEqual((conv.summary, conv.reviewed_upto, conv.next_short_id), ("旧摘要", 7, 10))
        test.assertEqual(store.load_msgmap(5), {3: 333, 9: 999})
        test.assertEqual(store.load_authors(5, [3, 9]), {9: (11, "甲")})
        test.assertEqual(len(store.dm_memory_turns()), 1)
        test.assertIsNone(memory.get(1, 1).origin)
        test.assertIsNone(memory.dm_get(11, 1).shared_as)
        test.assertEqual(cards.db.execute("SELECT merged FROM card_versions").fetchone()[0], 0)
    with databases(folder / "fresh", 60) as (store, cards, memory):
        test.assertEqual(store.dm_prompt(99, 1), "新库")
        test.assertEqual(cards.get(1, 99).text, "新卡")
        test.assertEqual(memory.get(1, 1).text, "新记忆")
    print(f"SQLite 三库往返成功，{tables} 张表（含编号表）内容一致，Python 已重开升级库和 Rust 新库")


class StorageReference(unittest.TestCase):
    def test_schema_matches_python(self):
        for label, schema in SCHEMAS.items():
            sql = ROOT / "rust" / "src" / "store" / "schema" / f"{label}.sql"
            self.assertEqual(sql.read_text(encoding="utf-8").strip(), schema.strip())

    def test_recovery_reference(self):
        with tempfile.TemporaryDirectory() as directory:
            folder = Path(directory) / "reference"
            seed(folder)
            expected(folder)
            with databases(folder, 60) as (store, cards, memory):
                self.assertEqual(store.groups(), {})
                self.assertEqual(store.reminder(1).status, "uncertain")
                self.assertEqual(cards.get(0, 12).text, "第三版")
                self.assertEqual(memory.entries(2)[-1].text, "续写")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument("--export", type=Path)
    mode.add_argument("--verify", type=Path)
    args = parser.parse_args()
    if args.export:
        export(args.export)
    elif args.verify:
        verify(args.verify)
    else:
        unittest.main()
