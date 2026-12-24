//! 通用表情包只读。管理操作只影响指定服务器，名字永远不作为目录。
use super::sniff_mime;
use crate::textutil::is_space;
use caseless::Caseless;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::{BTreeMap, HashMap},
    fs::{self, File},
    io::{self, Read, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant, SystemTime},
};
use tempfile::NamedTempFile;

const SERVER_MAX: usize = 300;
const CACHE_TTL: Duration = Duration::from_secs(60);

pub fn clean_name(raw: &str) -> String {
    let words = raw
        .split(|c: char| is_space(c) || c.is_ascii_control() || "\\/:*?\"<>|".contains(c))
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    words
        .trim_matches([' ', '.'])
        .chars()
        .take(40)
        .collect::<String>()
        .trim_matches([' ', '.'])
        .to_owned()
}

pub fn name_key(name: &str) -> String {
    name.chars()
        .default_case_fold()
        .filter(|&c| !is_space(c))
        .collect()
}

#[derive(Clone)]
pub struct Meme {
    pub name: String,
    pub shared: bool,
    path: PathBuf,
}
impl Meme {
    pub fn path(&self) -> &Path {
        &self.path
    }
}

type Index = BTreeMap<String, Meme>;
struct Cached {
    modified: SystemTime,
    scanned: Instant,
    entries: Index,
}
type Cache = HashMap<PathBuf, Cached>;

#[derive(Clone)]
pub struct MemeLibrary {
    shared: PathBuf,
    servers: PathBuf,
    max_bytes: usize,
    cache: Arc<Mutex<Cache>>,
}

fn extension(raw: &[u8]) -> Option<&'static str> {
    match sniff_mime(raw)? {
        "image/png" => Some(".png"),
        "image/jpeg" => Some(".jpg"),
        "image/gif" => Some(".gif"),
        "image/webp" => Some(".webp"),
        _ => None,
    }
}

fn directory(path: &Path) -> io::Result<fs::Metadata> {
    let meta = path.symlink_metadata()?;
    if !meta.is_dir() {
        return Err(io::Error::other("表情包目录不可用"));
    }
    Ok(meta)
}

fn ensure_folder(path: &Path) -> io::Result<()> {
    match directory(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(path)?;
            directory(path)?;
            #[cfg(unix)]
            fs::set_permissions(path, fs::Permissions::from_mode(0o755))?;
            Ok(())
        }
        result => result.map(|_| ()),
    }
}

impl MemeLibrary {
    pub fn new(shared: impl Into<PathBuf>, servers: impl Into<PathBuf>, max_bytes: usize) -> Self {
        Self {
            shared: shared.into(),
            servers: servers.into(),
            max_bytes,
            cache: Default::default(),
        }
    }
    fn lock(&self) -> MutexGuard<'_, Cache> {
        self.cache.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn folder(&self, guild: u64) -> PathBuf {
        self.servers.join(guild.to_string())
    }

