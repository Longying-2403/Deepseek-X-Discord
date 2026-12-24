//! 只保留本频道最近的下载入口。模型只能用当前会话中可见的短编号选择消息。
use super::{Meter, Round, RoundTools};
use crate::{
    actions::Action,
    config::EngineConfig,
    engine::DispatchGuard,
    files::{self, Parser},
    models::{
        DocBlock, DocSource, FileAttachment, FileText, ImageKind, IncomingMessage, LinkRef, Usage,
    },
    net::Http,
    render::RoundOptions,
    store::chat::Conversation,
    web,
};
use rusqlite::Result;
use std::collections::{HashMap, HashSet, VecDeque};

/// 下载可能先等连接池、再跟随重定向。撤回后不再轮询这些不计费的读操作。
/// 收费 API 仍需等已提交的请求返回，由工具账本按实际结果结算。
pub(super) async fn download<T>(guard: &DispatchGuard, work: impl Future<Output = T>) -> Option<T> {
    let mut work = std::pin::pin!(work);
    std::future::poll_fn(|cx| {
        if guard.live() {
            work.as_mut().poll(cx).map(Some)
        } else {
            std::task::Poll::Ready(None)
        }
    })
    .await
}

#[derive(Clone, Default)]
pub(in crate::engine) struct Recent(VecDeque<Entry>);

#[derive(Clone)]
struct Entry {
    mid: u64,
    author: u64,
    time: f64,
    files: Vec<FileAttachment>,
    links: Vec<LinkRef>,
    // Some(turn) 表示正文仍在历史里。None 表示确定读不了，只禁止自动重试。
    seen: HashMap<Key, Option<i64>>,
}
#[derive(Clone, PartialEq, Eq, Hash)]
enum Key {
    File(String, u64),
    Link(String),
}

impl Recent {
    pub fn note(&mut self, m: &mut IncomingMessage) {
        self.remove(&[m.message_id]);
        if !m.links_parsed && m.links.is_empty() {
            m.links = web::find_urls(&m.text, web::MAX_LINKS_PER_MESSAGE)
                .into_iter()
                .map(|url| LinkRef {
                    url,
                    ..Default::default()
                })
                .collect();
        }
        if m.files.is_empty() && m.links.is_empty() {
            return;
        }
        self.0.push_back(Entry {
            mid: m.message_id,
            author: m.author_id,
            time: m.received_at,
            files: m.files.clone(),
            links: m.links.clone(),
            seen: Default::default(),
        });
        if self.0.len() > 30 {
            self.0.pop_front();
        }
    }
    pub fn remove(&mut self, ids: &[u64]) {
        self.0.retain(|e| !ids.contains(&e.mid));
    }
    pub(super) fn snapshot(&self, conv: &Conversation) -> Self {
        let mut copy = self.clone();
        for e in &mut copy.0 {
            e.seen
                .retain(|_, id| id.is_none_or(|n| conv.turns.iter().any(|t| t.id == n)));
        }
        copy
    }
    pub fn commit(&mut self, t: &RoundTools, conv: &Conversation) {
        let Some(turn) = conv.turns.first() else {
            return;
        };
        for e in &mut self.0 {
            if let Some(read) = t.recent.0.iter().find(|old| old.mid == e.mid) {
                for (key, id) in &read.seen {
                    let id = if *id == Some(0) { Some(turn.id) } else { *id };
                    e.seen.insert(key.clone(), id);
                }
            }
        }
    }
}

#[derive(Default)]
pub(super) struct Remaining {
    pub mention: bool,
    files: usize,
    links: usize,
    chars: usize,
    pages: usize,
}
impl Remaining {
    pub fn new(cfg: &EngineConfig, mention: bool, vision: bool) -> Self {
        Self {
            mention,
            files: cfg.max_files_per_round,
            links: if mention { cfg.max_links_per_round } else { 1 },
            chars: cfg.file_round_max_chars,
            pages: if vision { 4 } else { 0 },
        }
    }
}

struct Item {
    anchor: u64,
    mid: u64,
    label: String,
    key: Key,
    source: Source,
}
enum Source {
    File(FileAttachment, bool),
    Link(LinkRef),
}

#[derive(Default)]
pub(super) struct Plan {
    files: Vec<Item>,
    links: Vec<Item>,
    pub notes: Vec<String>,
}

