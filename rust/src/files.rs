//! 受限子进程处理上传文件、图片和表情包。
//! Rust 端只分派附件、核对元数据并限制大小。解码由隔离的 Python 工作进程完成。
mod classify;
mod memes;
mod process;

use crate::models::{FileAttachment, FileText, ImageAttachment, Picture};
pub use classify::{SNIFF_MAX_BYTES, classify, max_bytes_for, precheck, sniff_mime};
use classify::{error, too_large};
pub use memes::{Meme, MemeLibrary, clean_name, name_key};
use process::Failure;
use serde_json::{Value, json};
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;

pub const MAX_RAW_BYTES: usize = 20 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const UNAVAILABLE: &str = "bot 这边解析文件的进程启动不了，暂时读不了文件";

#[derive(Clone)]
pub struct Parser {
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
            python,
            Path::new(env!("CARGO_MANIFEST_DIR")).join(".."),
            Duration::from_secs(30),
        )
    }
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Parser {
    /// python 建议使用解释器的绝对路径，project 为包含 dsbot 包的可信目录。
    pub fn new(python: impl Into<PathBuf>, project: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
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

    /// 以正式解析时的权限验证代码和依赖是否可读，返回实际身份及资源限制。
    pub fn probe(&self) -> Option<Value> {
        let body = self.run(json!({"op":"probe"}), &[]).ok()?;
        serde_json::from_slice(&body).ok()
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
        let args =
            json!({"op":"file","filename":filename,"content_type":ctype,"max_chars":max_chars});
        match self.run(args, raw) {
            Ok(data) => serde_json::from_slice(&data)
                .map(|v| FileText::from_dict(&v))
                .unwrap_or_else(|_| error("解析失败", false)),
            Err(Failure::Timeout) => error("文件太复杂，读了太久没读完", false),
            Err(Failure::Unavailable) => error(UNAVAILABLE, true),
            Err(Failure::Damaged) => error("文件太复杂或者损坏了，没读出来", false),
        }
    }

    fn decode(&self, op: &str, raw: &[u8], max_bytes: usize, side: usize) -> Option<Picture> {
        if raw.is_empty() || raw.len() > MAX_RAW_BYTES || (op != "upload" && side == 0) {
            return None;
        }
        if op == "picture" && (raw.len() > max_bytes || sniff_mime(raw).is_none()) {
            return None;
        }
        let args = json!({"op":op,"max_bytes":max_bytes,"side":side});
        let payload = self.run(args, raw).ok()?;
        let (info, data) = payload.split_at(payload.iter().position(|&b| b == b'\n')?);
        let data = data.get(1..)?;
        let meta: Value = serde_json::from_slice(info).ok()?;
        let uri = meta["uri"].as_str()?;
        let mime = meta["mime"].as_str()?;
        if op != "upload" && !uri.starts_with("data:image/jpeg;base64,") {
            return None;
        }
        if op != "image" && (data.len() > max_bytes || sniff_mime(data) != Some(mime)) {
            return None;
        }
        Some(Picture {
            uri: uri.into(),
            mime: mime.into(),
            data: data.to_vec(),
            ..Default::default()
        })
    }
    pub fn to_data_uri(&self, raw: &[u8], max_side: usize) -> Option<String> {
        self.decode("image", raw, 0, max_side).map(|p| p.uri)
    }
    pub fn upload_ready(&self, raw: &[u8], max_bytes: usize) -> Option<(Vec<u8>, String)> {
        self.decode("upload", raw, max_bytes, 0)
            .map(|p| (p.data, p.mime))
    }
    /// 网络候选图必须是静态图。缩略图与实际上传图使用同样的白底。
    pub fn picture(&self, raw: &[u8], max_bytes: usize, max_side: usize) -> Option<Picture> {
        self.decode("picture", raw, max_bytes, max_side)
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
        self.data_uri_bytes(raw, side).await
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
