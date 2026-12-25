//! 网关缓存只作路由和事件合并，历史与私信绑定以 SQLite 为准。
mod names;
use super::{
    admin::{TextAccess, text_access},
    id, incoming,
    rest::Api,
};
use crate::{
    engine::Engine,
    models::{ChannelInfo, ChannelPlace},
    settings::Context,
    store::Store,
};
use futures_util::{StreamExt, stream::FuturesUnordered};
use rusqlite::Result;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::rc::Rc;
use std::time::Duration;

const MEMBER_WAIT: Duration = Duration::from_millis(1350);
const PROBE_RETRY_SECONDS: f64 = 60.;
const ASK_AGAIN_SECONDS: f64 = 600.;
const MAX_CANDIDATES: usize = 50;
const MEMBER_PARALLELISM: usize = 4;

pub(super) enum GuildQuery<'a> {
    ById(u64),
    /// 改自己的人设卡，不看那里开没开私信。
    Card(u64),
    ByName(&'a str),
    Suggest {
        words: &'a str,
        home: Option<u64>,
    },
    NextAfter(u64),
}

/// 快照里没有的频道，该不该去问 Discord。
#[derive(PartialEq, Eq)]
pub(super) enum Ask {
    Go,
    /// 后台正在问，等它的结果。
    Waiting,
    /// 刚问过，没有这个频道或者不让看。
    Refused,
}

#[derive(Clone, Copy)]
struct Asked {
    at: f64,
    refused: bool,
}

#[derive(Default)]
pub(super) struct Seen {
    pub ids: HashSet<u64>,
    order: VecDeque<u64>,
}
impl Seen {
    pub fn insert(&mut self, n: u64) -> bool {
        if !self.ids.insert(n) {
            return false;
        }
        self.order.push_back(n);
        if self.order.len() > 4096
            && let Some(old) = self.order.pop_front()
        {
            self.ids.remove(&old);
        }
        true
    }
    pub fn remove(&mut self, n: u64) {
        if self.ids.remove(&n) {
            self.order.retain(|&m| m != n);
        }
    }
}

/// 一段私信挂在哪个服务器。
pub(super) enum Home {
    /// 挂好了，可能还有一句要先说明的话。
    Bound(u64, Option<String>),
    /// 没有能用的服务器，要不要告诉他。
    Nowhere(Option<String>),
    /// 一时问不到 Discord，或者服务器的快照还没到。过一会儿再看，不能当成没收到。
    Unsure,
}

#[derive(Clone, Copy, Default)]
pub(super) struct Retry {
    /// 排队时挂在哪个服务器。本人后来用命令换了，这条就不再处理。那边用不了、自动换的，跟着一起换。
    pub guild: Option<u64>,
    pub tries: usize,
    /// 已排队的私信随同批消息换过服，即使后来换回去也不带入群聊近况。
    moved: bool,
}

impl Retry {
    pub fn moved_to(self, guild: u64) -> bool {
        self.moved || self.guild.is_some_and(|old| old != guild)
    }
}

pub(super) struct Waiting {
    pub user: u64,
    pub channel: u64,
    pub data: Value,
    pub due: f64,
    pub retry: Retry,
}

#[derive(Default)]
struct NoticeWindow {
    location: Rc<()>,
    // 只有连通说明依赖这份发送权限，不能因此取消同一频道的表情反应。
    linked: Option<Rc<()>>,
}

#[derive(Default)]
pub(super) struct State {
    pub bot: Value,
    pub guilds: BTreeMap<u64, Value>,
    pub channels: HashMap<u64, ChannelPlace>,
    notice_windows: HashMap<u64, NoticeWindow>,
    pub users: HashMap<u64, Value>,
    pub homes: HashMap<u64, (u64, u64)>,
    pub waiting_dms: BTreeMap<u64, Waiting>,
    pub own: Seen,
    pub messages: Seen,
    pub interactions: Seen,
    pub online: bool,
    pub unavailable: HashSet<u64>,
    // 最近发言时间仅在首条真实群聊消息到达时登记。编辑不能让过期对象重新成为提醒候选。
    cache: HashMap<u64, (Value, Option<f64>)>,
    name_windows: HashMap<u64, Rc<()>>,
    order: VecDeque<u64>,
    // None 只记录后台查询失败时间，不授予权限，也不能当成明确退服。
    members: HashMap<(u64, u64), (Option<bool>, f64)>,
    probes: HashMap<(u64, u64), f64>,
    recent: HashMap<(u64, u64), f64>,
    notices: HashMap<u64, f64>,
    // 不在快照里的频道（多半是归档了的帖子）上次去问 Discord 的时间和结果。
    asked: HashMap<u64, Asked>,
}

