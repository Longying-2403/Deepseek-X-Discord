//! 部署目录的互斥和三库预检。先核对所有库，再允许任何写入升级。
use super::Result;
use dsbot::{
    config::AppConfig,
    store::{CardStore, MemoryStore, Store},
};
use rusqlite::{Connection, OpenFlags};
use std::{
    fs::{self, File},
    io::ErrorKind,
    path::{Component, Path, PathBuf},
};

pub struct Data {
    pub db: Store,
    pub cards: CardStore,
    pub memory: MemoryStore,
    // 最后释放，确保同一目录的另一个 Rust 实例只能在三库关闭后启动。
    _lock: File,
}

/// 只按路径组件检查布局，不创建目录、读取链接或打开数据库。
/// 实际挂载和链接仍要在 Data::open 中逐一复核。
pub fn check_layout(cfg: &AppConfig, root: &Path) -> Result<()> {
    let root = std::path::absolute(root)?;
    let b = &cfg.bot;
    let mut paths: Vec<(&str, PathBuf)> = Vec::new();
    for (key, value, db) in [
        ("database", &b.database, true),
        ("cards_database", &b.cards_database, true),
        ("memory_database", &b.memory_database, true),
        ("meme_dir", &b.meme_dir, false),
        ("server_meme_dir", &b.server_meme_dir, false),
    ] {
        let invalid = || format!("config.toml 里 [bot] {key} 必须是 data 目录内的独立路径");
        let path = Path::new(value);
        if value.trim().is_empty()
            || value.contains('\0')
            || path.components().any(|part| part == Component::ParentDir)
            || db && value.ends_with(std::path::is_separator)
        {
            return Err(invalid().into());
        }
        let absolute = std::path::absolute(path).map_err(|_| invalid())?;
        let relative = absolute.strip_prefix(&root).map_err(|_| invalid())?;
        if relative.as_os_str().is_empty()
            || !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
        {
            return Err(invalid().into());
        }
        let relative: PathBuf = relative.components().collect();
        #[cfg(windows)]
        let relative = PathBuf::from(relative.to_string_lossy().to_lowercase());
        #[cfg(windows)]
        if relative.starts_with(".dsbot.lock")
            || relative.iter().any(|p| {
                let name = p.to_string_lossy();
                name.ends_with([' ', '.']) || name.contains(':')
            })
        {
            return Err(invalid().into());
        }
        let suffixes: &[&str] = if db {
            &["", "-wal", "-shm", "-journal"]
        } else {
            &[""]
        };
        for suffix in suffixes {
            let mut file = relative.as_os_str().to_owned();
            file.push(suffix);
            let candidate = PathBuf::from(file);
            for (other, used) in &paths {
                if candidate.starts_with(used) || used.starts_with(&candidate) {
                    return Err(format!("config.toml 里 [bot] {key} 与 {other} 路径冲突").into());
                }
            }
            paths.push((key, candidate));
        }
    }
    Ok(())
}

fn safe_path(root: &Path, path: &Path) -> Result<PathBuf> {
    let relative = path
        .strip_prefix(root)
        .map_err(|_| "配置的存储路径必须位于 data 目录内")?;
    if relative.as_os_str().is_empty() {
        return Err("不能使用 data 根目录作为文件或资源库".into());
    }
    let mut checked = root.to_path_buf();
    for c in relative.components() {
        let Component::Normal(name) = c else {
            return Err("存储路径不允许跨目录".into());
        };
        checked.push(name);
        match fs::symlink_metadata(&checked) {
            Ok(meta) => {
                if !meta.is_dir() && !meta.is_file() {
                    return Err("存储路径包含链接或特殊文件".into());
                }
                #[cfg(unix)]
                if meta.is_file() && std::os::unix::fs::MetadataExt::nlink(&meta) != 1 {
                    return Err("存储文件有多个硬链接".into());
                }
            }
            Err(e) if e.kind() == ErrorKind::NotFound => (),
            Err(e) => return Err(e.into()),
        }
    }
    Ok(checked)
}

/// 数据目录写不进去时说明白该查什么。SQLite 就算只是读，也要能在旁边建日志文件。
fn explain(path: &Path, err: rusqlite::Error) -> String {
    use rusqlite::ErrorCode::{CannotOpen, ReadOnly};
    let blocked = matches!(err, rusqlite::Error::InvalidPath(_))
        || matches!(err.sqlite_error_code(), Some(CannotOpen | ReadOnly));
    if blocked {
        format!(
            "打不开 {}。请核对数据目录的属主和权限，Compose 里要保留 DAC_OVERRIDE",
            path.display()
        )
    } else {
        err.to_string()
    }
}

fn integrity(db: &Connection) -> Result<()> {
    let ok: String = db.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
    if ok != "ok" {
        return Err("数据库完整性检查未通过".into());
    }
    Ok(())
}

