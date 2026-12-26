//! 读上传的文件和图片，管理表情包。
//! 这里只分派附件、核对大小，内容一律交给受限的子进程去读：文本、图片和扫描件由程序再开一个自己来读，
//! PDF 和 Office 文档里的文字由 Python 读。
mod charset;
mod classify;
mod images;
mod memes;
mod pages;
mod process;
#[cfg(test)]
mod tests;
mod text;
mod worker;

use crate::models::{FileAttachment, FileText, ImageAttachment, Picture};
pub use classify::{SNIFF_MAX_BYTES, classify, max_bytes_for, precheck, sniff_mime};
use classify::{error, too_large};
pub use memes::{Meme, MemeLibrary, clean_name, name_key};
use process::{Failure, Reader};
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::sync::Semaphore;
pub use worker::{DECODE, serve};

pub const MAX_RAW_BYTES: usize = 20 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
/// 扫描件附上前几页的图，每张最长边多少像素。
const SCAN_PAGES: usize = 3;
const PAGE_SIDE: usize = 1400;
const UNAVAILABLE: &str = "bot 这边解析文件的进程启动不了，暂时读不了文件";

#[derive(Clone)]
pub struct Parser {
    program: PathBuf,
    python: PathBuf,
    project: PathBuf,
    timeout: Duration,
    docs: Arc<Semaphore>,
    images: Arc<Semaphore>,
    cancelled: Arc<AtomicBool>,
}

impl Default for Parser {
    fn default() -> Self {
        let python = if cfg!(windows) {
            "python.exe"
        } else {
            "python3"
        };
        Self::new(
            std::env::current_exe().unwrap_or_default(),
            python,
            Path::new(env!("CARGO_MANIFEST_DIR")).join(".."),
            Duration::from_secs(30),
        )
    }
}

/// 子进程读的是外面来的文件，它返回的东西也要核对：给模型看的只能是内嵌的 JPEG，不能是网址。
fn is_preview(uri: &str) -> bool {
    uri.starts_with("data:image/jpeg;base64,")
}

