//! 三个库的表结构，沿用 Python 版的格式。补列、安装触发器和恢复未完成状态在同一事务内完成。

use rusqlite::{Connection, Error, OpenFlags, Result, TransactionBehavior};
use std::{fs, path::Path};

#[derive(Clone, Copy)]
pub(super) enum Database {
    Chat,
    Cards,
    Memory,
}

type Column = (&'static str, &'static str, &'static str);
const CHAT_COLUMNS: &[Column] = &[
    ("msgmap", "author_id", "INTEGER"),
    ("msgmap", "author_name", "TEXT"),
    (
        "conversations",
        "reviewed_upto",
        "INTEGER NOT NULL DEFAULT 0",
    ),
    ("turns", "origin", "INTEGER"),
    ("msgmap", "origin", "INTEGER"),
    ("conversations", "took_back", "INTEGER NOT NULL DEFAULT 0"),
    ("chat_syncs", "joined_turn", "INTEGER NOT NULL DEFAULT 0"),
    ("chat_syncs", "joined_sid", "INTEGER NOT NULL DEFAULT 0"),
    ("chat_syncs", "joined_next", "INTEGER NOT NULL DEFAULT 0"),
    ("turns", "reviewed", "INTEGER NOT NULL DEFAULT 0"),
    ("reminders", "uncertain_at", "REAL"),
    ("usage", "estimated", "INTEGER NOT NULL DEFAULT 0"),
];

impl Database {
    fn ddl(self) -> &'static str {
        match self {
            Self::Chat => include_str!("schema/chat.sql"),
            Self::Cards => include_str!("schema/cards.sql"),
            Self::Memory => include_str!("schema/memory.sql"),
        }
    }

    fn missing_columns(self) -> &'static [Column] {
        match self {
            Self::Chat => CHAT_COLUMNS,
            Self::Cards => &[("card_versions", "merged", "INTEGER NOT NULL DEFAULT 0")],
            Self::Memory => &[
                ("memories", "origin", "INTEGER"),
                ("dm_memories", "shared_as", "TEXT"),
            ],
        }
    }
}

pub(super) fn read_only(path: &Path) -> Result<Connection> {
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    db.pragma_update(None, "query_only", true)?;
    Ok(db)
}

/// 收紧权限尽力而为。文件属于 NAS 上别的帐号时改不了，读写照样可以，不能因此启动不了。
#[cfg(unix)]
fn only_mine(path: &Path) -> Result<()> {
    use std::{io::ErrorKind, os::unix::fs::PermissionsExt};
    match fs::set_permissions(path, fs::Permissions::from_mode(0o600)) {
        Err(e) if e.kind() == ErrorKind::PermissionDenied => {
            crate::warning!("{} 不属于 Bot，没能收紧它的权限", path.display());
            Ok(())
        }
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(_) => Err(Error::InvalidPath(path.to_owned())),
        Ok(()) => Ok(()),
    }
}

#[cfg(unix)]
fn private(path: &Path) -> Result<()> {
    use std::os::unix::fs::OpenOptionsExt;
    // 在写入任何内容之前收紧权限，之后创建的 WAL/SHM 会继承主文件权限。
    fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .map_err(|_| Error::InvalidPath(path.to_owned()))?;
    only_mine(path)?;
    for suffix in ["-wal", "-shm"] {
        let mut name = path.as_os_str().to_owned();
        name.push(suffix);
        only_mine(Path::new(&name))?;
    }
    Ok(())
}

pub(super) fn open(path: &Path, kind: Database, recovered_at: f64) -> Result<Connection> {
    let mut db = if path == Path::new(":memory:") {
        Connection::open_in_memory()?
    } else {
        if path.as_os_str().is_empty() {
            return Err(Error::InvalidPath(path.to_owned()));
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|_| Error::InvalidPath(parent.to_owned()))?;
        }
        #[cfg(unix)]
        private(path)?;
        let db = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        db.pragma_update(None, "journal_mode", "WAL")?;
        db
    };
    db.pragma_update(None, "synchronous", "NORMAL")?;

    let tx = db.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch(kind.ddl())?;
    for &(table, column, declaration) in kind.missing_columns() {
        let present: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name=?2)",
            [table, column],
            |r| r.get(0),
        )?;
        if !present {
            // 表名和列名只来自上面固定的迁移列表。
            tx.execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {column} {declaration}"
            ))?;
            if column == "reviewed_upto" {
                tx.execute_batch("UPDATE conversations SET reviewed_upto =
                    (SELECT COALESCE(MAX(id),0) FROM turns WHERE turns.channel_id=conversations.channel_id)")?;
            }
        }
    }
    if matches!(kind, Database::Chat) {
        recover_chat(&tx, recovered_at)?;
    }
    tx.commit()?;
    Ok(db)
}

fn recover_chat(db: &Connection, recovered_at: f64) -> Result<()> {
    let installed: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master
        WHERE type='trigger' AND name='drop_turn_dm_memory')",
        [],
        |r| r.get(0),
    )?;
    if !installed {
        db.execute_batch("DELETE FROM dm_memory_attached WHERE NOT EXISTS (SELECT 1 FROM turns WHERE id=turn_id);
            CREATE TRIGGER IF NOT EXISTS drop_turn_dm_memory AFTER DELETE ON turns BEGIN
                DELETE FROM dm_memory_attached WHERE turn_id=OLD.id;
            END;")?;
    }
    // 费用保留原记录。提醒可能已发出，不能让重启后的投递队列重复发送。
    db.execute(
        "UPDATE usage SET outcome='error' WHERE outcome='pending'",
        [],
    )?;
    db.execute(
        "UPDATE reminders SET status='uncertain', uncertain_at=?1 WHERE status='sending'",
        [recovered_at],
    )?;
    Ok(())
}
