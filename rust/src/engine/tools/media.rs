//! 只保留本频道最近的下载入口。模型只能用当前会话中可见的短编号选择消息。
use super::{
    Meter, Round, RoundTools,
    meter::{Refused, Ticket},
};
use crate::{
    actions::Action,
    config::EngineConfig,
    engine::DispatchGuard,
    files::{self, Parser},
    models::{
        DocBlock, DocSource, FileAttachment, FileText, ImageKind, IncomingMessage, LinkRef, Usage,
    },
    net::Http,
    render::neutralize,
    store::{chat::Conversation, documents::Key},
    textutil::one_line,
    web,
};
use futures_util::future::join_all;
use rusqlite::Result;
use std::collections::{HashMap, HashSet, VecDeque};

// Discord 把太长的消息自动转成附件，没人叫它时也给它看个开头，就像普通的长消息。
const PASTE_NAME: &str = "message.txt";
const PASTE_MAX_BYTES: u64 = 1_000_000;
const MAX_PASTE_PREVIEWS: usize = 3;
const MAX_DOC_IMAGES: usize = 4;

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
    files: Vec<(Key, FileAttachment)>,
    links: Vec<LinkRef>,
    // Some(turn) 表示正文仍在历史里。None 表示确定读不了，只禁止自动重试。
    seen: HashMap<Key, Option<i64>>,
}

