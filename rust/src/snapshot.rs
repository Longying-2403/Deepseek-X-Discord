//! 停服以后备份、核对和还原整个 data 文件夹。
//! 只在自己的副本里合并 SQLite 日志，原来的文件夹可以只读挂载。出错时不写出文件名，也不写出聊天内容。
#[cfg(test)]
mod tests;

use ring::digest::{Context, SHA256};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    ffi::OsString,
    fmt, fs, io,
    path::{Component, Path, PathBuf},
    process::ExitCode,
    time::SystemTime,
};

const MANIFEST: &str = "manifest.json";

#[derive(Debug)]
pub enum Problem {
    /// 可以直接显示给管理员的原因。
    Refused(&'static str),
    Failed(String),
}
type Result<T> = std::result::Result<T, Problem>;

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Refused(why) => write!(f, "操作失败，{why}"),
            Self::Failed(kind) => {
                write!(f, "操作失败（{kind}），请检查路径、权限、空间及数据完整性")
            }
        }
    }
}
impl From<io::Error> for Problem {
    fn from(e: io::Error) -> Self {
        Self::Failed(e.kind().to_string())
    }
}
impl From<rusqlite::Error> for Problem {
    fn from(e: rusqlite::Error) -> Self {
        let code = e.sqlite_error_code();
        Self::Failed(code.map_or("SQLite".into(), |code| format!("SQLite {code:?}")))
    }
}
impl From<serde_json::Error> for Problem {
    fn from(_: serde_json::Error) -> Self {
        Self::Failed("清单格式不对".into())
    }
}

/// 命令行：--backup 数据 快照、--verify 快照、--restore 快照 新数据。不是这几个就返回 None。
pub fn command(mode: &str, paths: &[OsString]) -> Option<ExitCode> {
    let paths: Vec<_> = paths.iter().map(Path::new).collect();
    let result = match (mode, paths.as_slice()) {
        ("--backup", [data, snapshot]) => backup(data, snapshot),
        ("--verify", [snapshot]) => verify(snapshot),
        ("--restore", [snapshot, data]) => restore(snapshot, data),
        ("--backup" | "--verify" | "--restore", _) => {
            eprintln!("用法 dsbot --backup 数据 快照 | --verify 快照 | --restore 快照 新数据");
            return Some(ExitCode::FAILURE);
        }
        _ => return None,
    };
    Some(match result {
        Ok(count) => {
            println!("操作成功，已校验 {count} 个 SQLite 数据库及目录资源");
            ExitCode::SUCCESS
        }
        Err(why) => {
            eprintln!("{why}");
            ExitCode::FAILURE
        }
    })
}

pub fn backup(data: &Path, snapshot: &Path) -> Result<usize> {
    Tools::REAL.backup(data, snapshot)
}

pub fn verify(snapshot: &Path) -> Result<usize> {
    let snapshot = directory(snapshot)?;
    let expected = read_manifest(&snapshot)?;
    if manifest(&snapshot.join("data"))? != expected {
        return Err(Problem::Refused("快照校验失败"));
    }
    check_databases(&snapshot.join("data"), false)
}

pub fn restore(snapshot: &Path, data: &Path) -> Result<usize> {
    Tools::REAL.restore(snapshot, data)
}

/// 清单：每个文件的 SHA-256，文件夹是空的。
#[derive(Serialize, Deserialize, PartialEq)]
struct Manifest {
    version: u32,
    entries: BTreeMap<String, Option<String>>,
}

/// 一个文件或者文件夹的样子，用来发现复制的时候有没有变。
#[derive(Clone, PartialEq)]
struct Entry {
    folder: bool,
    size: u64,
    modified: Option<SystemTime>,
    /// 哪块硬盘上的哪个文件，和最后一次改动的时间。
    place: (u64, u64, i64, i64),
}

fn inspect(path: &Path) -> Result<Entry> {
    let info = fs::symlink_metadata(path)?;
    if info.is_symlink() {
        return Err(Problem::Refused("不允许符号链接或目录联接"));
    }
    #[cfg(unix)]
    let (links, place) = {
        use std::os::unix::fs::MetadataExt;
        let place = (info.dev(), info.ino(), info.ctime(), info.ctime_nsec());
        (info.nlink(), place)
    };
    #[cfg(not(unix))]
    let (links, place) = (1, Default::default());
    if !info.is_dir() && (!info.is_file() || links != 1) {
        return Err(Problem::Refused("不允许硬链接或特殊文件"));
    }
    Ok(Entry {
        folder: info.is_dir(),
        size: info.len(),
        modified: info.modified().ok(),
        place,
    })
}

/// 已经有的文件夹，一路上都不能是链接。
fn directory(path: &Path) -> Result<PathBuf> {
    let path = std::path::absolute(path)?;
    for part in path.ancestors() {
        if !inspect(part)?.folder {
            return Err(Problem::Refused("需要已有目录"));
        }
    }
    Ok(path.canonicalize()?)
}

