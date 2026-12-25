//! 只有启用共享且有当前可见性信息的频道才可查询。私信永远不可作为翻记录的来源。
use super::{
    Engine,
    channel::{Channel, sql_id},
    memory,
    privacy::{Quote, Revision},
    round::Round,
    sync::SyncContext,
};
use crate::{
    actions::Action,
    models::{ChannelPlace, ChatMessage, IncomingMessage, Role},
    prompts::*,
    render::{
        neutralize, neutralize_record, numbered_history, render_channel_list, render_recall,
        render_who,
    },
    settings::{Context, Scope},
    store::sources::{Fragments, Message},
    textutil::{one_line, quote_tokens},
};
use rusqlite::{Error, Result};
use serde_json::Value;
use std::{
    collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque},
    rc::Rc,
};

#[derive(Default)]
pub(super) struct Shared {
    pub sources: Vec<Revision>,
    pub quotes: Vec<Quote>,
    // 第 0 条是提问，其余依次对应本轮工具结果。
    pub attached: BTreeMap<usize, Fragments>,
    pub people: Vec<(Revision, Vec<String>)>,
    pub lines: Vec<String>,
    // 不计时间戳和临时私信摘录，公开摘录之前的本地备注占用的字节数。
    local_bytes: usize,
    pub dm_context: String,
    dm_window: Option<Revision>,
    pub marks: BTreeMap<u64, u64>,
    pub listed: Option<Vec<String>>,
}

impl Shared {
    pub fn append_to(&mut self, context: &mut Vec<String>) {
        self.local_bytes = context.iter().map(|line| line.len() + 1).sum();
        // 保存时首行是时间戳，临时私信摘录已移除。用户续行即使逐字相同也不属于共享块。
        if let Some(parts) = self.attached.get_mut(&0) {
            let start = 1 + context.iter().map(|s| s.split('\n').count()).sum::<usize>();
            parts.locate(start, self.lines.iter().map(String::as_str));
        }
        if let Some(dm) = self.dm_context.strip_suffix('\n') {
            context.insert(0, dm.to_owned());
        }
        context.extend(self.lines.iter().cloned());
    }

    // 私信近况只给点名的这一轮使用。正文和图文混排的首个文本块都从时间戳开始。
    // 按插入位置核对原文，避免误删用户自己写下的同名内容。格式异常时中止保存。
    pub fn strip_context(&mut self, content: &mut Value, withdrawn: bool) -> Result<()> {
        if self.dm_context.is_empty() && (!withdrawn || self.lines.is_empty()) {
            return Ok(());
        }
        let first = match content {
            Value::Array(parts) => parts.first_mut().and_then(|p| p.get_mut("text")),
            _ => Some(content),
        };
        let Some(Value::String(text)) = first else {
            return Err(Error::InvalidQuery);
        };
        let start = text.find('\n').ok_or(Error::InvalidQuery)? + 1;
        if !text[start..].starts_with(&self.dm_context) {
            return Err(Error::InvalidQuery);
        }
        text.replace_range(start..start + self.dm_context.len(), "");
        if withdrawn && !self.lines.is_empty() {
            // 只撤下这次附带的共享块，保留频道备注、记忆和用户自己发的图文。
            let start = start + self.local_bytes;
            let block = format!("{}\n", self.lines.join("\n"));
            if !text.get(start..).is_some_and(|s| s.starts_with(&block)) {
                return Err(Error::InvalidQuery);
            }
            text.replace_range(start..start + block.len(), "");
            self.marks.clear();
            self.listed = None;
        }
        Ok(())
    }
}

struct Interaction {
    channel: u64,
    mid: u64,
    seq: u64,
    at: f64,
    source: Source,
    // 回复在真正发出前已经进入近期摘录。异地原话撤回后，摘录也不能再被带到其他频道。
    sources: Vec<Revision>,
    quotes: Rc<Vec<Quote>>,
}