fn rows(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}
fn name(v: &Value) -> &str {
    v["name"].as_str().unwrap_or_default()
}

pub(super) fn dm_open(engine: &Engine<'_>, gid: u64) -> bool {
    engine
        .settings
        .get(
            "dm",
            Context {
                guild_id: Some(gid),
                ..Default::default()
            },
        )
        .is_some_and(|v| v == true)
}

impl State {
    pub fn refresh_homes(&mut self, db: &Store) -> Result<()> {
        let homes = db
            .dm_homes()?
            .into_iter()
            .map(|(c, (u, g))| (c as u64, (u as u64, g as u64)))
            .collect::<HashMap<_, _>>();
        self.notice_windows
            .retain(|cid, _| self.homes.get(cid) == homes.get(cid));
        self.homes = homes;
        Ok(())
    }
    pub fn cache(&mut self, mid: u64, d: Value, at: Option<f64>) {
        let at = at.or_else(|| self.cache.get(&mid)?.1);
        if at.is_some()
            && let Some(cid) = id(&d["channel_id"])
        {
            self.name_windows.remove(&cid);
        }
        if self.cache.insert(mid, (d, at)).is_none() {
            self.order.push_back(mid);
        }
        if self.order.len() > 512
            && let Some(old) = self.order.pop_front()
        {
            self.remove_cached(old);
        }
    }
    fn remove_cached(&mut self, mid: u64) {
        if let Some((data, Some(_))) = self.cache.remove(&mid)
            && let Some(cid) = id(&data["channel_id"])
        {
            self.name_windows.remove(&cid);
        }
    }
    pub fn forget(&mut self, mid: u64) {
        self.remove_cached(mid);
        self.waiting_dms.remove(&mid);
        self.messages.insert(mid);
    }
    pub fn merge(&self, mid: u64, patch: &Value) -> Option<Value> {
        let mut data = self.cache.get(&mid)?.0.clone();
        if id(&data["channel_id"]) != id(&patch["channel_id"])
            || patch.get("author").is_some()
                && id(&patch["author"]["id"]) != id(&data["author"]["id"])
        {
            return None;
        }
        data.as_object_mut()?.extend(patch.as_object()?.clone());
        Some(data)
    }
    pub fn channel(&self, cid: u64) -> Option<&Value> {
        let guild = self.guilds.get(&self.channels.get(&cid)?.guild_id)?;
        rows(&guild["channels"])
            .chain(rows(&guild["threads"]))
            .find(|v| id(&v["id"]) == Some(cid))
    }
    pub fn location(&self, cid: u64) -> Option<(u64, Option<u64>)> {
        if let Some(&(user, gid)) = self.homes.get(&cid) {
            return (!self.channels.contains_key(&cid)).then_some((gid, Some(user)));
        }
        self.channels.get(&cid).map(|p| (p.guild_id, None))
    }
    pub fn info(&self, cid: u64) -> Option<ChannelInfo> {
        let (gid, user) = self.location(cid)?;
        let guild = self.guilds.get(&gid)?;
        let mut info = incoming::channel_info(
            guild,
            self.channel(cid).unwrap_or(&Value::Null),
            &self.bot,
            user.and_then(|uid| self.users.get(&uid)),
        );
        if let Some(uid) = user {
            info.dm_user = Some(uid);
            info.dm_with.get_or_insert_with(|| "对方".into());
        }
        Some(info)
    }
    pub fn assets(&self, cid: u64) -> super::delivery::Assets {
        self.location(cid)
            .and_then(|(gid, user)| {
                Some(incoming::assets(
                    self.guilds.get(&gid)?,
                    id(&self.bot["id"])?,
                    user.is_some(),
                ))
            })
            .unwrap_or_default()
    }
    /// 位置还记得，但那个服务器的快照还没到（刚重连），或者 Discord 那边暂时出了故障。
    pub fn paused(&self, cid: u64) -> bool {
        self.location(cid).is_some_and(|(gid, _)| {
            self.unavailable.contains(&gid) && !self.guilds.contains_key(&gid)
        })
    }
    pub fn valid(&self, cid: u64) -> bool {
        self.location(cid)
            .is_some_and(|(gid, _)| self.guilds.contains_key(&gid))
    }
    pub fn prune(&mut self, now: f64) {
        self.name_windows
            .retain(|_, marker| Rc::weak_count(marker) > 0);
        self.notice_windows
            .retain(|_, window| Rc::weak_count(&window.location) != 0);
        self.recent.retain(|_, t| *t > now - 86400.);
        self.members.retain(|_, (_, t)| *t > now - 600.);
        self.notices.retain(|_, t| *t > now - 3600.);
        self.asked.retain(|_, a| a.at > now - ASK_AGAIN_SECONDS);
    }
    /// 要不要去问 Discord 这是哪个频道。返回 Go 就由调用方去问，再用下面两个记下结果。
    pub fn ask(&mut self, cid: u64, now: f64) -> Ask {
        match self.asked.get(&cid) {
            Some(a) if a.refused && a.at + ASK_AGAIN_SECONDS > now => return Ask::Refused,
            // 后台的查询早该有结果了，就当没问过。
            Some(a) if !a.refused && a.at + 60. > now => return Ask::Waiting,
            _ => {}
        }
        let refused = false;
        self.asked.insert(cid, Asked { at: now, refused });
        Ask::Go
    }
    /// 没有这个频道，或者查到了也用不上：隔一阵再问。
    pub fn refused(&mut self, cid: u64, now: f64) {
        let refused = true;
        self.asked.insert(cid, Asked { at: now, refused });
    }
    /// 刚才没问到，不用等上十分钟。
    pub fn ask_again(&mut self, cid: u64) {
        self.asked.remove(&cid);
    }
    /// 补上快照里没有的频道或帖子。
    pub fn adopt(&mut self, gid: u64, channel: Value, e: &mut Engine<'_>) -> Result<()> {
        let Some(cid) = id(&channel["id"]) else {
            return Ok(());
        };
        let Some(g) = self.guilds.get_mut(&gid) else {
            return Ok(());
        };
        if self.channels.contains_key(&cid)
            || self.homes.contains_key(&cid)
            || !channel["guild_id"].is_null() && id(&channel["guild_id"]) != Some(gid)
        {
            return Ok(());
        }
        let key = if matches!(channel["type"].as_u64(), Some(10..=12)) {
            "threads"
        } else {
            "channels"
        };
        if !g[key].is_array() {
            g[key] = json!([]);
        }
        g[key].as_array_mut().unwrap().push(channel);
        self.asked.remove(&cid);
        self.refresh(gid, e)
    }