impl From<Failure> for FileText {
    fn from(failure: Failure) -> Self {
        match failure {
            Failure::Timeout => error("文件太复杂，读了太久没读完", false),
            Failure::Unavailable => error(UNAVAILABLE, true),
            Failure::Damaged => error("文件太复杂或者损坏了，没读出来", false),
        }
    }
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Parser {
    /// program 是 dsbot 程序自己。python 建议使用解释器的绝对路径，project 为包含 dsbot 包的可信目录。
    pub fn new(
        program: impl Into<PathBuf>,
        python: impl Into<PathBuf>,
        project: impl Into<PathBuf>,
        timeout: Duration,
    ) -> Self {
        Self {
            program: program.into(),
            python: python.into(),
            project: project.into(),
            timeout,
            docs: Arc::new(Semaphore::new(2)),
            images: Arc::new(Semaphore::new(2)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 包含 dsbot 包的目录，点歌的辅助进程也从这里取代码。
    pub fn project(&self) -> &Path {
        &self.project
    }

    /// 按正式解析时的权限各开一次，看代码和依赖读不读得到。返回两种子进程实际的身份和资源限制，
    /// 起不来时返回该检查什么。
    pub fn probe(&self) -> Result<[Value; 2], &'static str> {
        let probe = |reader, hint| {
            let body = self.run(reader, json!({"op":"probe"}), &[]);
            let limits = body.ok().and_then(|b| serde_json::from_slice(&b).ok());
            limits.ok_or(hint)
        };
        Ok([
            probe(
                Reader::Own,
                "读图片和文本的子进程启动不了，请检查 dsbot 程序的权限，要让所有用户都能运行",
            )?,
            probe(
                Reader::Python,
                "读文档的子进程启动不了，请检查 DSBOT_PYTHON 指向的 Python 和 requirements.txt 里的库",
            )?,
        ])
    }

    pub fn read_file(
        &self,
        raw: &[u8],
        filename: &str,
        ctype: Option<&str>,
        max_chars: usize,
    ) -> FileText {
        let (kind, reason) = classify(filename, ctype);
        if kind == "unsupported" {
            return error(reason, false);
        }
        if kind == "sniff"
            && let Some(too_big) = too_large(raw.len() as u64, SNIFF_MAX_BYTES)
        {
            return too_big;
        }
        let start = Instant::now();
        let result = if matches!(kind, "text" | "sniff") {
            let notebook = filename.to_lowercase().ends_with(".ipynb");
            let args = json!({"op":"text","notebook":notebook,"max_chars":max_chars});
            self.run(Reader::Own, args, raw)
        } else {
            let args = json!({"op":"file","kind":kind,"max_chars":max_chars});
            self.run(Reader::Python, args, raw)
        };
        let result = match result {
            Ok(data) => serde_json::from_slice::<Value>(&data).unwrap_or_default(),
            Err(failure) => return failure.into(),
        };
        let file = FileText::from_dict(&result);
        if result["scan"] == true {
            let left = self.timeout.saturating_sub(start.elapsed());
            return self.with_pages(file, raw, left);
        }
        file
    }

    /// PDF 里文字很少：多半是扫描件，或者照片做成的，附上前几页的图。
    fn with_pages(&self, file: FileText, raw: &[u8], left: Duration) -> FileText {
        let viewer = Self {
            timeout: left,
            ..self.clone()
        };
        let args = json!({"op":"pages","count":SCAN_PAGES,"side":PAGE_SIDE});
        let result = viewer.run(Reader::Own, args, raw);
        let images = match &result {
            Ok(data) => serde_json::from_slice::<Vec<String>>(data).unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        let images = images.into_iter().filter(|uri| is_preview(uri));
        let images: Vec<_> = images.take(SCAN_PAGES).collect();
        match (images.len(), result) {
            (0, Err(failure @ Failure::Timeout)) if file.text.is_empty() => failure.into(),
            (0, _) if file.text.is_empty() => {
                error(&format!("PDF（{}）里没有能读的文字", file.detail), false)
            }
            (0, _) => file,
            (n, _) => FileText {
                detail: format!(
                    "{}，文字很少（可能是扫描件），附上前 {n} 页的图",
                    file.detail
                ),
                images,
                ..file
            },
        }
    }

    pub fn to_data_uri(&self, raw: &[u8], max_side: usize) -> Option<String> {
        if raw.is_empty() || raw.len() > MAX_RAW_BYTES || max_side == 0 {
            return None;
        }
        let args = json!({"op":"image","side":max_side});
        let uri = self.run(Reader::Own, args, raw).ok()?;
        String::from_utf8(uri).ok().filter(|uri| is_preview(uri))
    }
    /// 网络候选图必须是静态图。缩略图与实际上传图使用同样的白底。
    pub fn picture(&self, raw: &[u8], max_bytes: usize, max_side: usize) -> Option<Picture> {
        let size = 1..=max_bytes.min(MAX_RAW_BYTES);
        if !size.contains(&raw.len()) || max_side == 0 || sniff_mime(raw).is_none() {
            return None;
        }
        let args = json!({"op":"picture","max_bytes":max_bytes,"side":max_side});
        let payload = self.run(Reader::Own, args, raw).ok()?;
        let (info, data) = payload.split_at(payload.iter().position(|&b| b == b'\n')?);
        let data = data.get(1..)?;
        let meta: Value = serde_json::from_slice(info).ok()?;
        let uri = meta["uri"].as_str().filter(|uri| is_preview(uri))?;
        let mime = meta["mime"].as_str()?;
        (data.len() <= max_bytes && sniff_mime(data) == Some(mime)).then(|| Picture {
            uri: uri.into(),
            mime: mime.into(),
            data: data.to_vec(),
            ..Default::default()
        })
    }

    async fn run_async<T: Send + 'static>(
        &self,
        slots: &Arc<Semaphore>,
        work: impl FnOnce(Self) -> T + Send + 'static,
    ) -> Option<T> {
        let slot = slots.clone().acquire_owned().await.ok()?;
        let mut worker = self.clone();
        let cancel = Cancel(Arc::new(AtomicBool::new(false)));
        worker.cancelled = cancel.0.clone();
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            work(worker)
        })
        .await
        .ok()
    }

    pub async fn attachment(
        &self,
        file: &FileAttachment,
        max_bytes: usize,
        max_chars: usize,
    ) -> FileText {
        if let Some(result) = precheck(file, max_bytes) {
            return result;
        }
        let Some(fetch) = file.fetch.as_ref() else {
            return error("拿不到这个文件", false);
        };
        let Ok(Ok(raw)) = tokio::time::timeout(FETCH_TIMEOUT, fetch()).await else {
            return error("下载失败（文件可能已经被删了）", true);
        };
        let name = file.filename.clone();
        let ctype = file.content_type.clone();
        let kind = classify(&name, ctype.as_deref()).0;
        if let Some(result) = too_large(raw.len() as u64, max_bytes_for(kind, max_bytes)) {
            return result;
        }
        self.run_async(&self.docs, move |worker| {
            worker.read_file(&raw, &name, ctype.as_deref(), max_chars)
        })
        .await
        .unwrap_or_else(|| error(UNAVAILABLE, true))
    }

    pub async fn image(
        &self,
        image: &ImageAttachment,
        max_bytes: usize,
        side: usize,
    ) -> Option<String> {
        let limit = max_bytes.min(MAX_RAW_BYTES);
        if image.file.size > limit as u64 {
            return None;
        }
        let fetch = image.file.fetch.as_ref()?;
        let raw = tokio::time::timeout(FETCH_TIMEOUT, fetch())
            .await
            .ok()?
            .ok()?;
        if raw.len() > limit {
            return None;
        }
        let size = raw.len() / 1024;
        let uri = self.data_uri_bytes(raw, side).await;
        if uri.is_none() {
            crate::info!("有一张图处理不了（{size} KB）");
        }
        uri
    }

    pub async fn data_uri_bytes(&self, raw: Vec<u8>, max_side: usize) -> Option<String> {
        self.run_async(&self.images, move |worker| {
            worker.to_data_uri(&raw, max_side)
        })
        .await?
    }
    pub async fn picture_bytes(
        &self,
        raw: Vec<u8>,
        max_bytes: usize,
        max_side: usize,
    ) -> Option<Picture> {
        self.run_async(&self.images, move |worker| {
            worker.picture(&raw, max_bytes, max_side)
        })
        .await?
    }
}