impl Interaction {
    fn withdrawn(&self) -> bool {
        let leaks = |lines: &[String]| {
            lines.split_first().is_some_and(|(asked, said)| {
                said.iter()
                    .any(|text| Quote::leaked(&self.quotes, text, asked))
            })
        };
        !self.sources.iter().all(Revision::live)
            || matches!(&self.source, Source::Channel(lines) if leaks(lines))
    }

    /// C 看到 A 的回答时，也要跟踪回答里引用的 B 的消息，直到 C 真正发出为止。
    /// 只传递进入摘录的回答实际用过的引用，不把 B 的原文额外拼进 C 的请求。
    fn inherit_quotes(&self, lines: &[String], shared: &mut Shared, start: usize) {
        let Some((asked, replies)) = lines.split_first() else {
            return;
        };
        let mut cited = false;
        for (index, reply) in replies.iter().enumerate() {
            for quote in Quote::references(&self.quotes, reply, asked) {
                cited = true;
                shared
                    .attached
                    .entry(0)
                    .or_default()
                    .add(&shared.lines[start + index + 1], quote.source);
                if !shared.quotes.contains(quote) {
                    shared.quotes.push(quote.clone());
                }
            }
        }
        if cited {
            for source in &self.sources {
                if !shared.sources.contains(source) {
                    shared.sources.push(source.clone());
                }
            }
        }
    }
}

enum Source {
    Channel(Vec<String>),
    // 只缓存本人的原话。敏感记忆在引用时可能已经更新，必须先检查完整原文再截短。
    Dm(String),
}

#[derive(Default)]
pub(super) struct Recent {
    seq: u64,
    by_user: HashMap<(u64, u64), VecDeque<Interaction>>,
}

impl Recent {
    fn retain(&mut self, mut f: impl FnMut(u64, &Interaction) -> bool) {
        self.by_user.retain(|&(_, uid), entries| {
            entries.retain(|i| f(uid, i));
            !entries.is_empty()
        });
    }
    pub fn remove_channel(&mut self, id: u64) {
        self.retain(|_, i| i.channel != id);
    }
    pub fn remove(&mut self, id: u64, ids: &[u64]) -> bool {
        let mut removed = false;
        self.retain(|_, i| {
            let hit = i.channel == id && ids.contains(&i.mid);
            removed |= hit;
            !hit
        });
        removed
    }
    pub fn forget_dm(&mut self, user: u64) {
        self.retain(|uid, i| uid != user || !matches!(i.source, Source::Dm(_)));
    }
    pub fn prune(&mut self, at: f64, hours: f64) {
        self.retain(|_, i| at - i.at <= hours * 3600.);
    }
    pub fn remember(&mut self, r: &Round, actions: &[Action], at: f64) {
        for (sid, m) in &r.numbered {
            if m.is_bot || m.moved_dm {
                continue;
            }
            let mut replies = Vec::new();
            for a in actions {
                if let Action::Reply { target, messages } = a
                    && target.to.or_else(|| r.targets.last().copied()) == Some(*sid)
                {
                    // 正在打字的内容尚未送达。不要让私信原文从近期对话缓存流向其他频道。
                    replies.extend(messages.iter().filter(|text| {
                        !r.lease
                            .people
                            .iter()
                            .any(|(_, private)| memory::quotes_dm(text, private))
                    }));
                }
            }
            if replies.is_empty() && !m.trigger {
                continue;
            }
            let source = if m.private {
                let text = authored(m);
                if text.trim().is_empty() {
                    continue;
                }
                Source::Dm(text.to_owned())
            } else {
                let said = if m.text.trim().is_empty() {
                    "（发了图片或文件）".to_owned()
                } else {
                    one_line(&m.text, 150)
                };
                let mut lines = vec![format!("{}：{said}", one_line(&m.author_name, 32))];
                lines.extend(
                    replies
                        .into_iter()
                        .take(3)
                        .map(|v| format!("你：{}", one_line(v, 150))),
                );
                Source::Channel(lines)
            };
            self.seq += 1;
            let entries = self.by_user.entry((m.guild_id, m.author_id)).or_default();
            if entries.len() >= 3 {
                entries.pop_front();
            }
            entries.push_back(Interaction {
                channel: m.channel_id,
                mid: m.message_id,
                seq: self.seq,
                at,
                source,
                sources: r.lease.sources.clone(),
                quotes: Rc::clone(&r.lease.quotes),
            });
        }
    }
}