/// 里面的所有东西，路径从 root 算起。文件夹排在它里面的东西前面。
fn tree(root: &Path) -> Result<BTreeMap<PathBuf, Entry>> {
    let mut found = BTreeMap::new();
    let mut folders = vec![PathBuf::new()];
    while let Some(folder) = folders.pop() {
        for item in fs::read_dir(root.join(&folder))? {
            let path = folder.join(item?.file_name());
            let entry = inspect(&root.join(&path))?;
            if entry.folder {
                folders.push(path.clone());
            }
            found.insert(path, entry);
        }
    }
    Ok(found)
}

/// 真的动文件的两步，测试时换成会出错的。
struct Tools {
    copy: fn(&mut fs::File, &mut fs::File) -> io::Result<u64>,
    set_mode: fn(&Path, u32) -> io::Result<()>,
}

impl Tools {
    const REAL: Self = Self {
        copy: |from, to| io::copy(from, to),
        set_mode,
    };

    /// 部分 NAS 共享文件夹的继承权限会盖过新建时给的，写入数据前再核对一次。
    fn restrict(&self, path: &Path, mode: u32) -> Result<()> {
        (self.set_mode)(path, mode)?;
        if mode_of(path)?.is_some_and(|got| got != mode) {
            return Err(Problem::Refused(
                "无法设置私有权限，请改用支持权限控制的目录",
            ));
        }
        Ok(())
    }

    fn copy(&self, source: &Path, target: &Path) -> Result<()> {
        let changed = || Problem::Refused("数据发生变化，请先停止所有写入");
        let before = tree(source)?;
        for (path, entry) in &before {
            let (from, to) = (source.join(path), target.join(path));
            if entry.folder {
                fs::create_dir(&to)?;
                self.restrict(&to, 0o700)?;
                continue;
            }
            if inspect(&from)? != *entry {
                return Err(changed());
            }
            let mut reader = fs::File::open(&from)?;
            let mut writer = fs::File::create_new(&to)?;
            self.restrict(&to, 0o600)?;
            (self.copy)(&mut reader, &mut writer)?;
        }
        if tree(source)? != before {
            return Err(changed());
        }
        Ok(())
    }

    /// 在目标旁边先做好，复制和核对都成功了才一次改成正式的名字。
    fn stage(&self, source: &Path, target: &Path) -> Result<(tempfile::TempDir, PathBuf)> {
        let elsewhere = Problem::Refused("请指定原目录以外、尚不存在的新目录");
        let target = std::path::absolute(target)?;
        let (Some(parent), Some(Component::Normal(name))) =
            (target.parent(), target.components().next_back())
        else {
            return Err(elsewhere);
        };
        let parent = directory(parent)?;
        let target = parent.join(name);
        if parent.starts_with(source) || fs::symlink_metadata(&target).is_ok() {
            return Err(elsewhere);
        }
        let stage = tempfile::Builder::new()
            .prefix(".dsbot-")
            .tempdir_in(parent)?;
        self.restrict(stage.path(), 0o700)?;
        let data = stage.path().join("data");
        fs::create_dir(&data)?;
        self.restrict(&data, 0o700)?;
        Ok((stage, target))
    }

    fn backup(&self, data: &Path, snapshot: &Path) -> Result<usize> {
        let source = directory(data)?;
        let (stage, target) = self.stage(&source, snapshot)?;
        let copied = stage.path().join("data");
        self.copy(&source, &copied)?;
        let count = check_databases(&copied, true)?;
        let list = stage.path().join(MANIFEST);
        let file = fs::File::create_new(&list)?;
        self.restrict(&list, 0o600)?;
        serde_json::to_writer(file, &manifest(&copied)?)?;
        publish(stage.path(), &target)?;
        // 已经改成正式的名字了，不用再清理
        let _ = stage.keep();
        Ok(count)
    }

    fn restore(&self, snapshot: &Path, data: &Path) -> Result<usize> {
        let source = directory(snapshot)?;
        let expected = read_manifest(&source)?;
        let (stage, target) = self.stage(&source, data)?;
        let copied = stage.path().join("data");
        self.copy(&source.join("data"), &copied)?;
        if manifest(&copied)? != expected {
            return Err(Problem::Refused("快照校验失败"));
        }
        let count = check_databases(&copied, false)?;
        publish(&copied, &target)?;
        Ok(count)
    }
}

fn publish(from: &Path, to: &Path) -> Result<()> {
    if fs::symlink_metadata(to).is_ok() {
        return Err(Problem::Refused("目标已存在，未覆盖"));
    }
    Ok(fs::rename(from, to)?)
}