    pub fn spoke(&mut self, gid: u64, user: u64, at: f64) {
        // 发言只影响候选排序。网关未订阅 GUILD_MEMBERS，不能靠退服事件撤销授权。
        self.recent.insert((gid, user), at);
    }
    pub fn cached_member(&self, gid: u64, user: u64, now: f64) -> Option<bool> {
        let &(ok, t) = self.members.get(&(gid, user))?;
        if self.guilds.contains_key(&gid) && t + 600. > now {
            ok
        } else {
            None
        }
    }
    pub async fn lookup(api: &impl Api, gid: u64, user: u64) -> Option<bool> {
        let path = format!("/guilds/{gid}/members/{user}");
        match tokio::time::timeout(MEMBER_WAIT, api.call("GET", &path, None))
            .await
            .ok()?
        {
            Ok(v) if id(&v["user"]["id"]) == Some(user) => Some(true),
            // 只有 Discord 明确表示找不到成员时才可清除原归属。
            Err(e) if e.status == Some(404) && e.code == Some(10007) => Some(false),
            _ => None,
        }
    }
    pub fn begin_probe(&mut self, gid: u64, user: u64, at: f64) -> bool {
        let key = (gid, user);
        if self.probes.len() >= MEMBER_PARALLELISM
            || self.probes.contains_key(&key)
            || matches!(self.members.get(&key), Some((None, t)) if t + PROBE_RETRY_SECONDS > at)
        {
            return false;
        }
        self.probes.insert(key, at);
        true
    }
    pub fn finish_probe(
        &mut self,
        engine: &mut Engine<'_>,
        gid: u64,
        user: u64,
        start: f64,
        ok: Option<bool>,
    ) {
        if self.probes.get(&(gid, user)) == Some(&start) {
            self.record_member(gid, user, start, ok);
            if ok == Some(false) {
                self.suspend_member(engine, gid, user);
            } else if ok.is_none() {
                self.members.insert((gid, user), (None, start));
            }
        }
    }
    pub fn record_member(&mut self, gid: u64, user: u64, now: f64, ok: Option<bool>) {
        if ok == Some(false) {
            self.revoke_member(gid, user);
        }
        self.probes.remove(&(gid, user));
        // 问不到不等于不在：十分钟内确认过的照样算数，和 Python 版一样。
        if let Some(ok) = ok.filter(|_| self.guilds.contains_key(&gid)) {
            self.members.insert((gid, user), (Some(ok), now));
        }
    }
    /// 每次都向 Discord 确认，明确不在就不能用。一时问不到时沿用十分钟内的结果。
    pub async fn member(&mut self, api: &impl Api, gid: u64, user: u64, now: f64) -> Option<bool> {
        self.guilds.get(&gid)?;
        let ok = Self::lookup(api, gid, user).await;
        self.record_member(gid, user, now, ok);
        ok.or_else(|| self.cached_member(gid, user, now))
    }
    fn ranked(&self, e: &Engine<'_>, user: u64) -> Vec<(u64, String)> {
        let score = |gid| self.recent.get(&(gid, user)).copied().unwrap_or_default();
        let mut guilds = self
            .guilds
            .iter()
            .filter(|(g, _)| dm_open(e, **g))
            .map(|(&g, v)| (g, name(v).to_owned()))
            .collect::<Vec<_>>();
        guilds.sort_by(|(a, x), (b, y)| {
            score(*b)
                .total_cmp(&score(*a))
                .then_with(|| x.to_lowercase().cmp(&y.to_lowercase()))
                .then(a.cmp(b))
        });
        guilds
    }
    /// 查看状态和实际换服要考虑相同的候选。先排除原服，再限制核验数量。
    fn alternatives(&self, e: &Engine<'_>, user: u64, old: Option<u64>) -> Vec<(u64, String)> {
        let mut ranked = self.ranked(e, user);
        ranked.retain(|(gid, _)| Some(*gid) != old);
        ranked
    }