fn authored(m: &IncomingMessage) -> &str {
    m.authored_text.as_deref().unwrap_or(&m.text)
}

fn secret(text: &str) -> bool {
    const TERMS: &[&str] = &[
        "保密",
        "秘密",
        "别告诉",
        "不要告诉",
        "别说出去",
        "不要说出去",
        "别跟别人说",
        "不要跟别人说",
        "别让别人知道",
        "不要让别人知道",
        "别在群里说",
        "不要在群里说",
        "别在群里提",
        "不要在群里提",
        "私下",
    ];
    let normalized = quote_tokens(text).concat();
    TERMS.iter().any(|t| normalized.contains(t))
}

fn ago(delta: f64) -> String {
    if delta < 120. {
        "刚才".into()
    } else if delta < 3600. {
        format!("{} 分钟前", (delta / 60.) as i64)
    } else {
        format!("{:.0} 小时前", delta / 3600.)
    }
}

/// 每个频道记住最近多少个说过话的人，按名字 @ 人、设提醒时用。
const PEOPLE_KEEP: usize = 300;

impl Engine<'_> {
    fn dm_recents_enabled(&self, guild: u64) -> bool {
        let ctx = Context {
            guild_id: Some(guild),
            ..Default::default()
        };
        self.cfg.engine.share_recent_hours > 0.
            && ["dm", "dm_memory"]
                .iter()
                .all(|key| self.settings.get(key, ctx).is_some_and(|v| v == true))
    }

    pub(super) fn forget_dm_recents(&mut self, user: u64, channel: u64) {
        self.recent.forget_dm(user);
        self.sources.invalidate(channel);
    }

    pub(super) fn check_confidentiality(&mut self, msg: &IncomingMessage) {
        // 用户要求保密时立刻撤销仍在排队的摘录，无须等私信合并窗口或模型答复。
        if msg.private && secret(authored(msg)) {
            self.forget_dm_recents(msg.author_id, msg.channel_id);
        }
    }

    pub(super) fn remember_recent(&mut self, r: &Round, actions: &[Action], at: f64) {
        let room = r.lease.room;
        // 私信回答在途时用户可能又要求保密。允许正常完成私聊，但不重新登记此前的原文。
        if room.dm.is_some() && !r.shared.dm_window.as_ref().is_some_and(|v| v.live()) {
            return;
        }
        if let Some(user) = room.dm
            && (!self.dm_recents_enabled(room.guild)
                || r.numbered.iter().any(|(_, m)| secret(authored(m)))
                || actions.iter().any(|a| matches!(a, Action::Reply { messages, .. } if messages.iter().any(|v| secret(v)))))
        {
            self.forget_dm_recents(user, room.id);
            return;
        }
        self.recent.remember(r, actions, at);
    }

    fn guilds(&self, guild: u64) -> Result<Vec<u64>> {
        let mut out = vec![guild];
        if let Some(group) = self.store.group_of(guild as i64)? {
            out.extend(
                self.store
                    .group_members(group)?
                    .into_iter()
                    .map(|g| g as u64)
                    .filter(|&g| g != guild),
            );
        }
        Ok(out)
    }
    /// 能按名字找到的人：最近在这个频道说过话的，其次是有人设卡的。重启以后也认得。
    /// 和别的服务器的频道连通时不看人设卡：写的名字多半是那边的人，这里同名的人会被认错。
    pub(crate) fn known_people(&self, channel: u64) -> Result<Vec<(u64, String)>> {
        let Some(room) = self.channels.get(&channel).map(|st| st.room) else {
            return Ok(Vec::new());
        };
        let cid = sql_id(channel)?;
        let key = self.store.conversation_key(cid)?;
        let mut out = self
            .store
            .recent_authors(key, PEOPLE_KEEP, (key < 0).then_some(cid))?;
        let guild = sql_id(room.guild)?;
        if let Some(cards) = self.cards
            && room.dm.is_none()
            && !self.sync_context(room)?.foreign
        {
            let taken: HashSet<_> = out.iter().map(|(_, name)| one_line(name, 32)).collect();
            let scope = memory::card_scope(self.store, Some(cards), guild)?;
            let owners = if scope == guild {
                cards.owners(scope)?
            } else {
                cards.owners_seen(scope, guild)?
            };
            out.extend(
                owners
                    .into_iter()
                    .filter(|(_, name)| !taken.contains(&one_line(name, 32))),
            );
        }
        Ok(out
            .into_iter()
            .filter_map(|(uid, name)| Some((u64::try_from(uid).ok()?, name)))
            .collect())
    }

    fn display(&self, place: &ChannelPlace) -> String {
        let n = neutralize(&one_line(&place.name, 40));
        match place.parent_id {
            None => format!("#{n}"),
            Some(id) => {
                let parent = self
                    .places
                    .get(&id)
                    .map(|(p, _)| format!("（在 #{}）", neutralize(&one_line(&p.name, 30))))
                    .unwrap_or_default();
                format!("帖子「{n}」{parent}")
            }
        }
    }
    fn source_name(&self, cid: u64, guild: u64) -> String {
        let (p, name) = &self.places[&cid];
        let mut s = self.display(p);
        if p.guild_id != guild {
            s.push_str(&format!(
                "（「{}」服务器）",
                neutralize(&one_line(name, 40))
            ));
        }
        s
    }
    pub fn shares_out(&self, cid: u64) -> bool {
        let Some((p, _)) = self.places.get(&cid) else {
            return false;
        };
        if p.dm {
            return false;
        }
        let c = Context {
            guild_id: Some(p.guild_id),
            channel_id: Some(cid),
            parent_id: p.parent_id,
            category_id: p.category_id,
        };
        let enabled = |key| self.settings.get(key, c).and_then(Value::as_bool) == Some(true);
        if !enabled("enabled") || !enabled("share_memory") {
            return false;
        }
        if p.public && !p.private_thread {
            return true;
        }
        match self.settings.origin("share_memory", c) {
            Some(Scope::Channel(id)) => id == cid || !p.private_thread && p.parent_id == Some(id),
            _ => false,
        }
    }
    pub fn shared_sources(&self, guild: u64, channel: u64) -> Result<Vec<u64>> {
        let mut out = Vec::new();
        let sync = self.store.conversation_key(channel as i64)?;
        let linked = self.store.sync_members(sync)?;
        for g in self.guilds(guild)? {
            let mut here = Vec::new();
            for cid in self.store.conversation_channels(g as i64)? {
                if cid <= 0 || cid == channel as i64 || linked.contains(&cid) {
                    continue;
                }
                let id = cid as u64;
                if let Some((p, _)) = self.places.get(&id)
                    && p.guild_id == g
                    && self.shares_out(id)
                    && self.store.connection().query_row(
                        "SELECT NOT EXISTS(SELECT 1 FROM dm_homes WHERE channel_id=?)",
                        [cid],
                        |r| r.get::<_, bool>(0),
                    )?
                {
                    here.push((p.parent_id.is_some(), p.name.as_str(), id));
                }
            }
            here.sort_unstable();
            out.extend(here.into_iter().map(|(_, _, id)| id));
        }
        Ok(out)
    }

    pub(super) fn shared_context(
        &self,
        st: &Channel,
        sync: &SyncContext,
        numbered: &[(i32, IncomingMessage)],
        now: f64,
    ) -> Result<Shared> {
        let r = st.room;
        let view = self.settings.view(r.context());
        let mut s = Shared {
            dm_window: r.dm.map(|_| self.watch_source(r.id, r.context())),
            ..Default::default()
        };
        let sharing = view.get("share_memory").and_then(Value::as_bool) == Some(true);
        let sources = if sharing {
            self.shared_sources(r.guild, r.id)?
        } else {
            vec![]
        };
        if sharing {
            let names = sources
                .iter()
                .take(self.cfg.engine.share_list_limit)
                .map(|&cid| self.source_name(cid, r.guild))
                .collect::<Vec<_>>();
            if st.listed.as_ref() != Some(&names) {
                s.lines
                    .extend(render_channel_list(&names, sources.len() - names.len()));
                s.listed = Some(names);
            }
        }
        let guilds = self.guilds(r.guild)?;
        let cross_enabled = |g| {
            self.settings
                .get(
                    "cross_server",
                    Context {
                        guild_id: Some(g),
                        ..Default::default()
                    },
                )
                .and_then(Value::as_bool)
                == Some(true)
        };
        let mut cross = view.get("cross_server").and_then(Value::as_bool) == Some(true);
        for &cid in &sync.members {
            cross &= self
                .store
                .sync_place(cid)?
                .is_some_and(|(g, _)| cross_enabled(g as u64));
        }
        for (_, m) in numbered.iter().filter(|(_, m)| m.trigger && !m.is_bot) {
            if s.marks.contains_key(&m.author_id) {
                continue;
            }
            let since = st.digests.get(&m.author_id).copied().unwrap_or_default();
            let mut fresh = vec![];
            let mut dm_check = None;
            for (&(g, user), entries) in &self.recent.by_user {
                if user != m.author_id {
                    continue;
                }
                for item in entries {
                    if item.seq <= since
                        || item.channel == r.id
                        || sync.members.contains(&(item.channel as i64))
                        || now - item.at > self.cfg.engine.share_recent_hours * 3600.
                        || item.withdrawn()
                    {
                        continue;
                    }
                    let local = guilds.contains(&g);
                    match &item.source {
                        Source::Dm(text) => {
                            // 私信只绑定到 dm_homes，不登记到可翻记录的服务器频道列表。
                            // 同一组按本服处理，跨服开关不可放宽这一限制，连通频道也不带。
                            if !local
                                || r.dm.is_some()
                                || sync.origin.is_some()
                                || !self.dm_recents_enabled(r.guild)
                                || !self.dm_recents_enabled(g)
                                || self
                                    .places
                                    .get(&item.channel)
                                    .is_some_and(|(p, _)| !p.dm || p.guild_id != g)
                            {
                                continue;
                            }
                            if dm_check.is_none() {
                                let home = self.store.dm_home(user as i64)?;
                                let secrets = self
                                    .memory
                                    .map(|db| db.dm_entries(user as i64))
                                    .transpose()?
                                    .unwrap_or_default()
                                    .into_iter()
                                    .filter(|v| v.sensitive)
                                    .map(|v| v.text)
                                    .collect::<Vec<_>>();
                                dm_check = Some((home, secrets));
                            }
                            let (home, secrets) = dm_check.as_ref().unwrap();
                            if *home != Some((g as i64, Some(item.channel as i64)))
                                || memory::quotes_dm(text, secrets)
                            {
                                continue;
                            }
                        }
                        Source::Channel(lines) => {
                            let Some((p, _)) = self.places.get(&item.channel) else {
                                continue;
                            };
                            if p.guild_id != g || p.dm {
                                continue;
                            }
                            if !sources.contains(&item.channel) {
                                if !p.public || p.private_thread {
                                    continue;
                                }
                                if !(local && r.dm.is_some())
                                    && (!cross
                                        || g == r.guild
                                        || !cross_enabled(g)
                                        || lines.iter().any(|line| secret(line)))
                                {
                                    continue;
                                }
                            }
                        }
                    }
                    fresh.push(item);
                }
            }
            fresh.sort_unstable_by_key(|i| i.seq);
            if let Some(i) = fresh.last() {
                s.marks.insert(m.author_id, i.seq);
            }
            for i in fresh.iter().skip(fresh.len().saturating_sub(2)) {
                let from = match self.places.get(&i.channel) {
                    Some((p, _)) if !p.dm => {
                        super::channel::Room::from_place(i.channel, p).context()
                    }
                    _ => Context {
                        guild_id: self
                            .recent
                            .by_user
                            .iter()
                            .find(|(_, all)| all.iter().any(|v| v.seq == i.seq))
                            .map(|(&(g, _), _)| g),
                        ..Default::default()
                    },
                };
                let source = self.watch_source(i.channel, from);
                if !s.sources.contains(&source) {
                    s.sources.push(source);
                }
                let kept = self.sources.watch_message(i.channel, i.mid);
                let name = neutralize(&one_line(&m.author_name, 32));
                let age = ago(now - i.at);
                let lines = match &i.source {
                    Source::Dm(text) => {
                        // 私信里的话要带到群里，本人删了就和撤回私信记忆一样处理。
                        s.people.push((kept, vec![one_line(text, 150)]));
                        let said = neutralize_record(&one_line(text, 150));
                        s.dm_context.push_str(&format!(
                            "（{name} {age}在私信里跟你聊过：\n  {name}：{said}）\n"
                        ));
                        continue;
                    }
                    Source::Channel(lines) => lines,
                };
                let direct = Quote::new((i.channel, i.mid), kept, &lines[0]);
                let (p, server) = &self.places[&i.channel];
                let place = if p.guild_id != r.guild {
                    format!(
                        "「{}」服务器的 {} ",
                        neutralize(&one_line(server, 40)),
                        self.display(p)
                    )
                } else {
                    format!(" {} ", self.display(p))
                };
                s.lines.push(format!("（{name} {age}在{place}跟你聊过："));
                let start = s.lines.len();
                s.lines
                    .extend(lines.iter().map(|line| format!("  {}", neutralize(line))));
                s.lines.last_mut().unwrap().push('）');
                // “好”之类的独立答复不继承提问的来源，否则以后每次说“好”都会关联它。
                let parts = s.attached.entry(0).or_default();
                parts.add(&s.lines[start], direct.source);
                for (offset, reply) in lines.iter().enumerate().skip(1) {
                    let said = reply.strip_prefix("你：").unwrap_or(reply);
                    if Quote::references(std::slice::from_ref(&direct), said, "")
                        .next()
                        .is_some()
                    {
                        parts.add(&s.lines[start + offset], direct.source);
                    }
                }
                if !s.quotes.contains(&direct) {
                    s.quotes.push(direct);
                }
                i.inherit_quotes(lines, &mut s, start);
            }
        }
        Ok(s)
    }
}