impl Plan {
    pub fn needed(&self, r: &Round) -> bool {
        !self.files.is_empty()
            || !self.links.is_empty()
            || r.tools.vision
                && r.tools.left.mention
                && r.numbered.iter().any(|(_, m)| !m.images.is_empty())
    }
    fn add(&mut self, r: &Round, e: &Entry, anchor: u64, explicit: bool) {
        let label = r
            .messages
            .iter()
            .find(|(_, mid)| **mid == e.mid as i64)
            .map_or_else(|| "之前".into(), |(sid, _)| format!("#{sid}"));
        let t = &r.tools;
        let mut skip = |key: &Key| {
            if let Some(mark) = e.seen.get(key)
                && (!explicit || mark.is_some())
            {
                if explicit {
                    self.notes
                        .push(format!("（{label} 的内容前面已经给你看过了，往上翻就有）"));
                }
                true
            } else {
                false
            }
        };
        if t.files {
            for file in &e.files {
                let key = Key::File(file.filename.clone(), file.size);
                if !skip(&key) {
                    self.files.push(Item {
                        anchor,
                        mid: e.mid,
                        label: label.clone(),
                        key,
                        source: Source::File(file.clone(), false),
                    });
                }
            }
        }
        if t.links {
            for link in &e.links {
                let key = Key::Link(link.url.clone());
                if !skip(&key) {
                    self.links.push(Item {
                        anchor,
                        mid: e.mid,
                        label: label.clone(),
                        key,
                        source: Source::Link(link.clone()),
                    });
                }
            }
        } else if explicit && !e.links.is_empty() {
            self.notes.push("（打开链接的功能被关掉了）".into());
        }
        if !t.files && explicit && !e.files.is_empty() {
            self.notes.push(format!("（这次不能读 {label} 的文件）"));
        }
    }
    pub fn initial(r: &Round) -> Self {
        let mut plan = Self::default();
        if !r.tools.left.mention || (!r.tools.links && !r.tools.files) {
            return plan;
        }
        let entries = &r.tools.recent.0;
        let mut selected = HashSet::new();
        let shown = r
            .numbered
            .iter()
            .map(|(_, m)| m.message_id)
            .collect::<HashSet<_>>();
        for (_, m) in r.numbered.iter().filter(|(_, m)| m.trigger) {
            let ids = [Some(m.message_id), m.reply_to_id].into_iter().flatten();
            let recent = entries.iter().rev().filter(|e| {
                e.author == m.author_id && (0. ..=120.).contains(&(m.received_at - e.time))
            });
            for e in ids
                .filter_map(|id| entries.iter().find(|e| e.mid == id))
                .chain(recent)
            {
                if !r.messages.values().any(|&mid| mid == e.mid as i64) || !selected.insert(e.mid) {
                    continue;
                }
                let anchor = if shown.contains(&e.mid) {
                    e.mid
                } else {
                    m.message_id
                };
                plan.add(r, e, anchor, false);
            }
        }
        if r.tools.files {
            let mut previews = 0;
            for (sid, m) in &r.numbered {
                if selected.contains(&m.message_id) {
                    continue;
                }
                for file in &m.files {
                    if file.filename == "message.txt" && file.size <= 1024 * 1024 && previews < 3 {
                        plan.files.push(Item {
                            anchor: m.message_id,
                            mid: m.message_id,
                            label: format!("#{sid}"),
                            key: Key::File(file.filename.clone(), file.size),
                            source: Source::File(file.clone(), true),
                        });
                        previews += 1;
                    }
                }
            }
        }
        plan
    }
    pub fn requested(r: &Round, actions: &[Action]) -> Self {
        let mut plan = Self::default();
        for a in actions {
            let Action::Read { to } = a else { continue };
            if let Some(&mid) = r.messages.get(&i64::from(*to))
                && let Some(e) = r.tools.recent.0.iter().find(|e| e.mid == mid as u64)
            {
                plan.add(r, e, e.mid, true);
            } else {
                plan.notes.push(format!(
                    "（#{to} 里没有能读的文件或链接，或者太久已经拿不到了）"
                ));
            }
        }
        plan
    }
}

fn skipped(error: &str) -> FileText {
    FileText {
        error: error.into(),
        transient: true,
        ..Default::default()
    }
}