    /// 自动补全可以返回部分已确认的成员结果。按名称换服则必须完整消歧，
    /// 否则一个临时失败就可能选错同名服务器并清空私信记录。
    pub async fn candidates(
        &mut self,
        api: &impl Api,
        e: &mut Engine<'_>,
        user: u64,
        now: f64,
        query: GuildQuery<'_>,
    ) -> Option<Vec<(u64, String)>> {
        let mut unchecked = false;
        let guilds = match query {
            GuildQuery::ById(gid) | GuildQuery::Card(gid) => {
                let open = matches!(query, GuildQuery::Card(_)) || dm_open(e, gid);
                let Some(g) = self.guilds.get(&gid).filter(|_| open) else {
                    return Some(Vec::new());
                };
                vec![(gid, name(g).to_owned())]
            }
            GuildQuery::ByName(want) => {
                // 暂时不可用或重连后还没收到快照的服务器不在 ranked 里。
                // 只用旧名字排除明显不同的服务器，名字未知或同名时不能自动换服。
                if self.unavailable.iter().any(|&gid| {
                    dm_open(e, gid)
                        && e.guild_names
                            .get(&(gid as i64))
                            .is_none_or(|known| known == want)
                }) {
                    return None;
                }
                let mut matching = self.ranked(e, user);
                matching.retain(|(_, name)| name == want);
                if matching.len() > MAX_CANDIDATES {
                    return None;
                }
                matching
            }
            GuildQuery::Suggest { words, home } => {
                let words = words.to_lowercase();
                let mut matching = self.ranked(e, user);
                matching.retain(|(_, name)| name.to_lowercase().contains(&words));
                if let Some(pos) = matching.iter().position(|(gid, _)| Some(*gid) == home) {
                    matching[..=pos].rotate_right(1);
                }
                matching.truncate(MAX_CANDIDATES);
                matching
            }
            GuildQuery::NextAfter(old) => {
                let mut matching = self.alternatives(e, user, Some(old));
                unchecked = matching.len() > MAX_CANDIDATES
                    || self
                        .unavailable
                        .iter()
                        .any(|&gid| gid != old && dm_open(e, gid));
                matching.truncate(MAX_CANDIDATES);
                matching
            }
        };
        // 每次完成便记录到原始排名处。总时限只取消仍在等待的任务。
        let mut verified = vec![None; guilds.len()];
        let mut pending = FuturesUnordered::new();
        let mut remaining = guilds.iter().enumerate();
        let _ = tokio::time::timeout(MEMBER_WAIT, async {
            loop {
                while pending.len() < MEMBER_PARALLELISM {
                    let Some((idx, &(gid, _))) = remaining.next() else {
                        break;
                    };
                    pending.push(async move { (idx, gid, Self::lookup(api, gid, user).await) });
                }
                let Some((idx, gid, ok)) = pending.next().await else {
                    break;
                };
                self.record_member(gid, user, now, ok);
                if ok == Some(false) {
                    self.suspend_member(e, gid, user);
                }
                verified[idx] = ok;
            }
        })
        .await;
        if matches!(query, GuildQuery::NextAfter(_)) {
            // 排在前面的服务器还没查清，就不能断言下次会用哪个。查到首个可用的即可。
            for (guild, ok) in guilds.into_iter().zip(verified) {
                if ok? {
                    return Some(vec![guild]);
                }
            }
            return (!unchecked).then(Vec::new);
        }
        if !matches!(query, GuildQuery::Suggest { .. }) && verified.contains(&None) {
            return None;
        }
        Some(
            guilds
                .into_iter()
                .zip(verified)
                .filter_map(|(guild, ok)| (ok == Some(true)).then_some(guild))
                .collect(),
        )
    }
    fn suspend_member(&self, e: &mut Engine<'_>, gid: u64, user: u64) {
        for (&cid, &binding) in &self.homes {
            if binding == (user, gid) {
                e.suspend(cid);
            }
        }
    }