#[cfg(unix)]
fn set_mode(path: &Path, mode: u32) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
}
#[cfg(unix)]
fn mode_of(path: &Path) -> Result<Option<u32>> {
    use std::os::unix::fs::PermissionsExt;
    Ok(Some(
        fs::symlink_metadata(path)?.permissions().mode() & 0o7777,
    ))
}
#[cfg(not(unix))]
fn set_mode(_: &Path, _: u32) -> io::Result<()> {
    Ok(())
}
#[cfg(not(unix))]
fn mode_of(_: &Path) -> Result<Option<u32>> {
    Ok(None)
}

fn databases(root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    for (path, entry) in tree(root)? {
        if entry.folder {
            continue;
        }
        let mut head = Vec::new();
        let file = fs::File::open(root.join(&path))?;
        io::Read::read_to_end(&mut io::Read::take(file, 16), &mut head)?;
        let named = path.extension().is_some_and(|ext| {
            ext.eq_ignore_ascii_case("sqlite3") || ext.eq_ignore_ascii_case("sqlite")
        });
        if head == b"SQLite format 3\0" {
            found.push(root.join(path));
        } else if named {
            return Err(Problem::Refused("数据库文件头无效"));
        }
    }
    if found.is_empty() {
        return Err(Problem::Refused("目录中没有 SQLite 数据库"));
    }
    Ok(found)
}

/// 每个数据库都完好吗。merge：把还没写回主库的日志合并进去，只对自己的副本这样做。
fn check_databases(root: &Path, merge: bool) -> Result<usize> {
    let found = databases(root)?;
    for path in &found {
        let (query, access) = if merge {
            let shared = beside(path, "-shm");
            match fs::remove_file(shared) {
                Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e.into()),
                _ => ("mode=rw", OpenFlags::SQLITE_OPEN_READ_WRITE),
            }
        } else {
            ("mode=ro&immutable=1", OpenFlags::SQLITE_OPEN_READ_ONLY)
        };
        let address = format!("file:{}?{query}", escaped(path));
        let db = Connection::open_with_flags(address, access | OpenFlags::SQLITE_OPEN_URI)?;
        db.execute_batch("PRAGMA trusted_schema=OFF")?;
        if merge {
            let busy: i64 =
                db.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))?;
            if busy != 0 {
                return Err(Problem::Refused("无法合并数据库日志"));
            }
        }
        let result: String = db.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
        if result != "ok" {
            return Err(Problem::Refused("数据库完整性检查失败"));
        }
    }
    let logs = ["-wal", "-shm", "-journal"];
    let left = tree(root)?.into_keys().any(|path| {
        let name = path.to_string_lossy().into_owned();
        logs.iter().any(|end| name.ends_with(end))
    });
    if left {
        return Err(Problem::Refused(
            "存在未合并的数据库日志，请检查原库及停服状态",
        ));
    }
    Ok(found.len())
}

fn beside(path: &Path, end: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(end);
    name.into()
}

/// SQLite 按网址的写法打开文件，路径里的 #、?、% 要转义。
fn escaped(path: &Path) -> String {
    let path = path.to_string_lossy().replace('\\', "/");
    let path = path.trim_start_matches("//?/");
    let mut out = String::from(if path.starts_with('/') { "" } else { "/" });
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || b"/._-~:".contains(&byte) {
            out.push(byte.into());
        } else {
            out += &format!("%{byte:02X}");
        }
    }
    out
}

fn manifest(root: &Path) -> Result<Manifest> {
    let mut entries = BTreeMap::new();
    for (path, entry) in tree(root)? {
        let digest = if entry.folder {
            None
        } else {
            let (mut file, mut hash) = (fs::File::open(root.join(&path))?, Context::new(&SHA256));
            let mut buffer = vec![0; 1 << 16];
            loop {
                match io::Read::read(&mut file, &mut buffer)? {
                    0 => break,
                    n => hash.update(&buffer[..n]),
                }
            }
            let digest = hash.finish();
            Some(digest.as_ref().iter().map(|b| format!("{b:02x}")).collect())
        };
        let parts: Vec<_> = path.iter().map(|p| p.to_string_lossy()).collect();
        entries.insert(parts.join("/"), digest);
    }
    Ok(Manifest {
        version: 1,
        entries,
    })
}

fn read_manifest(snapshot: &Path) -> Result<Manifest> {
    let inside: Vec<_> = fs::read_dir(snapshot)?
        .map(|item| Ok(item?.file_name()))
        .collect::<io::Result<_>>()?;
    let (data, list) = (snapshot.join("data"), snapshot.join(MANIFEST));
    let named = |name: &str| inside.iter().any(|n| n == name);
    let complete = inside.len() == 2 && named("data") && named(MANIFEST);
    if !complete || !inspect(&data)?.folder || inspect(&list)?.folder {
        return Err(Problem::Refused("快照目录结构不正确"));
    }
    Ok(serde_json::from_slice(&fs::read(list)?)?)
}
