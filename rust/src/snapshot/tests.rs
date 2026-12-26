//! 只用临时文件夹。原来的文件夹不交给 SQLite 打开。
use super::*;
use tempfile::TempDir;

struct Rig {
    _tmp: TempDir,
    root: PathBuf,
    source: PathBuf,
    snapshot: PathBuf,
    new: PathBuf,
}

fn rig() -> Rig {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let source = root.join("原 库#1");
    let memes = source.join("服务器表情包");
    fs::create_dir_all(memes.join("空目录")).unwrap();
    fs::write(memes.join("示例.png"), b"sample").unwrap();
    // Windows 和群晖会在图片文件夹里放自己的 .db，不是 SQLite，照样复制
    fs::write(memes.join("Thumbs.db"), b"thumbnails").unwrap();
    let db = Connection::open(source.join("dsbot.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE t(value TEXT)").unwrap();
    Rig {
        snapshot: root.join("回退点"),
        new: root.join("恢复"),
        root,
        source,
        _tmp: tmp,
    }
}

fn contents(root: &Path) -> BTreeMap<PathBuf, Option<Vec<u8>>> {
    let all = tree(root).unwrap().into_iter();
    all.map(|(path, entry)| {
        let body = (!entry.folder).then(|| fs::read(root.join(&path)).unwrap());
        (path, body)
    })
    .collect()
}
fn refused(result: Result<usize>) -> &'static str {
    match result {
        Err(Problem::Refused(why)) => why,
        other => panic!("应该拒绝：{other:?}"),
    }
}
fn ends(all: &BTreeMap<PathBuf, Option<Vec<u8>>>, end: &str) -> Vec<usize> {
    let all = all
        .iter()
        .filter(|(path, _)| path.to_string_lossy().ends_with(end));
    all.map(|(_, body)| body.as_ref().unwrap().len()).collect()
}

/// 停服后还有没合并的日志，原来的文件夹一个字节都不动，还原出来的一模一样。
#[test]
fn logs_are_merged_in_the_copy_and_restored_exactly() {
    let r = rig();
    let mut open = Vec::new();
    for name in ["cards", "memory", "dsbot"] {
        let db = Connection::open(r.source.join(format!("{name}.sqlite3"))).unwrap();
        db.query_row("PRAGMA journal_mode=WAL", [], |_| Ok(()))
            .unwrap();
        db.execute_batch("CREATE TABLE IF NOT EXISTS t(value TEXT)")
            .unwrap();
        db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .unwrap();
        open.push(db);
    }
    let words = "只存在于日志的已提交数据";
    open[2]
        .execute("INSERT INTO t VALUES (?)", [words])
        .unwrap();
    let original = contents(&r.source);
    assert_eq!(ends(&original, "-shm").len(), 3);
    assert_eq!(
        ends(&original, "-wal").iter().filter(|n| **n > 0).count(),
        1
    );
    assert_eq!(backup(&r.source, &r.snapshot).unwrap(), 3);
    assert!(contents(&r.source) == original);
    drop(open);

    let before = contents(&r.snapshot);
    assert_eq!(verify(&r.snapshot).unwrap(), 3);
    assert_eq!(restore(&r.snapshot, &r.new).unwrap(), 3);
    assert!(contents(&r.snapshot) == before);
    assert!(contents(&r.new) == contents(&r.snapshot.join("data")));
    assert!(ends(&before, "-shm").is_empty() && ends(&before, "-wal").is_empty());
    assert!(r.new.join("服务器表情包").join("空目录").is_dir());
    for folder in [&r.snapshot, &r.new] {
        for (path, entry) in tree(folder).unwrap() {
            let mode = mode_of(&folder.join(path)).unwrap();
            assert!(mode.is_none_or(|m| m == if entry.folder { 0o700 } else { 0o600 }));
        }
        assert!(mode_of(folder).unwrap().is_none_or(|m| m == 0o700));
    }
    let db = Connection::open(r.new.join("dsbot.sqlite3")).unwrap();
    let got: String = db
        .query_row("SELECT value FROM t", [], |row| row.get(0))
        .unwrap();
    assert_eq!(got, words);
}

#[test]
fn existing_and_nested_targets_are_refused() {
    let r = rig();
    let original = contents(&r.source);
    let file = r.source.join("dsbot.sqlite3");
    for target in [&r.source, &r.root, &r.source.join("子目录"), &file] {
        let why = refused(backup(&r.source, target));
        assert_eq!(why, "请指定原目录以外、尚不存在的新目录");
    }
    backup(&r.source, &r.snapshot).unwrap();
    for target in [&r.source, &r.snapshot.join("子目录"), &file] {
        refused(restore(&r.snapshot, target));
    }
    assert!(contents(&r.source) == original);
}

#[test]
fn a_changed_snapshot_is_not_restored() {
    let r = rig();
    backup(&r.source, &r.snapshot).unwrap();
    let extra = r.snapshot.join("多出来的");
    fs::write(&extra, "").unwrap();
    assert_eq!(refused(verify(&r.snapshot)), "快照目录结构不正确");
    fs::remove_file(extra).unwrap();
    let picture = Path::new("data").join("服务器表情包").join("示例.png");
    fs::write(r.snapshot.join(picture), b"changed").unwrap();
    assert_eq!(refused(verify(&r.snapshot)), "快照校验失败");
    assert_eq!(refused(restore(&r.snapshot, &r.new)), "快照校验失败");
    // 做到一半的也清理掉了
    assert_eq!(fs::read_dir(&r.root).unwrap().count(), 2);
}