    /// 临时查不到原服成员资格时原样保留，不能猜测一个新归属并清空历史。
    pub async fn bind(
        &mut self,
        api: &impl Api,
        e: &mut Engine<'_>,
        db: &Store,
        (user, cid): (u64, u64),
        retry_in: Option<u64>,
        now: f64,
    ) -> Result<Home> {
        let mut prev = db.dm_home(user as i64)?;
        let old = prev.map(|(g, _)| g as u64);
        if retry_in.is_some() && retry_in != old
            || self.homes.get(&cid).is_some_and(|(u, _)| *u != user)
        {
            return Ok(Home::Nowhere(None));
        }
        // 数据搬给另一个 Bot 用以后，和同一个人的私信频道号会变。照旧挂在原来的服务器。
        if let Some((gid, Some(channel))) = &mut prev
            && *channel != cid as i64
        {
            *channel = cid as i64;
            db.set_dm_home(user as i64, *gid, Some(*channel))?;
            self.refresh_homes(db)?;
        }
        let mut chosen = None;
        if let Some(gid) = old
            && dm_open(e, gid)
        {
            if self.unavailable.contains(&gid) {
                return Ok(Home::Unsure);
            }
            if self.guilds.contains_key(&gid) {
                match self.member(api, gid, user, now).await {
                    None => return Ok(Home::Unsure),
                    Some(true) => chosen = Some(gid),
                    Some(false) => e.suspend(cid),
                }
            }
        }
        if chosen.is_none() {
            let mut unsure = !self.unavailable.is_empty();
            let mut ranked = self.alternatives(e, user, old);
            ranked.truncate(MAX_CANDIDATES);
            // 几个一组同时问，按最近聊过的先后挑。外层到时限就停，问到的已经记下，下次接着问。
            for group in ranked.chunks(MEMBER_PARALLELISM) {
                let mut pending = FuturesUnordered::new();
                for &(gid, _) in group {
                    if self.cached_member(gid, user, now).is_none() {
                        pending.push(async move { (gid, Self::lookup(api, gid, user).await) });
                    }
                }
                while let Some((gid, ok)) = pending.next().await {
                    unsure |= ok.is_none();
                    self.record_member(gid, user, now, ok);
                }
                chosen = (group.iter().map(|(g, _)| *g))
                    .find(|&g| self.cached_member(g, user, now) == Some(true));
                if chosen.is_some() {
                    break;
                }
            }
            if chosen.is_none() && unsure {
                return Ok(Home::Unsure);
            }
        }
        let Some(gid) = chosen else {
            if self.notices.get(&user).is_some_and(|t| *t + 3600. > now) {
                return Ok(Home::Nowhere(None));
            }
            self.notices.insert(user, now);
            return Ok(Home::Nowhere(Some("暂时没有找到我们共同加入、允许私信的服务器。可以在服务器里用 `/ds-dm 服务器` 选择。".into())));
        };
        let changed = old.is_some_and(|g| g != gid);
        let first = prev.is_none_or(|(_, channel)| channel.is_none());
        if changed && !first {
            e.move_dm(cid, user, gid)?;
        } else if first {
            db.switch_dm(cid as i64, user as i64, gid as i64)?;
        }
        if self.homes.insert(cid, (user, gid)) != Some((user, gid)) {
            self.notice_windows.remove(&cid);
            // 同一批还没处理的消息跟着交给这个服务器。
            self.waiting_dms.retain(|_, w| {
                if w.user != user {
                    return true;
                }
                w.retry.moved = w.retry.moved_to(gid);
                w.retry.guild = Some(gid);
                w.channel == cid
            });
        }
        let mut note = String::new();
        if changed && !first {
            note.push_str("原服务器不再可用，已清除原来的私信对话记录。\n");
        }
        if first || changed {
            note.push_str(&format!("私信沿用「{}」的人设、长期记忆和人设卡。聊天内容可能写入记忆，或在群里叫我时被提起。不想公开的事请告诉我“保密”。用 `/ds-dm 服务器` 切换归属。",crate::textutil::one_line(name(&self.guilds[&gid]),80)));
            if db.group_of(gid as i64)?.is_some() {
                note.push_str("\n已连接的服务器组也可能使用这些记忆。");
            }
            if e.cards.is_some_and(|cards| cards.shared().unwrap_or(true)) {
                note.push_str("\n人设卡由所有服务器共用。");
            }
        }
        if (first || changed || !db.dm_noticed(user as i64, "dm_memory")?)
            && e.settings
                .get(
                    "dm_memory",
                    Context {
                        guild_id: Some(gid),
                        ..Default::default()
                    },
                )
                .is_some_and(|v| v == true)
        {
            note.push_str("\n可用 `/ds-dm 记忆` 查看和管理自己的私信记忆。");
        }
        Ok(Home::Bound(gid, (!note.is_empty()).then_some(note)))
    }