impl Data {
    pub fn open(cfg: &AppConfig, root: &Path, init: bool) -> Result<Self> {
        check_layout(cfg, root)?;
        if !fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
            return Err("请先挂载真实的数据目录".into());
        }
        let root = std::path::absolute(root)?;
        let resolve = |path: &str| safe_path(&root, &std::path::absolute(path)?);
        #[cfg(unix)]
        let lock = File::open(&root)?;
        #[cfg(not(unix))]
        let lock = File::options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(safe_path(&root, &root.join(".dsbot.lock"))?)?;
        lock.try_lock()
            .map_err(|_| "无法独占数据目录，请先停止原实例")?;
        let b = &cfg.bot;
        let paths = [
            resolve(&b.database)?,
            resolve(&b.cards_database)?,
            resolve(&b.memory_database)?,
        ];
        let dirs = [resolve(&b.meme_dir)?, resolve(&b.server_meme_dir)?];
        if dirs.iter().any(|dir| dir.exists() && !dir.is_dir()) {
            return Err("表情包路径不是目录".into());
        }
        for (path, table) in paths.iter().zip(["overrides", "cards", "memories"]) {
            for suffix in ["-wal", "-shm", "-journal"] {
                let mut side = path.as_os_str().to_owned();
                side.push(suffix);
                let side = safe_path(&root, Path::new(&side))?;
                if init && side.try_exists()? {
                    return Err("数据库日志路径冲突或残留旧日志".into());
                }
            }
            if init {
                if path.try_exists()? {
                    return Err("已有数据库，拒绝重复初始化".into());
                }
            } else {
                if !path.is_file() {
                    return Err(
                        "现有三库不完整，请检查挂载和配置。首次建库请使用 --init-data".into(),
                    );
                }
                let read_only = OpenFlags::SQLITE_OPEN_READ_ONLY;
                let db =
                    Connection::open_with_flags(path, read_only).map_err(|e| explain(path, e))?;
                let found: bool = db
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name=?1)",
                        [table],
                        |r| r.get(0),
                    )
                    .map_err(|e| explain(path, e))?;
                if !found {
                    return Err("数据库类型与配置不符，已停止升级".into());
                }
                integrity(&db)?;
            }
        }
        Ok(Self {
            db: Store::open(&paths[0]).map_err(|e| explain(&paths[0], e))?,
            cards: CardStore::open(&paths[1]).map_err(|e| explain(&paths[1], e))?,
            memory: MemoryStore::open(&paths[2]).map_err(|e| explain(&paths[2], e))?,
            _lock: lock,
        })
    }

    pub fn check(&self) -> Result<()> {
        for db in [
            self.db.connection(),
            self.cards.connection(),
            self.memory.connection(),
        ] {
            integrity(db)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    fn settings(root: &Path) -> AppConfig {
        let mut cfg = AppConfig::default();
        let b = &mut cfg.bot;
        let at = |p: &str| root.join(p).to_str().unwrap().to_owned();
        b.database = at("chat");
        b.cards_database = at("cards");
        b.memory_database = at("nested/memory");
        b.meme_dir = at("memes");
        b.server_meme_dir = at("servers");
        cfg
    }
    #[test]
    fn lexical_check_rejects_aliases_without_creating_the_mount() -> Result<()> {
        let dir = tempdir()?;
        let root = dir.path().join("not-mounted");
        let good = settings(&root);
        check_layout(&good, &root)?;
        for bad in [
            "./chat",
            "chat-wal",
            "chat-shm/nested",
            "chat-journal",
            "cards/nested",
            "memes/database",
            "servers",
            "nested/../chat",
        ] {
            let mut cfg = good.clone();
            cfg.bot.memory_database = root.join(bad).to_str().unwrap().to_owned();
            let message = check_layout(&cfg, &root).unwrap_err().to_string();
            assert!(message.contains("memory_database") && !message.contains("not-mounted"));
        }
        let mut cfg = good;
        cfg.bot.meme_dir = cfg.bot.server_meme_dir.clone();
        assert!(check_layout(&cfg, &root).is_err());
        assert!(!root.exists());
        Ok(())
    }

    #[test]
    fn exclusive_reopen_and_explicit_initialization() -> Result<()> {
        let dir = tempdir()?;
        let p = dir.path().canonicalize()?;
        let cfg = settings(&p);
        assert!(Data::open(&cfg, &p, false).is_err());
        assert!(!p.join("chat").exists());
        let d = Data::open(&cfg, &p, true)?;
        d.check()?;
        assert!(Data::open(&cfg, &p, false).is_err());
        drop(d);
        assert!(Data::open(&cfg, &p, true).is_err());
        Data::open(&cfg, &p, false)?.check()
    }
    #[test]
    fn preflight_all_files_before_recovery() -> Result<()> {
        let dir = tempdir()?;
        let p = dir.path().canonicalize()?;
        let mut cfg = settings(&p);
        drop(Data::open(&cfg, &p, true)?);
        let db = Connection::open(&cfg.bot.database)?;
        db.execute("DROP TRIGGER drop_turn_dm_memory", [])?;
        drop(db);
        std::mem::swap(&mut cfg.bot.cards_database, &mut cfg.bot.memory_database);
        assert!(Data::open(&cfg, &p, false).is_err());
        let db = Connection::open(&cfg.bot.database)?;
        assert_eq!(
            db.query_row(
                "SELECT count(*) FROM sqlite_master WHERE name='drop_turn_dm_memory'",
                [],
                |r| r.get::<_, i64>(0)
            )?,
            0
        );
        Ok(())
    }
    #[test]
    fn reject_aliases_and_paths_outside_mount() -> Result<()> {
        let dir = tempdir()?;
        let p = dir.path().canonicalize()?;
        for bad in ["chat", "chat-wal", "chat/memory", "memes/db", "../escape"] {
            let mut cfg = settings(&p);
            cfg.bot.memory_database = p.join(bad).to_str().unwrap().to_owned();
            assert!(Data::open(&cfg, &p, true).is_err());
        }
        assert!(!p.join("chat").exists());
        Ok(())
    }
    #[cfg(unix)]
    #[test]
    fn reject_linked_sidecars() -> Result<()> {
        let dir = tempdir()?;
        let p = dir.path();
        let cfg = settings(p);
        drop(Data::open(&cfg, p, true)?);
        std::os::unix::fs::symlink("cards", p.join("chat-shm"))?;
        assert!(Data::open(&cfg, p, false).is_err());
        Ok(())
    }
}