type Line = (Vec<Message>, String);

fn pick_lines(mut lines: Vec<Line>, about: Option<&str>, budget: usize) -> Vec<Line> {
    let mut miss = None;
    if let Some(topic) = about.filter(|v| !v.is_empty()) {
        let query = topic.to_lowercase();
        let mut keep = BTreeSet::new();
        let mut total = 0;
        for (i, (_, line)) in lines.iter().enumerate().rev() {
            let text = line.to_lowercase();
            if query.split_whitespace().any(|w| text.contains(w)) {
                for j in [i.saturating_sub(1), i, i + 1] {
                    if j < lines.len() && keep.insert(j) {
                        total += lines[j].1.chars().count() + 1;
                    }
                }
                if total > budget {
                    break;
                }
            }
        }
        if keep.is_empty() {
            miss = Some(topic);
        } else {
            lines = keep
                .into_iter()
                .map(|j| std::mem::take(&mut lines[j]))
                .collect();
        }
    }
    let mut total = 0;
    let mut out = lines
        .into_iter()
        .rev()
        .take_while(|(_, l)| {
            total += l.chars().count() + 1;
            total <= budget
        })
        .collect::<Vec<_>>();
    out.reverse();
    if let Some(topic) = miss
        && !out.is_empty()
    {
        let note = format!(
            "（没找到提到「{}」的内容，下面是最近的记录）",
            one_line(topic, 40)
        );
        out.insert(0, (Vec::new(), note));
    }
    out
}