    fn revoke_member(&mut self, gid: u64, user: u64) {
        self.forget_speaker(gid, user);
        self.notice_windows
            .retain(|cid, _| self.homes.get(cid) != Some(&(user, gid)));
    }

    // 通知和提醒没有聊天轮次。仅在目标位置有效且设置未撤回时允许从 REST 队列发出。
    pub fn notice_guard(&mut self, cid: u64, e: &Engine<'_>) -> impl Fn() -> bool + use<> {
        let place = Rc::downgrade(&self.notice_windows.entry(cid).or_default().location);
        let controls = Rc::downgrade(&e.settings.controls);
        move || place.strong_count() > 0 && controls.strong_count() > 0
    }

    pub fn link_guard(&mut self, cid: u64, e: &Engine<'_>) -> impl Fn() -> bool + use<> {
        let valid = self.notice_guard(cid, e);
        let window = self.notice_windows.entry(cid).or_default();
        let send = Rc::downgrade(window.linked.get_or_insert_default());
        move || valid() && send.strong_count() > 0
    }

    fn remove_channel(&mut self, cid: u64, e: &mut Engine<'_>) -> Result<()> {
        self.name_windows.remove(&cid);
        for (d, at) in self.cache.values_mut() {
            if id(&d["channel_id"]) == Some(cid) {
                *at = None;
            }
        }
        self.notice_windows.remove(&cid);
        if let Some(mut p) = self.channels.remove(&cid) {
            p.public = false;
            e.set_place(cid, p, "")?;
            e.suspend(cid);
        }
        Ok(())
    }
    fn refresh(&mut self, gid: u64, e: &mut Engine<'_>) -> Result<()> {
        self.name_windows.remove(&gid);
        e.set_guild(gid, self.guilds.get(&gid).map(name))?;
        let mut stale = self
            .channels
            .iter()
            .filter_map(|(&cid, p)| (p.guild_id == gid).then_some(cid))
            .collect::<HashSet<_>>();
        if let Some(g) = self.guilds.get(&gid) {
            for v in rows(&g["channels"]).chain(rows(&g["threads"])) {
                let Some(cid) = id(&v["id"]) else { continue };
                let Some(p) = incoming::place(g, v) else {
                    continue;
                };
                if p.guild_id != gid {
                    continue;
                }
                e.set_place(cid, p.clone(), name(g))?;
                if self.channels.get(&cid) != Some(&p) {
                    self.notice_windows.remove(&cid);
                } else if let Some(window) = self.notice_windows.get_mut(&cid)
                    && window.linked.is_some()
                    && matches!(
                        text_access(g, v),
                        Some(TextAccess::Hidden | TextAccess::ReadOnly)
                    )
                {
                    window.linked = None;
                }
                self.channels.insert(cid, p);
                stale.remove(&cid);
            }
        }
        for cid in stale {
            self.remove_channel(cid, e)?;
        }
        Ok(())
    }
    pub fn structure(&mut self, kind: &str, mut data: Value, e: &mut Engine<'_>) -> Result<()> {
        if kind == "DISCONNECTED" {
            self.online = false;
            self.notice_windows.clear();
            self.probes.clear();
            return Ok(());
        }
        if kind == "RESUMED" {
            self.online = true;
            return Ok(());
        }
        if kind == "READY" {
            // 后面清理旧位置时出了错，也已经连上了。
            self.online = true;
            self.notice_windows.clear();
            self.bot = data["user"].take();
            // 新会话会重新发来每个服务器的快照。到之前先记着频道的位置，等快照到了再对照，
            // 正在进行的回复和还没回答的点名不因为重连丢掉。只清掉已经不在的服务器。
            let joined: HashSet<_> = rows(&data["guilds"]).filter_map(|v| id(&v["id"])).collect();
            // 有些服务器没有任何可见频道，或在断线前已暂时不可用，不能靠频道列表判断退服。
            for &gid in self.guilds.keys().chain(&self.unavailable) {
                if !joined.contains(&gid) {
                    e.set_guild(gid, None)?;
                }
            }
            self.members.retain(|&(gid, _), _| joined.contains(&gid));
            self.recent.retain(|&(gid, _), _| joined.contains(&gid));
            self.unavailable = joined;
            self.guilds.clear();
            self.probes.clear();
            self.cache.clear();
            self.name_windows.clear();
            self.order.clear();
            self.asked.clear();
            let gone = (self.channels.iter())
                .filter(|(_, p)| !self.unavailable.contains(&p.guild_id))
                .map(|(&cid, _)| cid)
                .collect::<Vec<_>>();
            for cid in gone {
                self.remove_channel(cid, e)?;
            }
            for (&cid, (_, gid)) in &self.homes {
                if !self.unavailable.contains(gid) {
                    e.suspend(cid);
                }
            }
            self.online = true;
            return Ok(());
        }
        let Some(gid) = id(&data["guild_id"]).or_else(|| id(&data["id"])) else {
            return Ok(());
        };
        match kind {
            "GUILD_CREATE" if data["unavailable"] != true => {
                self.unavailable.remove(&gid);
                for field in ["channels", "threads", "roles", "emojis", "stickers"] {
                    if !data[field].is_array() {
                        data[field] = json!([]);
                    }
                }
                self.guilds.insert(gid, data);
            }
            "GUILD_DELETE" | "GUILD_CREATE" if data["unavailable"] == true => {
                // Discord 那边暂时出故障，不是被移出。先别发，位置和没回答的点名都留着。
                self.unavailable.insert(gid);
                self.guilds.remove(&gid);
                self.probes.retain(|&(g, _), _| g != gid);
                self.notice_windows.retain(|cid, _| {
                    self.homes.get(cid).is_none_or(|h| h.1 != gid)
                        && self.channels.get(cid).is_none_or(|p| p.guild_id != gid)
                });
                return Ok(());
            }
            "GUILD_DELETE" | "GUILD_CREATE" => {
                self.unavailable.remove(&gid);
                self.guilds.remove(&gid);
                self.members.retain(|&(g, _), _| g != gid);
                self.probes.retain(|&(g, _), _| g != gid);
                for (&cid, &(_, g)) in &self.homes {
                    if g == gid {
                        self.notice_windows.remove(&cid);
                        e.suspend(cid);
                    }
                }
            }
            "GUILD_MEMBER_UPDATE" => {
                if let Some(user) = id(&data["user"]["id"]) {
                    self.forget_speaker(gid, user);
                    if id(&self.bot["id"]) == Some(user) {
                        self.name_windows.remove(&gid);
                        if let Some(me) = self
                            .guilds
                            .get_mut(&gid)
                            .and_then(|guild| guild["members"].as_array_mut())
                            .and_then(|v| v.iter_mut().find(|m| id(&m["user"]["id"]) == Some(user)))
                        {
                            let roles_changed = me["roles"] != data["roles"];
                            me["roles"] = data["roles"].take();
                            me["nick"] = data["nick"].take();
                            if roles_changed {
                                return self.refresh(gid, e);
                            }
                        }
                    }
                }
                return Ok(());
            }
            "GUILD_MEMBER_REMOVE" => {
                if let Some(user) = id(&data["user"]["id"]) {
                    self.revoke_member(gid, user);
                    self.members.remove(&(gid, user));
                    self.probes.remove(&(gid, user));
                    self.suspend_member(e, gid, user);
                }
                return Ok(());
            }
            _ => {
                let Some(g) = self.guilds.get_mut(&gid) else {
                    return Ok(());
                };
                let (key, mut entry, remove) = match kind {
                    "GUILD_UPDATE" => {
                        for key in ["name", "owner_id", "roles", "emojis", "stickers"] {
                            if !data[key].is_null() {
                                g[key] = data[key].take();
                            }
                        }
                        return self.refresh(gid, e);
                    }
                    // 刚能看到某个频道时，把里面的帖子一次补齐。
                    "THREAD_LIST_SYNC" => {
                        if let (Some(known), Value::Array(listed)) =
                            (g["threads"].as_array_mut(), data["threads"].take())
                        {
                            for thread in listed {
                                let cid = id(&thread["id"]);
                                known.retain(|t| id(&t["id"]) != cid);
                                known.push(thread);
                            }
                        }
                        return self.refresh(gid, e);
                    }
                    "GUILD_EMOJIS_UPDATE" => {
                        g["emojis"] = data["emojis"].take();
                        return Ok(());
                    }
                    "GUILD_STICKERS_UPDATE" => {
                        g["stickers"] = data["stickers"].take();
                        return Ok(());
                    }
                    "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                        ("roles", data["role"].take(), false)
                    }
                    "GUILD_ROLE_DELETE" => ("roles", json!({"id":data["role_id"]}), true),
                    "CHANNEL_CREATE" | "CHANNEL_UPDATE" | "CHANNEL_DELETE" => {
                        ("channels", data, kind == "CHANNEL_DELETE")
                    }
                    "THREAD_CREATE" | "THREAD_UPDATE" | "THREAD_DELETE" => {
                        ("threads", data, kind == "THREAD_DELETE")
                    }
                    _ => return Ok(()),
                };
                let Some(n) = id(&entry["id"]) else {
                    return Ok(());
                };
                if let Some(list) = g[key].as_array_mut() {
                    if remove {
                        list.retain(|v| id(&v["id"]) != Some(n));
                    } else if let Some(old) = list.iter_mut().find(|v| id(&v["id"]) == Some(n)) {
                        if let (Some(before), Some(after)) =
                            (old.as_object_mut(), entry.as_object_mut())
                        {
                            before.append(after);
                        }
                    } else {
                        list.push(entry);
                    }
                }
            }
        }
        self.refresh(gid, e)
    }
}