/// 从命令行走一遍，出错时不写出文件名和内容。
#[test]
fn failures_leave_nothing_behind_and_say_nothing_private() {
    let r = rig();
    let run = |mode: &str, paths: &[&Path]| {
        let paths: Vec<_> = paths.iter().map(|p| p.as_os_str().to_owned()).collect();
        command(mode, &paths)
    };
    assert_eq!(run("--serve", &[]), None);
    assert_eq!(run("--backup", &[&r.source]), Some(ExitCode::FAILURE));
    fs::write(r.source.join("dsbot.sqlite3"), "private content").unwrap();
    let why = backup(&r.source, &r.snapshot).unwrap_err().to_string();
    assert_eq!(why, "操作失败，数据库文件头无效");
    fs::write(
        r.source.join("dsbot.sqlite3"),
        b"SQLite format 3\0private content",
    )
    .unwrap();
    let why = backup(&r.source, &r.snapshot).unwrap_err().to_string();
    assert!(why.starts_with("操作失败（SQLite"), "{why}");
    assert!(!why.contains("private") && !why.contains("dsbot.sqlite3"));
    assert_eq!(fs::read_dir(&r.root).unwrap().count(), 1);
    fs::remove_file(r.source.join("dsbot.sqlite3")).unwrap();
    assert_eq!(
        refused(backup(&r.source, &r.snapshot)),
        "目录中没有 SQLite 数据库"
    );
}

/// 打得开、里面却对不上的数据库也不备份。
#[test]
fn a_damaged_database_is_refused() {
    let r = rig();
    let db = Connection::open(r.source.join("dsbot.sqlite3")).unwrap();
    db.execute_batch(
        "INSERT INTO t VALUES ('一'), ('二'); CREATE INDEX i ON t(value);
        PRAGMA writable_schema=ON;
        UPDATE sqlite_schema SET sql='CREATE INDEX i ON t(value DESC)' WHERE name='i'",
    )
    .unwrap();
    drop(db);
    assert_eq!(
        refused(backup(&r.source, &r.snapshot)),
        "数据库完整性检查失败"
    );
    assert!(!r.snapshot.exists());
}

#[test]
fn unfinished_logs_and_changes_during_the_copy_are_noticed() {
    let r = rig();
    let orphan = r.source.join("missing.sqlite3-wal");
    fs::write(&orphan, "").unwrap();
    let why = refused(backup(&r.source, &r.snapshot));
    assert!(why.starts_with("存在未合并的数据库日志"));
    fs::remove_file(orphan).unwrap();

    // 复制的时候有人往里写
    let busy = Tools {
        copy: |from, to| {
            let n = io::copy(from, to)?;
            let mut more = Vec::new();
            io::Read::read_to_end(from, &mut more)?;
            CHANGE.with(|path| fs::write(path.borrow().as_ref().unwrap(), "new"))?;
            Ok(n)
        },
        ..Tools::REAL
    };
    CHANGE.with(|path| *path.borrow_mut() = Some(r.source.join("new")));
    let why = refused(busy.backup(&r.source, &r.snapshot));
    assert_eq!(why, "数据发生变化，请先停止所有写入");
    assert!(!r.snapshot.exists());
}
thread_local!(static CHANGE: std::cell::RefCell<Option<PathBuf>> = const { std::cell::RefCell::new(None) });

#[cfg(unix)]
#[test]
fn shared_folders_that_ignore_permissions_are_refused_before_copying() {
    let r = rig();
    let shared = Tools {
        copy: |_, _| panic!("权限没收紧，不能写数据"),
        set_mode: |path, _| set_mode(path, 0o755),
    };
    let why = refused(shared.backup(&r.source, &r.snapshot));
    assert!(why.starts_with("无法设置私有权限"));
    assert!(!r.snapshot.exists());
}

#[cfg(unix)]
#[test]
fn links_are_refused_everywhere() {
    use std::os::unix::fs::symlink;
    let r = rig();
    let db = r.source.join("dsbot.sqlite3");
    let outside = r.root.join("external");
    fs::hard_link(&db, &outside).unwrap();
    assert_eq!(
        refused(backup(&r.source, &r.snapshot)),
        "不允许硬链接或特殊文件"
    );
    fs::remove_file(outside).unwrap();

    let link = r.root.join("link");
    symlink(&r.root, &link).unwrap();
    let through = link.join(r.source.file_name().unwrap());
    for (from, to) in [(&through, &r.snapshot), (&r.source, &link.join("result"))] {
        assert_eq!(refused(backup(from, to)), "不允许符号链接或目录联接");
    }
    let nested = r.source.join("directory");
    symlink(&r.root, &nested).unwrap();
    refused(backup(&r.source, &r.snapshot));
    fs::remove_file(nested).unwrap();
    backup(&r.source, &r.snapshot).unwrap();
    symlink(&db, r.snapshot.join("data").join("link")).unwrap();
    refused(restore(&r.snapshot, &r.new));
    assert!(!r.new.exists());
}