impl Engine<'_> {
    fn recall(&self, round: &mut Round, wanted: &str, about: Option<&str>) -> Result<String> {
        if round.sync.foreign {
            return Ok(RECALL_SYNC_OFF.into());
        }
        let lease = &mut round.lease;
        let room = lease.room;
        let shown = neutralize(&one_line(wanted, 40));
        if self
            .settings
            .get("share_memory", room.context())
            .and_then(Value::as_bool)
            != Some(true)
        {
            return Ok(format_prompt(RECALL_NO_SHARE, &[("channel", &shown)]));
        }
        let sources = self.shared_sources(room.guild, room.id)?;
        let norm = |s: &str| {
            s.trim()
                .trim_start_matches(['#', '＃'])
                .trim_end_matches('…')
                .to_lowercase()
        };
        let mut name = wanted.trim();
        let mut server = None;
        if let Some((g, c)) = name
            .strip_prefix('「')
            .and_then(|s| s.split_once("」服务器的"))
        {
            name = c.trim();
            server = Some(g);
        } else if let Some((c, g)) = name
            .strip_suffix("」服务器）")
            .and_then(|s| s.rsplit_once("（「"))
        {
            name = c.trim();
            server = Some(g);
        }
        let key = norm(name);
        let mut best = usize::MAX;
        let mut found = Vec::new();
        for &cid in &sources {
            let (p, g) = &self.places[&cid];
            if key.is_empty() || server.is_some_and(|s| s != g && s != neutralize(&one_line(g, 40)))
            {
                continue;
            }
            let names = [
                norm(&p.name),
                norm(&self.display(p)),
                norm(&neutralize(&p.name)),
            ];
            let score = if names.contains(&key) {
                0
            } else if names.iter().any(|s| s.starts_with(&key)) {
                1
            } else if names.iter().any(|s| s.contains(&key)) {
                2
            } else {
                continue;
            };
            let score = score * 4
                + 2 * usize::from(p.parent_id.is_some())
                + usize::from(server.is_none() && p.guild_id != room.guild);
            if score < best {
                found.clear();
                best = score;
            }
            if score == best {
                found.push(cid);
            }
        }
        if found.len() != 1 {
            let (template, choices) = if found.is_empty() {
                (RECALL_MISS, &sources)
            } else {
                (RECALL_AMBIGUOUS, &found)
            };
            let names = choices
                .iter()
                .take(10)
                .map(|&c| self.source_name(c, room.guild))
                .collect::<Vec<_>>()
                .join("、");
            return Ok(format_prompt(
                template,
                &[
                    ("channel", &shown),
                    ("names", if names.is_empty() { "没有" } else { &names }),
                ],
            ));
        }
        let id = found[0];
        let place = super::channel::Room::from_place(id, &self.places[&id].0);
        lease.sources.push(self.watch_source(id, place.context()));
        let mut conv = self
            .store
            .load_conversation(id as i64, self.places[&id].0.guild_id as i64)?;
        let mut numbers = self.store.load_msgmap(id as i64)?;
        let mut references = self.store.turn_sources(id as i64)?;
        if let Some(key) = self.store.sync_of(id as i64)? {
            numbers.extend(self.store.load_msgmap(key)?);
            references.extend(self.store.turn_sources(key)?);
            conv.turns.extend(
                self.store
                    .record_turns(key)?
                    .into_iter()
                    .filter(|t| t.origin == Some(id as i64)),
            );
        }
        let mut lines = Vec::new();
        for turn in conv.turns {
            // 有引用的回答按分段展示，让无关的后半句独立保留。
            if turn.role == "assistant"
                && let Some(parts) = references.get(&turn.id)
            {
                for said in crate::render::assistant_messages(&turn.content) {
                    let line = format!("{}：{}", round.bot_name, one_line(&said, 300));
                    lines.push((parts.sources(&said, None).to_vec(), line));
                }
                continue;
            }
            let role = if turn.role == "user" {
                Role::User
            } else {
                Role::Assistant
            };
            let message = ChatMessage::new(role, turn.content);
            for (sid, line) in numbered_history(std::slice::from_ref(&message), &round.bot_name) {
                let mid = sid.and_then(|n| u64::try_from(*numbers.get(&n)?).ok());
                lines.push((mid.map(|mid| (id, mid)).into_iter().collect(), line));
            }
        }
        let picked = pick_lines(lines, about, self.cfg.engine.recall_max_chars);
        // 只登记读到的那几条。那个频道里别的消息被删，不影响这次回答。
        let quotes = Rc::make_mut(&mut lease.quotes);
        let fragments = round
            .shared
            .attached
            .entry(round.steps.len() + 1)
            .or_default();
        let mut lines = Vec::with_capacity(picked.len());
        for (dependencies, line) in picked {
            for (channel, mid) in dependencies {
                fragments.add(&neutralize(&line), (channel, mid));
                quotes.push(Quote::new(
                    (channel, mid),
                    self.sources.watch_message(channel, mid),
                    &line,
                ));
            }
            lines.push(line);
        }
        let section = render_recall(
            &self.source_name(id, room.guild),
            conv.summary.as_deref(),
            &lines,
            about,
        );
        // 检索词也会被写到标题和未命中提示里。
        if let Some(topic) = about.filter(|v| !v.is_empty()) {
            let needle = neutralize(&one_line(topic, 40));
            for quote in Quote::references(quotes, topic, &lease.asked) {
                for line in section.lines().filter(|s| s.contains(&needle)) {
                    fragments.add(line, quote.source);
                }
            }
        }
        Ok(section)
    }

    pub(super) fn lookup(&self, r: &mut Round, actions: &[Action]) -> Result<Vec<String>> {
        let room = r.lease.room;
        let guild = room.guild as i64;
        let mut sections = Vec::new();
        for a in actions {
            let name = match a {
                Action::Recall { channel, about } => {
                    sections.push(self.recall(r, channel, about.as_deref())?);
                    continue;
                }
                Action::Who { name } => name,
                _ => continue,
            };
            let Some(cards) = self.cards.filter(|_| {
                self.settings
                    .get("cards", room.context())
                    .and_then(Value::as_bool)
                    == Some(true)
            }) else {
                sections.push(WHO_OFF.into());
                continue;
            };
            if r.sync.foreign {
                sections.push(WHO_SYNC_OFF.into());
                continue;
            }
            let scope = memory::card_scope(self.store, Some(cards), guild)?;
            let mut list = Vec::new();
            if scope == guild {
                for c in cards.find(scope, name, 5)? {
                    r.memory.note_lookup(&c, true);
                    list.push((c.name, c.text, None));
                }
            } else {
                let near = self
                    .guilds(room.guild)?
                    .into_iter()
                    .skip(1)
                    .map(|g| g as i64)
                    .collect::<BTreeSet<_>>();
                for hit in
                    cards.find_here(scope, name, guild, 5, cards.shared()?.then_some(&near))?
                {
                    r.memory.note_lookup(&hit.card, hit.local);
                    list.push((hit.shown, hit.card.text, Some(hit.note.to_owned())));
                }
            }
            sections.push(if list.is_empty() {
                format_prompt(WHO_NONE, &[("name", &neutralize(&one_line(name, 32)))])
            } else {
                render_who(name, &list)
            });
        }
        Ok(sections)
    }
}
