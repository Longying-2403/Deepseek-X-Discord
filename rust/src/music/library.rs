//! 只从管理员挂载的只读曲库索引文件。查询文字从不拼接到文件路径。
use crate::textutil::one_line;
use caseless::Caseless;
use std::{
    fs, io,
    path::{Path, PathBuf},
    sync::Arc,
};
use unicode_normalization::UnicodeNormalization;

pub(super) struct Library {
    root: PathBuf,
    songs: Vec<Arc<Song>>,
}

pub(super) struct Song {
    pub file: String,
    pub title: String,
    pub key: String,
}

pub(super) fn squash(s: &str) -> String {
    s.nfkc()
        .default_case_fold()
        .filter(|c| c.is_alphanumeric())
        .collect()
}

impl Song {
    pub fn label(&self) -> String {
        format!("《{}》", one_line(&self.title, 70))
    }
}

/// 同一个查询可能匹配大批文件，只做一次 Unicode 归一化和分词。
pub(super) struct Query {
    pub key: String,
    words: Vec<String>,
    number: bool,
    single: bool,
}
impl Query {
    pub fn new(text: &str) -> Self {
        let key = squash(text);
        let mut words = text
            .split_whitespace()
            .map(squash)
            .filter(|w| !w.is_empty())
            .collect::<Vec<_>>();
        if words.len() < 2 || !words.iter().any(|w| w.chars().nth(1).is_some()) {
            words.clear()
        }
        Self {
            number: key.bytes().all(|b| b.is_ascii_digit()),
            single: key.chars().nth(1).is_none(),
            key,
            words,
        }
    }
    pub fn matches(&self, song: &Song) -> bool {
        let wanted = &self.key;
        if wanted.is_empty() {
            return false;
        }
        if self.number {
            return song
                .title
                .split(|c: char| !c.is_ascii_alphanumeric())
                .any(|word| word == wanted);
        }
        if self.single {
            return wanted == &song.key;
        }
        song.key.contains(wanted)
            || (!self.words.is_empty() && self.words.iter().all(|w| song.key.contains(w)))
    }
}

fn metadata(path: &Path) -> io::Result<fs::Metadata> {
    let m = path.symlink_metadata()?;
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        if m.file_attributes() & 0x400 != 0 {
            return Err(io::Error::other("曲库不读取重解析点"));
        }
    }
    if m.is_symlink() {
        return Err(io::Error::other("曲库不读取符号链接"));
    }
    Ok(m)
}

fn valid_name(name: &str) -> bool {
    !name.starts_with(['.', '-'])
        && !name.contains(['/', '\\', ':'])
        && !name.chars().any(char::is_control)
        && Path::new(name)
            .extension()
            .and_then(|s| s.to_str())
            .is_some_and(|ext| {
                matches!(
                    ext.to_ascii_lowercase().as_str(),
                    "mp3" | "flac" | "wav" | "ogg" | "opus" | "m4a" | "aac" | "webm"
                )
            })
}

impl Library {
    pub fn new(root: PathBuf) -> Self {
        let mut lib = Self {
            root,
            songs: vec![],
        };
        // 未挂载曲库时，控制命令和 Bot 的其他功能仍可用。
        let _ = lib.reload();
        lib
    }
    pub fn available(&self) -> bool {
        !self.songs.is_empty()
    }
    pub fn reload(&mut self) -> io::Result<usize> {
        self.songs.clear();
        if !metadata(&self.root)?.is_dir() {
            return Err(io::Error::other("曲库目录不可用"));
        }
        let mut songs = Vec::new();
        for entry in self.root.read_dir()? {
            let Ok(file) = entry?.file_name().into_string() else {
                continue;
            };
            if !valid_name(&file) || !self.is_file(&file) {
                continue;
            }
            let title = Path::new(&file)
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or_default()
                .to_owned();
            if !title.trim().is_empty() {
                songs.push(Arc::new(Song {
                    file,
                    key: squash(&title),
                    title,
                }));
            }
        }
        songs.sort_unstable_by(|a, b| a.file.cmp(&b.file));
        self.songs = songs;
        Ok(self.songs.len())
    }
    fn is_file(&self, file: &str) -> bool {
        let Ok(m) = metadata(&self.root.join(file)) else {
            return false;
        };
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if m.nlink() != 1 {
                return false;
            }
        }
        m.is_file()
    }
    // 曲目排队期间文件可能被替换。交给语音层前复查，语音层也必须独立检查再打开。
    pub fn present(&self, song: &Song) -> bool {
        metadata(&self.root).is_ok_and(|m| m.is_dir()) && self.is_file(&song.file)
    }
    pub fn find(&self, query: &str) -> Result<Arc<Song>, String> {
        let q = query.trim();
        if q.is_empty() {
            return Err("没说要放什么".into());
        }
        if q.starts_with(['.', '-'])
            || q.contains(['/', '\\', ':'])
            || q.chars().any(char::is_control)
        {
            return Err("请用本地授权曲库中的歌名点歌，不能指定链接或路径。".into());
        }
        if self.songs.is_empty() {
            return Err("本地曲库里没有可播放的文件。".into());
        }
        let query = Query::new(q);
        let mut best = 0;
        let mut matches = vec![];
        for song in &self.songs {
            let score = if song.file == q {
                4
            } else if song.title == q || song.file.eq_ignore_ascii_case(q) {
                3
            } else if !query.key.is_empty() && song.key == query.key {
                2
            } else if query.matches(song) {
                1
            } else {
                continue;
            };
            if score > best {
                best = score;
                matches.clear()
            }
            if score == best && matches.len() < 4 {
                matches.push(song)
            }
        }
        match matches.as_slice() {
            [] => Err(format!("本地曲库里没找到「{}」", one_line(q, 40))),
            [song] if self.present(song) => Ok(Arc::clone(song)),
            [_] => Err("这首歌的文件已不可用。".into()),
            _ => Err(format!(
                "有好几首符合，请指定文件名：{}",
                matches
                    .iter()
                    .map(|s| one_line(&s.file, 70))
                    .collect::<Vec<_>>()
                    .join("、")
            )),
        }
    }
}