pub(super) struct Reader<'a, 's, H: Http> {
    pub parser: &'a Parser,
    pub web: web::Web<'a, H>,
    pub guard: &'a DispatchGuard,
    pub meter: &'a Meter<'s>,
    pub cfg: &'a EngineConfig,
    pub clock: &'a dyn Fn() -> f64,
}
impl<H: Http> Reader<'_, '_, H> {
    async fn file(
        &self,
        att: &FileAttachment,
        preview: bool,
        b: &mut Remaining,
    ) -> (FileText, bool) {
        let ec = self.cfg;
        if let Some(result) = files::precheck(att, ec.file_max_bytes) {
            return (result, false);
        }
        if !preview && b.files == 0 {
            return (skipped("这一轮读的文件已经太多了"), false);
        }
        if b.chars < 500 {
            return (skipped("这一轮读的内容已经太多了"), false);
        }
        let max = if preview {
            ec.max_chars_per_message
        } else {
            ec.file_max_chars.min(ec.file_round_max_chars)
        }
        .max(1);
        let cap = b.chars.min(max);
        let Some(result) = download(
            self.guard,
            self.parser.attachment(att, ec.file_max_bytes, cap),
        )
        .await
        else {
            return (skipped("本轮授权已失效"), false);
        };
        if !preview && result.error.is_empty() {
            b.files -= 1;
        }
        b.chars = b.chars.saturating_sub(result.text.chars().count());
        let partial = preview || result.truncated && cap < max;
        (result, partial)
    }
    async fn link(&self, link: &LinkRef, b: &mut Remaining) -> Result<(String, FileText, bool)> {
        let url = &link.url;
        let name = link
            .title
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| web::site_name(url));
        let w = &self.web;
        if !w.readable(url) {
            return Ok((name, skipped("这里只能看到链接预览"), false));
        }
        if b.links == 0 || b.chars < 500 {
            return Ok((name, skipped("这一轮打开的链接或内容太多了"), false));
        }
        let paid = w.paid_fetch(url);
        let Some(ticket) = self.meter.begin(
            "link",
            self.cfg.daily_link_limit as u64,
            paid,
            !paid || w.free_search(),
            (self.clock)(),
        )?
        else {
            return Ok((name, skipped("今天的链接次数或预算已用完"), false));
        };
        let max = self.cfg.link_max_chars.max(1);
        let cap = b.chars.min(max);
        b.links -= 1;
        let side = (b.pages > 0 && !link.preview_image).then_some(self.cfg.image_max_side);
        let got = w
            .metered(ticket.paid.clone())
            .read(url, cap, side, ticket.pay)
            .await;
        ticket.finish(
            got.result.error.is_empty(),
            got.paid,
            Usage::default(),
            (self.clock)(),
        )?;
        b.chars = b.chars.saturating_sub(got.result.text.chars().count());
        let partial = got.result.truncated && cap < max;
        Ok((
            if got.title.is_empty() {
                name
            } else {
                got.title
            },
            got.result,
            partial,
        ))
    }
    pub async fn read(&self, t: &mut RoundTools, plan: Plan) -> Result<Vec<(u64, DocBlock)>> {
        let mut out = Vec::new();
        let b = &mut t.left;
        for item in plan.files.into_iter().chain(plan.links) {
            if !self.guard.current(self.meter.store) {
                break;
            }
            let (source, name, mut result, partial) = match item.source {
                Source::File(att, preview) => {
                    let (res, partial) = self.file(&att, preview, b).await;
                    (DocSource::File, att.filename, res, partial)
                }
                Source::Link(link) => {
                    let (name, res, partial) = self.link(&link, b).await?;
                    (DocSource::Link, name, res, partial)
                }
            };
            let trimmed = result.images.len() > b.pages;
            if trimmed {
                result.images.truncate(b.pages);
                result.detail.push_str("（部分页面图片未附上）");
            }
            b.pages -= result.images.len();
            if !partial
                && !(trimmed && t.vision)
                && !result.transient
                && let Some(e) = t.recent.0.iter_mut().find(|e| e.mid == item.mid)
            {
                e.seen
                    .insert(item.key, result.error.is_empty().then_some(0));
            }
            out.push((
                item.anchor,
                DocBlock {
                    label: item.label,
                    filename: name,
                    result,
                    source,
                },
            ));
        }
        Ok(out)
    }
}

pub(super) async fn images(r: &Round, opts: &mut RoundOptions, parser: &Parser, ec: &EngineConfig) {
    if !r.tools.vision || !r.tools.left.mention {
        return;
    }
    let mut left = ec.max_images_per_round;
    let guard = r.lease.guard();
    for preview in [false, true] {
        for (_, m) in r.numbered.iter().rev() {
            for att in &m.images {
                if left == 0 || !guard.live() {
                    return;
                }
                if (att.kind == ImageKind::Preview) != preview {
                    continue;
                }
                let (side, detail) = if m.trigger {
                    (ec.image_max_side, "auto")
                } else {
                    (ec.low_detail_max_side, "low")
                };
                if let Some(Some(uri)) =
                    download(&guard, parser.image(att, files::MAX_RAW_BYTES, side)).await
                {
                    opts.images
                        .entry(m.message_id)
                        .or_default()
                        .push((uri, detail.into()));
                    left -= 1;
                }
            }
        }
    }
}