    fn scan(&self, cache: &mut Cache, guild: Option<u64>, fresh: bool) -> Index {
        if guild.is_some() && directory(&self.servers).is_err() {
            return Index::new();
        }
        let folder = guild
            .map(|g| self.folder(g))
            .unwrap_or_else(|| self.shared.clone());
        let Ok(stamp) = directory(&folder).and_then(|m| m.modified()) else {
            cache.remove(&folder);
            return Index::new();
        };
        if !fresh
            && let Some(existing) = cache.get(&folder)
            && existing.modified == stamp
            && existing.scanned.elapsed() < CACHE_TTL
        {
            return existing.entries.clone();
        }
        let mut entries = Index::new();
        let Ok(paths) = folder.read_dir() else {
            return entries;
        };
        let mut paths = paths.flatten().map(|e| e.path()).collect::<Vec<_>>();
        paths.sort();
        for path in paths {
            let Some(file) = path.file_name().and_then(|s| s.to_str()) else {
                continue;
            };
            let Some((stem, ext)) = file.rsplit_once('.') else {
                continue;
            };
            if file.starts_with('.')
                || !matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "png" | "gif" | "jpg" | "jpeg" | "webp"
                )
            {
                continue;
            }
            let name = clean_name(stem);
            if name.is_empty() || !self.valid(&path) {
                continue;
            }
            entries.entry(name_key(&name)).or_insert(Meme {
                name,
                path,
                shared: guild.is_none(),
            });
        }
        cache.insert(
            folder,
            Cached {
                modified: stamp,
                scanned: Instant::now(),
                entries: entries.clone(),
            },
        );
        entries
    }

    fn valid(&self, path: &Path) -> bool {
        path.symlink_metadata()
            .is_ok_and(|m| m.is_file() && m.len() > 0 && m.len() <= self.max_bytes as u64)
    }

    pub fn entries(&self, guild: u64) -> BTreeMap<String, Meme> {
        let mut cache = self.lock();
        let mut merged = self.scan(&mut cache, None, false);
        merged.extend(self.scan(&mut cache, Some(guild), false));
        merged.into_values().map(|m| (m.name.clone(), m)).collect()
    }

    pub fn names(&self, guild: u64) -> Vec<String> {
        self.entries(guild).into_keys().collect()
    }
    pub fn counts(&self, guild: u64) -> (usize, usize) {
        let mut cache = self.lock();
        (
            self.scan(&mut cache, Some(guild), false).len(),
            self.scan(&mut cache, None, false).len(),
        )
    }

    pub fn find(&self, guild: u64, wanted: &str) -> Option<Meme> {
        let key = name_key(wanted);
        let mut cache = self.lock();
        self.scan(&mut cache, Some(guild), false)
            .remove(&key)
            .or_else(|| self.scan(&mut cache, None, false).remove(&key))
    }

    /// 发送前再次核对目录、类型和大小。防止扫描后被替换、删除或长大的文件进入上传队列。
    pub fn load(&self, meme: &Meme) -> Option<(Vec<u8>, String)> {
        let parent = meme.path.parent()?;
        directory(parent).ok()?;
        if meme.shared {
            if parent != self.shared {
                return None;
            }
        } else {
            directory(&self.servers).ok()?;
            if parent.parent()? != self.servers {
                return None;
            }
        }
        if !self.valid(&meme.path) {
            return None;
        }
        let file = File::open(&meme.path).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut data = Vec::new();
        file.take((self.max_bytes as u64).saturating_add(1))
            .read_to_end(&mut data)
            .ok()?;
        if data.len() > self.max_bytes {
            return None;
        }
        let name = format!("meme{}", extension(&data)?);
        Some((data, name))
    }

    pub fn add(&self, guild: u64, raw_name: &str, data: &[u8]) -> io::Result<Meme> {
        self.add_checked(guild, raw_name, data, || true)
    }

    pub(crate) fn add_checked(
        &self,
        guild: u64,
        raw_name: &str,
        data: &[u8],
        valid: impl Fn() -> bool,
    ) -> io::Result<Meme> {
        let name = clean_name(raw_name);
        if name.is_empty() {
            return Err(io::Error::other("名字不能为空，也不能只有符号"));
        }
        let ext =
            extension(data).ok_or_else(|| io::Error::other("只支持 PNG、JPG、GIF、WebP 图片"))?;
        if data.len() > self.max_bytes {
            return Err(io::Error::other(format!(
                "图片太大了，最多 {} MB",
                self.max_bytes / 1_000_000
            )));
        }
        let mut cache = self.lock();
        let folder = self.folder(guild);
        ensure_folder(&self.servers)?;
        ensure_folder(&folder)?;
        let entries = self.scan(&mut cache, Some(guild), true);
        let duplicate = || {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("这个服务器已经有叫「{name}」的表情包了，先删掉或者换个名字"),
            )
        };
        if entries.contains_key(&name_key(&name)) {
            return Err(duplicate());
        }
        if entries.len() >= SERVER_MAX {
            return Err(io::Error::other(format!(
                "这个服务器的表情包已经有 {SERVER_MAX} 张了，先删掉一些"
            )));
        }
        let path = folder.join(format!("{name}{ext}"));
        if !valid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        // 读取方可能持有另一个库实例。先在同目录写完隐藏文件，再无覆盖地发布。
        let mut staged = NamedTempFile::new_in(&folder)?;
        staged.write_all(data)?;
        #[cfg(unix)]
        staged
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o644))?;
        if !valid() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        staged.persist_noclobber(&path).map_err(|e| {
            if e.error.kind() == io::ErrorKind::AlreadyExists {
                duplicate()
            } else {
                e.error
            }
        })?;
        cache.remove(&folder);
        Ok(Meme {
            name,
            path,
            shared: false,
        })
    }

    pub fn remove(&self, guild: u64, name: &str) -> io::Result<&'static str> {
        self.remove_checked(guild, name, || true)
    }

    pub(crate) fn remove_checked(
        &self,
        guild: u64,
        name: &str,
        valid: impl Fn() -> bool,
    ) -> io::Result<&'static str> {
        let key = name_key(name);
        let mut cache = self.lock();
        if let Some(own) = self.scan(&mut cache, Some(guild), true).remove(&key) {
            cache.remove(&self.folder(guild));
            if !valid() {
                return Err(io::ErrorKind::PermissionDenied.into());
            }
            match fs::remove_file(&own.path) {
                Ok(()) => return Ok("removed"),
                Err(e) if e.kind() == io::ErrorKind::NotFound => {}
                Err(e) => return Err(e),
            }
        }
        Ok(if self.scan(&mut cache, None, false).contains_key(&key) {
            "shared"
        } else {
            "missing"
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\nsample";

    #[test]
    fn revoked_upload_is_invisible_and_cleans_up_staged_file() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let library = || MemeLibrary::new(tmp.path().join("shared"), tmp.path().join("own"), 128);
        let writer = library();
        let folder = writer.folder(1);
        let result = writer.add_checked(1, "色卡", PNG, || {
            let Some(staged) = fs::read_dir(&folder).unwrap().next() else {
                return true;
            };
            let path = staged.unwrap().path();
            assert_eq!(fs::read(&path).unwrap(), PNG);
            #[cfg(unix)]
            assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o644);
            assert!(library().names(1).is_empty());
            false
        });
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
        assert!(fs::read_dir(folder)?.next().is_none());
        Ok(())
    }

    #[test]
    fn publishing_never_overwrites_a_file_missing_from_the_index() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let lib = MemeLibrary::new(tmp.path().join("shared"), tmp.path().join("own"), 128);
        let folder = lib.folder(1);
        fs::create_dir_all(&folder)?;
        let path = folder.join("色卡.png");
        fs::write(&path, [])?;
        assert!(lib.names(1).is_empty());
        let result = lib.add(1, "色卡", PNG);
        assert!(matches!(result, Err(e) if e.kind() == io::ErrorKind::AlreadyExists));
        assert_eq!(fs::metadata(path)?.len(), 0);
        assert_eq!(fs::read_dir(folder)?.count(), 1);
        Ok(())
    }
}