impl Recent {
    pub fn has_file(&self, mid: u64) -> bool {
        self.0.iter().any(|e| e.mid == mid && !e.files.is_empty())
    }
    pub fn note(&mut self, m: &mut IncomingMessage) {
        // 编辑和补预览的更新不带收到的时间。没换掉的文件、链接，看过就是看过。
        let old = self
            .0
            .iter()
            .position(|e| e.mid == m.message_id)
            .and_then(|i| self.0.remove(i));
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
        let files = Key::files(m)
            .map(|(key, file)| (key, file.clone()))
            .collect::<Vec<_>>();
        let (time, mut seen) = old.map_or((m.received_at, HashMap::new()), |e| (e.time, e.seen));
        seen.retain(|key, _| {
            files.iter().any(|(k, _)| k == key) || m.links.iter().any(|l| Key::link(&l.url) == *key)
        });
        self.0.push_back(Entry {
            mid: m.message_id,
            author: m.author_id,
            time,
            files,
            links: m.links.clone(),
            seen,
        });
        if self.0.len() > 30 {
            self.0.pop_front();
        }
    }
    pub fn remove(&mut self, ids: &[u64]) {
        self.0.retain(|e| !ids.contains(&e.mid));
    }
    pub fn keep(&mut self, wanted: impl Fn(u64) -> bool) {
        self.0.retain(|e| wanted(e.mid));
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
                    e.seen.insert(*key, id);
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
    images: usize,
    vision: bool,
}
impl Remaining {
    pub fn new(cfg: &EngineConfig, mention: bool, vision: bool) -> Self {
        Self {
            mention,
            files: cfg.max_files_per_round,
            links: if mention { cfg.max_links_per_round } else { 1 },
            chars: cfg.file_round_max_chars,
            images: MAX_DOC_IMAGES,
            vision,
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
    /// 它要看的是文件还是链接，决定结果开头怎么写。
    pub wanted: (bool, bool),
}

impl Plan {
    pub fn needed(&self, r: &Round) -> bool {
        !self.files.is_empty()
            || !self.links.is_empty()
            || r.tools.vision && r.numbered.iter().any(|(_, m)| !m.images.is_empty())
    }
    /// 不用它开口就直接附上的：只要还没看过、也没确定读不了的。
    fn add(&mut self, r: &Round, e: &Entry, anchor: u64) {
        let label = r
            .messages
            .iter()
            .find(|(_, mid)| **mid == e.mid as i64)
            .map_or_else(|| "之前".into(), |(sid, _)| format!("#{sid}"));
        let item = |key, source| Item {
            anchor,
            mid: e.mid,
            label: label.clone(),
            key,
            source,
        };
        if r.tools.files {
            for (key, file) in &e.files {
                if !e.seen.contains_key(key) {
                    self.files
                        .push(item(*key, Source::File(file.clone(), false)));
                }
            }
        }
        if r.tools.links {
            for link in &e.links {
                let key = Key::link(&link.url);
                if !e.seen.contains_key(&key) {
                    self.links.push(item(key, Source::Link(link.clone())));
                }
            }
        }
    }
    pub fn initial(r: &Round) -> Self {
        let mut plan = Self::default();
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
                plan.add(r, e, anchor);
            }
        }
        if r.tools.pastes {
            let mut previews = 0;
            for (sid, m) in &r.numbered {
                if selected.contains(&m.message_id) {
                    continue;
                }
                for (key, file) in Key::files(m) {
                    if file.filename == PASTE_NAME
                        && file.size <= PASTE_MAX_BYTES
                        && previews < MAX_PASTE_PREVIEWS
                    {
                        plan.files.push(Item {
                            anchor: m.message_id,
                            mid: m.message_id,
                            label: format!("#{sid}"),
                            key,
                            source: Source::File(file.clone(), true),
                        });
                        previews += 1;
                    }
                }
            }
        }
        plan
    }
    /// 它自己要看的。看不了的逐个说明原因，免得它以为看过了。
    pub fn requested(r: &Round, web: &web::Web<'_, impl Http>, actions: &[Action]) -> Self {
        let t = &r.tools;
        let mention = t.left.mention;
        let mut plan = Self::default();
        let mut off = (false, false);
        for a in actions {
            let Action::Read { to } = a else { continue };
            let entry = r
                .messages
                .get(&i64::from(*to))
                .and_then(|&mid| t.recent.0.iter().find(|e| e.mid == mid as u64));
            let (mut files, links) = entry.map_or((false, false), |e| {
                (!e.files.is_empty(), !e.links.is_empty())
            });
            if !mention && files {
                plan.notes
                    .push(format!("（#{to} 的文件要有人叫你才能看，这次没看）"));
                files = false;
                if !links {
                    continue;
                }
            }
            let Some(e) = entry.filter(|_| files || links) else {
                plan.notes.push(format!(
                    "（#{to} 里没有能读的文件或链接，或者太久已经拿不到了）"
                ));
                continue;
            };
            plan.wanted.0 |= files;
            plan.wanted.1 |= links;
            let label = format!("#{to}");
            let item = |key, source| Item {
                anchor: e.mid,
                mid: e.mid,
                label: label.clone(),
                key,
                source,
            };
            let seen = |key: &Key| e.seen.get(key).is_some_and(Option::is_some);
            if files && !t.files {
                if !std::mem::replace(&mut off.0, true) {
                    plan.notes
                        .push("（读文件的功能被关掉了，看不了文件）".into());
                }
            } else if files {
                for (key, file) in &e.files {
                    if seen(key) {
                        let name = neutralize(&one_line(&file.filename, 60));
                        plan.notes.push(format!(
                            "（#{to} 的文件「{name}」前面已经给你看过了，往上翻就有）"
                        ));
                    } else {
                        plan.files
                            .push(item(*key, Source::File(file.clone(), false)));
                    }
                }
            }
            if links && !t.links {
                if !std::mem::replace(&mut off.1, true) {
                    plan.notes
                        .push("（打开链接的功能被关掉了，链接只看得到 Discord 的预览）".into());
                }
                continue;
            }
            for link in &e.links {
                let name = neutralize(&one_line(&link_name(link), 40));
                let key = Key::link(&link.url);
                if seen(&key) {
                    plan.notes.push(format!(
                        "（#{to} 的链接「{name}」前面已经给你看过了，往上翻就有）"
                    ));
                } else if !web.readable(&link.url) {
                    plan.notes.push(format!("（#{to} 的链接「{name}」打不开：这里只能打开 X 的推文，别的网站只看得到 Discord 的预览）"));
                } else if !mention && !plan.links.is_empty() {
                    plan.notes.push(format!(
                        "（没人叫你时一次只打开一个链接，#{to} 的「{name}」没打开）"
                    ));
                } else {
                    plan.links.push(item(key, Source::Link(link.clone())));
                }
            }
        }
        plan
    }
}

fn link_name(link: &LinkRef) -> String {
    link.title
        .clone()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| web::site_name(&link.url))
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
            let most = ec.max_files_per_round;
            return (
                skipped(&format!("一次最多读 {most} 个文件，这个没读")),
                false,
            );
        }
        if b.chars < 500 {
            return (skipped("这一轮读的内容已经太多了，这个没读"), false);
        }
        let max = if preview {
            ec.max_chars_per_message
        } else {
            ec.file_max_chars.min(ec.file_round_max_chars)
        }
        .max(1);
        let cap = b.chars.min(max);
        let Some(mut result) = download(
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
        let trimmed = fit_images(&mut result, b, false);
        let partial = preview || result.truncated && cap < max || trimmed;
        (result, partial)
    }

    /// 先占好名额、字数和当天的次数，再去打开。别的频道同时在打开时也不会一起超过上限。
    fn reserve_link(
        &self,
        url: &str,
        b: &mut Remaining,
    ) -> Result<std::result::Result<(Ticket<'_>, usize), FileText>> {
        let ec = self.cfg;
        if b.links == 0 {
            let most = if b.mention { ec.max_links_per_round } else { 1 };
            return Ok(Err(skipped(&format!(
                "一次最多打开 {most} 个链接，这个没打开"
            ))));
        }
        if b.chars < 500 {
            return Ok(Err(skipped("这一轮读的内容已经太多了，这个没打开")));
        }
        let w = &self.web;
        let paid = w.paid_fetch(url);
        let limit = ec.daily_link_limit as u64;
        let free = !paid || w.free_search();
        Ok(
            match self
                .meter
                .begin("link", limit, paid, free, (self.clock)())?
            {
                Ok(ticket) => {
                    let cap = b.chars.min(ec.link_max_chars.max(1));
                    b.chars -= cap;
                    b.links -= 1;
                    Ok((ticket, cap))
                }
                Err(Refused::Limit) => Err(skipped(&format!(
                    "今天这个服务器打开链接的次数用完了（{limit} 个）"
                ))),
                Err(_) => Err(skipped("今天的预算用完了，这个没打开")),
            },
        )
    }

    /// 文件一个一个读，解析很占内存。链接只是等网络，同时打开。
    pub async fn read(
        &self,
        t: &mut RoundTools,
        plan: Plan,
        step: usize,
    ) -> Result<Vec<(u64, DocBlock)>> {
        let mut out = Vec::new();
        let b = &mut t.left;
        let mut note = |item: Item, name: String, result: FileText, partial: bool| {
            t.documents.note(step, &item.label, item.key);
            if !partial
                && !result.transient
                && let Some(e) = t.recent.0.iter_mut().find(|e| e.mid == item.mid)
            {
                e.seen
                    .insert(item.key, result.error.is_empty().then_some(0));
            }
            let source = if matches!(item.source, Source::File(..)) {
                DocSource::File
            } else {
                DocSource::Link
            };
            let block = DocBlock {
                label: item.label,
                filename: name,
                result,
                source,
            };
            out.push((item.anchor, block));
        };
        let live = || self.guard.current(self.meter.store);
        for item in plan.files {
            if !live() {
                break;
            }
            if let Source::File(att, preview) = &item.source {
                let (result, partial) = self.file(att, *preview, b).await;
                let name = att.filename.clone();
                note(item, name, result, partial);
            }
        }
        let mut jobs = Vec::new();
        for item in plan.links {
            let Source::Link(link) = &item.source else {
                continue;
            };
            // 打不开的网页就只看预览。它自己要看的，前面已经说明过了。
            if self.web.readable(&link.url) && live() {
                let slot = self.reserve_link(&link.url, b)?;
                let link = link.clone();
                jobs.push((item, link, slot));
            }
        }
        let vision = b.vision;
        let opened = join_all(jobs.into_iter().map(|(item, link, slot)| async move {
            let name = link_name(&link);
            let (ticket, cap) = match slot {
                Ok(slot) => slot,
                Err(result) => return Ok((item, name, result, None)),
            };
            let side = (vision && !link.preview_image).then_some(self.cfg.image_max_side);
            let got = self
                .web
                .metered(ticket.paid.clone())
                .read(&link.url, cap, side, ticket.pay)
                .await;
            let ok = got.result.error.is_empty();
            ticket.finish(ok, got.paid, Usage::default(), (self.clock)())?;
            let name = if got.title.is_empty() {
                name
            } else {
                got.title
            };
            Result::<_>::Ok((item, name, got.result, Some(cap)))
        }))
        .await;
        for done in opened {
            let (item, name, mut result, cap) = done?;
            let mut partial = false;
            if let Some(cap) = cap {
                // 先按上限占的字数，没用完的还回去。
                b.chars += cap.saturating_sub(result.text.chars().count());
                let trimmed = fit_images(&mut result, b, true);
                partial = result.truncated && cap < self.cfg.link_max_chars.max(1) || trimmed;
            }
            note(item, name, result, partial);
        }
        Ok(out)
    }
}

