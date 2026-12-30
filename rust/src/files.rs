//! 读上传的文件和图片，管理表情包。
//! 这里只分派附件、核对大小，内容一律交给受限的子进程去读：程序再开一个自己，见 worker.rs。
mod charset;
mod classify;
mod images;
mod memes;
mod office;
mod pdf;
mod process;
#[cfg(test)]
mod tests;
mod text;
mod worker;

use crate::models::{FileAttachment, FileText, ImageAttachment, Picture};
pub use classify::{SNIFF_MAX_BYTES, classify, max_bytes_for, precheck, sniff_mime};
use classify::{error, too_large};
pub use memes::{Meme, MemeLibrary, clean_name, name_key};
use process::Failure;
use serde_json::{Value, json};
use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::sync::Semaphore;
pub use worker::{DECODE, serve};

pub const MAX_RAW_BYTES: usize = 20 * 1024 * 1024;
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const UNAVAILABLE: &str = "bot 这边解析文件的进程启动不了，暂时读不了文件";

#[derive(Clone)]
pub struct Parser {
    program: PathBuf,
    timeout: Duration,
    docs: Arc<Semaphore>,
    images: Arc<Semaphore>,
    cancelled: Arc<AtomicBool>,
}

/// 用正在运行的这个程序，限时 30 秒。
impl Default for Parser {
    fn default() -> Self {
        let program = std::env::current_exe().unwrap_or_default();
        Self::new(program, Duration::from_secs(30))
    }
}

/// 子进程读的是外面来的文件，它返回的东西也要核对：给模型看的只能是内嵌的 JPEG，不能是网址。
fn is_preview(uri: &str) -> bool {
    uri.starts_with("data:image/jpeg;base64,")
}

struct Cancel(Arc<AtomicBool>);
impl Drop for Cancel {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl Parser {
    /// program 是 dsbot 程序自己。
    pub fn new(program: impl Into<PathBuf>, timeout: Duration) -> Self {
        Self {
            program: program.into(),
            timeout,
            docs: Arc::new(Semaphore::new(2)),
            images: Arc::new(Semaphore::new(2)),
            cancelled: Arc::new(AtomicBool::new(false)),
        }
    }

    /// 照正式读附件的样子开一次子进程，返回它实际的身份和资源限制。起不来就是 None。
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
        // 不认识的先当文本看
        let op = if kind == "sniff" { "text" } else { kind };
        let notebook = filename.to_lowercase().ends_with(".ipynb");
        let args = json!({"op":op,"notebook":notebook,"max_chars":max_chars});
        match self.run(args, raw) {
            Ok(data) => FileText::from_dict(&serde_json::from_slice(&data).unwrap_or_default()),
            Err(Failure::Timeout) => error("文件太复杂，读了太久没读完", false),
            Err(Failure::Unavailable) => error(UNAVAILABLE, true),
            Err(Failure::Damaged) => error("文件太复杂或者损坏了，没读出来", false),
        }
    }

    pub fn to_data_uri(&self, raw: &[u8], max_side: usize) -> Option<String> {
        self.preview(raw, max_side, images::WHITE)
    }
    fn preview(&self, raw: &[u8], max_side: usize, backdrop: u8) -> Option<String> {
        if raw.is_empty() || raw.len() > MAX_RAW_BYTES || max_side == 0 {
            return None;
        }
        let args = json!({"op":"image","side":max_side,"backdrop":backdrop});
        let uri = self.run(args, raw).ok()?;
        String::from_utf8(uri).ok().filter(|uri| is_preview(uri))
    }
    /// 网络候选图必须是静态图。缩略图与实际上传图使用同样的白底。
    pub fn picture(&self, raw: &[u8], max_bytes: usize, max_side: usize) -> Option<Picture> {
        let size = 1..=max_bytes.min(MAX_RAW_BYTES);
        if !size.contains(&raw.len()) || max_side == 0 || sniff_mime(raw).is_none() {
            return None;
        }
        let args = json!({"op":"picture","max_bytes":max_bytes,"side":max_side});
        let payload = self.run(args, raw).ok()?;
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
    /// 服务器表情多半是透明底的，有的只有白线条，有的只有黑线条，铺中间的灰色都看得清。
    pub async fn emoji_bytes(&self, raw: Vec<u8>, max_side: usize) -> Option<String> {
        self.run_async(&self.images, move |worker| {
            worker.preview(&raw, max_side, 128)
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