/// 返回是不是因为这一轮图太多，少附了几张。
fn fit_images(result: &mut FileText, b: &mut Remaining, link: bool) -> bool {
    if result.images.is_empty() {
        return false;
    }
    let (what, unit) = if link {
        ("图", "张")
    } else {
        ("页面图", "页")
    };
    let total = result.images.len();
    let keep = if b.vision { b.images.min(total) } else { 0 };
    result.images.truncate(keep);
    b.images -= keep;
    let note = if !b.vision {
        format!("看图功能关着，没附{what}")
    } else if keep == total {
        return false;
    } else if keep > 0 {
        format!("这一轮图太多，只附了 {keep} {unit}")
    } else {
        format!("这一轮图太多，{what}没附上")
    };
    if !result.detail.is_empty() {
        result.detail.push('；');
    }
    result.detail.push_str(&note);
    b.vision
}

/// 先看群友发的图、贴图，从最近的开始，名额还有剩才看链接预览的图。
/// 还剩几个名额就同时下载几张，没下成的不占名额，再拿后面的补。
pub(super) async fn images(
    numbered: &[(i32, IncomingMessage)],
    guard: &DispatchGuard,
    parser: &Parser,
    ec: &EngineConfig,
) -> Vec<(u64, (String, String))> {
    let mut queue = VecDeque::new();
    for preview in [false, true] {
        for (_, m) in numbered.iter().rev() {
            for att in &m.images {
                if (att.kind == ImageKind::Preview) == preview {
                    queue.push_back((m, att));
                }
            }
        }
    }
    let mut left = ec.max_images_per_round;
    let mut out = Vec::new();
    while left > 0 && !queue.is_empty() && guard.live() {
        let wave: Vec<_> = queue.drain(..left.min(queue.len())).collect();
        let loaded = join_all(wave.iter().map(|(m, att)| {
            let side = if m.trigger {
                ec.image_max_side
            } else {
                ec.low_detail_max_side
            };
            download(guard, parser.image(att, files::MAX_RAW_BYTES, side))
        }))
        .await;
        for ((m, _), uri) in wave.into_iter().zip(loaded) {
            if let Some(Some(uri)) = uri {
                let detail = if m.trigger { "auto" } else { "low" };
                out.push((m.message_id, (uri, detail.into())));
                left -= 1;
            }
        }
    }
    out
}
