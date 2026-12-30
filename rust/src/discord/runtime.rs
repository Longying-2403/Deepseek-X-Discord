//! 频道请求、打字等待与 REST 投递都可与后续 Discord 事件交错。引擎状态只由此事件循环修改。
mod interactions;
mod jobs;
mod queue;
mod uploads;
use super::{
    Restrictions,
    admin::Admin,
    commands, delivery,
    gateway::Event,
    id, incoming,
    owner::Owner,
    rest::{Api, DiscordError},
    state::{Ask, Home, Retry, State, Waiting},
};
use crate::{
    config::AppConfig,
    engine::Outgoing,
    engine::{Engine, Step, tools::Services},
    net::{Http, HttpClient},
    settings::Context,
    store::Store,
    textutil::discord_safe,
};
use futures_util::future::LocalBoxFuture;
use jobs::{Done, Written};
use queue::Jobs;
use rusqlite::{Error, Result};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, watch};

pub fn now() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs_f64()
}

/// 使用已验证的应用 ID。控制服命令永远不进入全局清单。
pub async fn sync_commands(
    api: &impl Api,
    r: &Restrictions,
) -> std::result::Result<(), DiscordError> {
    let mut failed = None;
    for (guild, path, body) in commands::targets(r) {
        if let Err(err) = api.call("PUT", &path, Some(body)).await {
            if guild.is_none() {
                return Err(err);
            }
            failed = Some(err);
        }
    }
    failed.map_or(Ok(()), Err)
}

/// 一时问不到 Discord 的，隔这么久各再试一次，都不行才放弃。
const ASK_RETRIES: [f64; 4] = [2., 5., 15., 60.];
const DM_UNSURE: &str =
    "Discord 暂时查不到你在哪个服务器里，刚才的私信没能处理。请过一会儿再发一次。";
const ASK_WAIT: Duration = Duration::from_millis(1500);
const MAX_FAILURES: u32 = 20;
/// 一次定时检查里，补查和重试合起来最多占住事件循环这么久，剩下的下一次再来。
const RETRY_WAIT: Duration = Duration::from_secs(3);
/// 一个还没查到资料的频道最多攒这么多条消息。
const MAX_STRAYS: usize = 50;

/// 归档的帖子里又有人说话，一时没查到这是哪个频道。查到以后按先后处理。
struct Stray {
    guild: u64,
    due: f64,
    tries: usize,
    /// 后一项是不是编辑。
    messages: Vec<(Value, bool)>,
}

pub struct Bot<'a, A: Api, H: Http> {
    pub engine: Engine<'a>,
    db: &'a Store,
    cfg: &'a AppConfig,
    services: &'a Services<'a, H>,
    http: &'a HttpClient,
    api: A,
    policy: Restrictions,
    joined_guilds: bool,
    owner_dm: bool,
    state: State,
    jobs: Jobs<'a>,
    // 同步处理事件时也可能正等待已提交的 Discord 写请求。事件循环被取消后仍能收尾。
    immediate: Option<LocalBoxFuture<'a, Result<Option<u64>>>>,
    stopping: watch::Sender<bool>,
    // 弱引用在断线时立即失效，即使限流结束前已经重连，也必须重新检查。
    connections: HashMap<u64, std::rc::Rc<()>>,
    // 网关断线影响所有频道。单服故障只影响该服和归属该服的私信。
    disconnected_at: Option<f64>,
    paused_at: HashMap<u64, f64>,
    deferred: Vec<(u64, jobs::Deferred<'a>)>,
    strays: BTreeMap<u64, Stray>,
    logged_ready: bool,
    active: HashSet<u64>,
    /// 等对方把话说完的频道，到点就看一次，不等下一次定时检查。
    wakes: HashMap<u64, f64>,
    admin: Admin,
    owner: Owner,
    announcing: bool,
    notices: interactions::Notices,
    uploads: uploads::Queue,
    name_limits: super::mentions::Limits,
    last_prune: f64,
    /// 定时检查接连出了几次错。
    failures: u32,
}

impl<'a, A: Api + 'a, H: Http + 'a> Bot<'a, A, H> {
    pub fn new(
        engine: Engine<'a>,
        db: &'a Store,
        cfg: &'a AppConfig,
        services: &'a Services<'a, H>,
        http: &'a HttpClient,
        api: A,
        policy: Restrictions,
    ) -> Result<Self> {
        let mut state = State::default();
        state.refresh_homes(db)?;
        Ok(Self {
            engine: engine.with_tools(services),
            db,
            cfg,
            services,
            http,
            api,
            policy,
            joined_guilds: false,
            owner_dm: false,
            state,
            jobs: Jobs::default(),
            immediate: None,
            stopping: watch::Sender::new(false),
            connections: HashMap::new(),
            disconnected_at: None,
            paused_at: HashMap::new(),
            deferred: Vec::new(),
            strays: BTreeMap::new(),
            logged_ready: false,
            active: HashSet::new(),
            wakes: HashMap::new(),
            admin: Admin::default(),
            owner: Owner::default(),
            announcing: false,
            notices: Default::default(),
            uploads: Default::default(),
            name_limits: Default::default(),
            last_prune: 0.,
            failures: 0,
        })
    }

    /// 生产入口显式启用。保留已有频道白名单或禁用私信的测试实例不会扩展范围。
    pub fn with_joined_guilds(mut self) -> Self {
        self.joined_guilds = self.policy.channels.is_empty() && self.policy.direct_messages;
        self
    }
    fn accepts_guild(&self, gid: u64) -> bool {
        if self.joined_guilds {
            self.state.guilds.contains_key(&gid)
        } else {
            self.policy.guild(gid)
        }
    }
    fn accepts_channel(&self, cid: u64) -> bool {
        self.joined_guilds || self.policy.channels.contains(&cid)
    }

    /// 开启单独的主人私信入口不会同时启用批量私信、私信提醒或其他用户的私信。
    pub fn with_owner_dm(mut self) -> Self {
        self.owner_dm = true;
        self
    }
    fn accepts_dm(&self, user: Option<u64>) -> bool {
        self.policy.direct_messages || (self.owner_dm && user == Some(self.policy.owner))
    }
    fn permitted(&self, cid: u64) -> bool {
        self.state.online && self.in_scope(cid)
    }
    fn channel_enabled(&self, cid: u64) -> Result<bool> {
        let Some(place) = self.state.channels.get(&cid) else {
            return Ok(false);
        };
        Ok(self.permitted(cid) && self.engine.channel_enabled(cid, place)?)
    }
    fn in_scope(&self, cid: u64) -> bool {
        self.state.valid(cid)
            && self.state.location(cid).is_some_and(|(g, u)| {
                self.accepts_guild(g)
                    && if u.is_some() {
                        self.accepts_dm(u)
                    } else {
                        self.accepts_channel(cid)
                    }
            })
    }
    fn note(&mut self, cid: u64, text: String) {
        let text = Outgoing::Text {
            text,
            reply_to: None,
            ping: false,
        };
        self.aside(cid, text);
    }
    /// 点歌那边要搜歌、要在频道里说话。
    fn music_events(&mut self, at: f64) -> Result<()> {
        let Some(voice) = self.services.voice.clone() else {
            return Ok(());
        };
        for (cid, text) in voice.take_notices() {
            if self.channel_enabled(cid)? {
                self.note(cid, discord_safe(&text));
            }
        }
        for s in voice.take_searches() {
            let paid = self.services.paid_search();
            let ticket = if self.channel_enabled(s.channel)? {
                self.engine.song_search(&s, paid, at)?
            } else {
                Err("这里不能点歌".into())
            };
            match ticket {
                Err(why) => voice.found(s.key, Err(why)),
                Ok(ticket) => {
                    let (svc, voice) = (self.services, voice.clone());
                    self.background(async move {
                        let found = svc.find_songs(ticket, &s.query, now).await?;
                        voice.found(s.key, Ok(found));
                        Ok(Done::Sent(None))
                    });
                }
            }
        }
        Ok(())
    }

    /// 这次没办成，至少让叫它的人看得到。
    fn warn_caller(&mut self, cid: u64, message_id: u64) {
        let emoji = "⚠️".into();
        self.aside(cid, Outgoing::React { message_id, emoji });
    }

    /// 不属于某一轮回话的消息或反应，在后台发，发不出去就算了。
    fn aside(&mut self, cid: u64, out: Outgoing) {
        let api = self.api.clone();
        let stop = self.stopping.subscribe();
        let valid = self.state.notice_guard(cid, &self.engine);
        self.jobs.push(Box::pin(async move {
            if *stop.borrow() || !valid() {
                return Ok(Done::Sent(None));
            }
            let result = delivery::send_checked(&api, cid, out, &Default::default(), &[], |_| {
                !*stop.borrow() && valid()
            })
            .await;
            Ok(Done::Sent(result.ok().flatten()))
        }));
    }
    /// 回放时接受同样的 Gateway 数据，不必建立真实连接。
    pub async fn event(&mut self, evt: Event, at: f64) -> Result<()> {
        if *self.stopping.borrow() {
            return Ok(());
        }
        let Event { kind, mut data } = evt;
        let cid = id(&data["channel_id"]);
        let gid = id(&data["guild_id"]);
        if !data["guild_id"].is_null() && gid.is_none() {
            return Ok(());
        }
        if kind == "READY"
            && (id(&data["user"]["id"]) != Some(self.policy.application)
                || id(&data["application"]["id"]).is_some_and(|n| n != self.policy.application))
        {
            self.state.online = false;
            return Err(Error::InvalidQuery);
        }
        if matches!(
            kind.as_str(),
            "GUILD_CREATE" | "GUILD_UPDATE" | "GUILD_DELETE"
        ) {
            let Some(g) = id(&data["id"]) else {
                return Ok(());
            };
            if id(&self.state.bot["id"]) != Some(self.policy.application)
                || gid.is_some_and(|n| n != g)
                || !self.joined_guilds && !self.policy.guild(g)
            {
                return Ok(());
            }
        } else if gid.is_some_and(|gid| !self.accepts_guild(gid)) {
            return Ok(());
        }
        if let Some(voice) = &self.services.voice {
            voice.observe(&kind, &data, at);
            if kind.starts_with("VOICE_WORKER") {
                self.music_events(at)?;
            }
        }
        if matches!(
            kind.as_str(),
            "VOICE_STATE_UPDATE" | "VOICE_SERVER_UPDATE" | "VOICE_WORKER" | "VOICE_WORKER_EXIT"
        ) {
            return Ok(());
        }
        if kind == "GUILD_CREATE"
            && let Some(g) = data.as_object_mut()
        {
            g.remove("voice_states");
        }
        let me = id(&self.state.bot["id"]);
        match kind.as_str() {
            "MESSAGE_CREATE" => self.message(data, false, at, Retry::default()).await?,
            "MESSAGE_UPDATE" => self.message(data, true, at, Retry::default()).await?,
            "MESSAGE_DELETE" | "MESSAGE_DELETE_BULK" => {
                let Some(cid) = cid else { return Ok(()) };
                let mut ids: Vec<_> = if kind == "MESSAGE_DELETE" {
                    id(&data["id"]).into_iter().collect()
                } else {
                    data["ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(id)
                        .collect()
                };
                // 等待项已核过私信入口，尚未交给引擎。原服消失后也要接受本私信频道的撤回。
                ids.retain(|mid| {
                    let Some(w) = self.state.waiting_dms.get(mid) else {
                        return true;
                    };
                    if gid.is_none() && w.channel == cid && !self.state.channels.contains_key(&cid)
                    {
                        self.state.forget(*mid);
                    }
                    false
                });
                // 归档的帖子不在快照里，那里删掉的消息也要从记录里去掉。
                let ours = match self.state.location(cid) {
                    // 它暂时不在这段私信挂着的那个服务器里，撤回的话也要从记录里去掉。
                    Some((_, Some(user))) => gid.is_none() && self.accepts_dm(Some(user)),
                    Some((g, None)) => {
                        gid == Some(g) && (self.in_scope(cid) || self.state.paused(cid))
                    }
                    None => gid.is_none() || self.accepts_channel(cid),
                };
                if ids.is_empty() || !ours {
                    return Ok(());
                }
                for &mid in &ids {
                    self.state.forget(mid);
                }
                self.engine.handle_delete(cid, &ids)?;
            }
            "TYPING_START" => {
                if let (Some(c), Some(u)) = (cid, id(&data["user_id"]))
                    && Some(u) != me
                    && data["member"]["user"]["bot"] != true
                    && self.placed(c, gid, Some(u))
                {
                    self.engine.handle_typing(c, at);
                }
            }
            "MESSAGE_REACTION_ADD"
            | "MESSAGE_REACTION_REMOVE"
            | "MESSAGE_REACTION_REMOVE_EMOJI"
            | "MESSAGE_REACTION_REMOVE_ALL" => self.reacted(&kind, &data, at)?,
            "INTERACTION_CREATE" => self.interaction(data, at).await?,
            _ => {
                if kind == "DISCONNECTED" && self.state.online {
                    self.connections.clear();
                    self.disconnected_at = Some(at);
                }
                let back = match kind.as_str() {
                    "READY" => {
                        self.connections.clear();
                        if !self.joined_guilds
                            && let Some(guilds) = data["guilds"].as_array_mut()
                        {
                            guilds.retain(|g| id(&g["id"]).is_some_and(|g| self.policy.guild(g)));
                        }
                        true
                    }
                    "RESUMED" => true,
                    "GUILD_CREATE" | "GUILD_DELETE" => {
                        let guild = id(&data["id"]).ok_or(Error::InvalidQuery)?;
                        if kind == "GUILD_DELETE" || data["unavailable"] == true {
                            self.connections.remove(&guild);
                        }
                        if data["unavailable"] == true {
                            self.paused_at
                                .entry(guild)
                                .or_insert(self.disconnected_at.unwrap_or(at));
                            false
                        } else {
                            self.state.unavailable.contains(&guild)
                        }
                    }
                    _ => false,
                };
                // 清理过期的出了错，也要先记下已经连上了。
                let mut result = if back {
                    self.expire_deferred(at)
                } else {
                    Ok(())
                };
                self.uploads.observe(&kind, &data);
                let changed = gid.or_else(|| id(&data["id"]));
                let placed = self.state.structure(&kind, data, &mut self.engine);
                result = result.and(placed);
                // 点歌要知道语音频道的名字，以及自己进不进得去。
                if let (Some(voice), Some(gid), Some(bot)) = (&self.services.voice, changed, me)
                    && matches!(
                        kind.as_str(),
                        "GUILD_CREATE"
                            | "GUILD_UPDATE"
                            | "GUILD_MEMBER_UPDATE"
                            | "GUILD_ROLE_CREATE"
                            | "GUILD_ROLE_UPDATE"
                            | "GUILD_ROLE_DELETE"
                            | "CHANNEL_CREATE"
                            | "CHANNEL_UPDATE"
                            | "CHANNEL_DELETE"
                    )
                    && let Some(guild) = self.state.guilds.get(&gid)
                {
                    voice.set_places(gid, super::admin::voice_places(guild, bot));
                }
                if matches!(
                    kind.as_str(),
                    "GUILD_CREATE" | "CHANNEL_CREATE" | "THREAD_CREATE" | "READY" | "RESUMED"
                ) {
                    result = result.and(self.restore());
                }
                if !self.logged_ready
                    && kind == "GUILD_CREATE"
                    && me == Some(self.policy.application)
                    && self.state.online
                    && !self.state.guilds.is_empty()
                    && (self.joined_guilds
                        || self.policy.channels.is_empty()
                        || self.policy.channels.iter().any(|&cid| self.permitted(cid)))
                {
                    self.logged_ready = true;
                    crate::info!(
                        "已登录：{}（ID {}），在 {} 个服务器里（dsbot {}）",
                        self.state.bot["username"].as_str().unwrap_or("bot"),
                        self.policy.application,
                        self.state.guilds.len() + self.state.unavailable.len(),
                        crate::VERSION
                    );
                }
                if back && self.state.online {
                    if matches!(kind.as_str(), "READY" | "RESUMED") {
                        // 新会话要等各服快照。连续不可用的时间从首次中断算，不能因重新登录而延长。
                        let since = self.disconnected_at.take().unwrap_or(at);
                        self.paused_at
                            .retain(|gid, _| self.state.unavailable.contains(gid));
                        for &gid in &self.state.unavailable {
                            self.paused_at.entry(gid).or_insert(since);
                        }
                    } else if let Some(gid) = changed {
                        self.paused_at.remove(&gid);
                    }
                    result = result.and(self.resume_deferred(at));
                    for cid in self.active.iter().copied().collect::<Vec<_>>() {
                        result = result.and(self.start(cid, at));
                    }
                }
                result?;
            }
        }
        Ok(())
    }

    /// 这件事确实发生在记着的那个频道里。私信里只认对方本人做的。
    fn placed(&self, cid: u64, gid: Option<u64>, user: Option<u64>) -> bool {
        self.permitted(cid)
            && self
                .state
                .location(cid)
                .is_some_and(|(home, partner)| match partner {
                    Some(p) => gid.is_none() && user.is_none_or(|u| u == p),
                    None => gid == Some(home),
                })
    }

    /// 有人在消息下面点了表情，或者收回了。
    fn reacted(&mut self, kind: &str, data: &Value, at: f64) -> Result<()> {
        let (Some(cid), Some(mid)) = (id(&data["channel_id"]), id(&data["message_id"])) else {
            return Ok(());
        };
        let user = id(&data["user_id"]);
        if !self.placed(cid, id(&data["guild_id"]), user) {
            return Ok(());
        }
        let emoji = incoming::reacted_with(&data["emoji"]);
        if kind == "MESSAGE_REACTION_REMOVE_ALL" {
            self.engine.handle_unreaction(cid, mid, None, None);
            return Ok(());
        }
        let Some(emoji) = emoji else { return Ok(()) };
        if kind != "MESSAGE_REACTION_ADD" {
            self.engine.handle_unreaction(cid, mid, user, Some(&emoji));
            return Ok(());
        }
        let me = Some(self.policy.application);
        let member = &data["member"];
        let Some(uid) = user.filter(|_| user != me && member["user"]["bot"] != true) else {
            return Ok(());
        };
        let own = match id(&data["message_author_id"]) {
            Some(author) => Some(author) == me,
            None => self.state.own.ids.contains(&mid),
        };
        let name = match self.state.users.get(&uid) {
            Some(user) => incoming::display(user, member),
            None if member["user"].is_null() => "对方",
            None => incoming::display(&member["user"], member),
        }
        .to_owned();
        self.engine
            .handle_reaction((cid, mid, own), (uid, &name), emoji, at)
    }

    async fn message(&mut self, mut data: Value, edit: bool, at: f64, retry: Retry) -> Result<()> {
        let me = id(&self.state.bot["id"]);
        let gid = id(&data["guild_id"]);
        // Discord 的补发先于 RESUMED。允许入库和撤回，恢复后再驱动发送。
        let (Some(_), Some(cid), Some(mid)) = (me, id(&data["channel_id"]), id(&data["id"])) else {
            return Ok(());
        };
        // 等待项已经核过私信入口。首次绑定前，局部编辑可能既没带作者，也查不到归属。
        // 网关补发的原消息即使已挤出最近的去重记录，也不能覆盖编辑或提前触发处理。
        if let Some(w) = self.state.waiting_dms.get_mut(&mid) {
            if gid.is_none()
                && w.channel == cid
                && !self.state.channels.contains_key(&cid)
                && data
                    .get("author")
                    .is_none_or(|a| id(&a["id"]) == Some(w.user))
            {
                self.state.messages.insert(mid);
                if edit && let (Some(old), Some(new)) = (w.data.as_object_mut(), data.as_object()) {
                    old.extend(new.clone());
                }
            }
            return Ok(());
        }
        if let Some(g) = gid
            && self.accepts_channel(cid)
        {
            // 归档后又有人说话、刚被拉进的私密帖子：还没收到这个频道的资料。
            // 前面还有没查清的，排在它们后面。
            if let Some(stray) = self.strays.get_mut(&cid) {
                if stray.messages.len() < MAX_STRAYS {
                    stray.messages.push((data, edit));
                }
                return Ok(());
            }
            if !self.learn_now(g, cid, at).await? {
                let stray = Stray {
                    guild: g,
                    due: at + ASK_RETRIES[0],
                    tries: 1,
                    messages: vec![(data, edit)],
                };
                self.strays.insert(cid, stray);
                return Ok(());
            }
        }
        if gid.is_some()
            && (!self.accepts_channel(cid)
                || self.state.homes.contains_key(&cid)
                || self.state.channels.get(&cid).map(|p| p.guild_id) != gid)
            || gid.is_none()
                && (!self.accepts_dm(
                    id(&data["author"]["id"]).or_else(|| self.state.homes.get(&cid).map(|h| h.0)),
                ) || self.state.channels.contains_key(&cid))
        {
            return Ok(());
        }
        let edited = edit && !data["edited_timestamp"].is_null();
        if !edit && !self.state.messages.insert(mid) {
            return Ok(());
        }
        if edit {
            if let Some(full) = self.state.merge(mid, &data) {
                data = full;
            } else if data.get("content").is_none() || data.get("author").is_none() {
                if gid.is_none() && !self.state.homes.contains_key(&cid) {
                    return Ok(());
                }
                let path = format!("/channels/{cid}/messages/{mid}");
                let ask = tokio::time::timeout(ASK_WAIT, self.api.call("GET", &path, None));
                let Ok(Ok(mut full)) = self.jobs.wait(ask).await else {
                    return Ok(());
                };
                if id(&full["id"]) != Some(mid) || id(&full["channel_id"]) != Some(cid) {
                    return Ok(());
                }
                if let Some(g) = gid {
                    full["guild_id"] = g.to_string().into();
                }
                data = full;
            }
        }
        let Some(user) = id(&data["author"]["id"]) else {
            return Ok(());
        };
        if Some(user) == me {
            self.state.own.insert(mid);
            return Ok(());
        }
        if !matches!(data["type"].as_u64(), Some(0 | 19)) {
            return Ok(());
        }
        let guild = if let Some(g) = gid {
            if data["author"]["bot"] != true && data["webhook_id"].is_null() && !edit {
                self.state.spoke(g, user, at);
            }
            g
        } else {
            if !self.accepts_dm(Some(user))
                || data["author"]["bot"] == true
                || !data["webhook_id"].is_null()
            {
                return Ok(());
            }
            self.state.users.insert(user, data["author"].clone());
            let home = if edit {
                // 编辑只改写已有的记录，不产生新的授权。
                self.state
                    .homes
                    .get(&cid)
                    .filter(|h| h.0 == user)
                    .map(|h| h.1)
            } else {
                match self.dm_home(user, cid, &data, at, retry).await {
                    Ok(Some(home)) => home,
                    Ok(None) => return Ok(()),
                    Err(err) => {
                        self.warn_caller(cid, mid);
                        return Err(err);
                    }
                }
            };
            let Some(g) = home else { return Ok(()) };
            g
        };
        let g = match self.state.guilds.get(&guild) {
            Some(g) => g,
            // 它暂时不在那个服务器里，本人改了私信，记录照样跟着改。
            None if edit && gid.is_none() => &Value::Null,
            None => return Ok(()),
        };
        let place = self.state.channels.get(&cid);
        let parent = place.and_then(|p| p.parent_id);
        let category = place.and_then(|p| p.category_id);
        let context = Context {
            guild_id: Some(guild),
            channel_id: Some(cid),
            parent_id: parent,
            category_id: category,
        };
        let aliases = incoming::aliases(
            self.engine
                .settings
                .get("aliases", context)
                .and_then(Value::as_str)
                .unwrap_or(""),
        );
        let ctx = incoming::Context {
            bot_id: self.policy.application,
            dm_guild: gid.is_none().then_some(guild),
            parent,
            category,
            aliases: &aliases,
            own_ids: &self.state.own.ids,
            http: self.http,
        };
        let Some(mut msg) = incoming::convert_in_guild(&data, &ctx, g) else {
            return Ok(());
        };
        // 触发自动换服的第一条已从等待队列取出，和跟着换服的后续消息一样保护。
        msg.moved_dm = msg.private && retry.moved_to(guild);
        self.state.cache(
            mid,
            data,
            (!edit && gid.is_some() && !msg.is_bot).then_some(at),
        );
        let called = !edit && !msg.is_bot && (msg.private || msg.addressed());
        let stored = if edit {
            self.engine.handle_edit(msg, edited, at)
        } else {
            self.engine.handle_message(msg, at).map(drop)
        };
        if let Err(err) = stored {
            if called {
                self.warn_caller(cid, mid);
            }
            return Err(err);
        }
        self.active.insert(cid);
        self.start(cid, at)
    }

    /// 定下这段私信用哪个服务器，要说明的话先说。外层 None 是这条先不处理。
    async fn dm_home(
        &mut self,
        user: u64,
        cid: u64,
        data: &Value,
        at: f64,
        mut retry: Retry,
    ) -> Result<Option<Option<u64>>> {
        let Some(mid) = id(&data["id"]) else {
            return Ok(None);
        };
        // 前面还有没确认完的：跟在它后面，不另外去问。
        if let Some(due) = self
            .state
            .waiting_dms
            .range(..mid)
            .filter(|(_, w)| w.channel == cid)
            .map(|(_, w)| w.due)
            .reduce(f64::max)
        {
            self.wait_for_home((user, cid), mid, data, due, retry)?;
            return Ok(None);
        }
        let home = {
            let bind = self.state.bind(
                &self.api,
                &mut self.engine,
                self.db,
                (user, cid),
                retry.guild,
                at,
            );
            match self.jobs.wait(tokio::time::timeout(ASK_WAIT, bind)).await {
                Ok(home) => home?,
                Err(_) => Home::Unsure,
            }
        };
        let (chosen, note) = match home {
            Home::Bound(gid, note) => (Some(gid), note),
            Home::Nowhere(note) => (None, note),
            Home::Unsure => {
                if let Some(wait) = ASK_RETRIES.get(retry.tries) {
                    retry.tries += 1;
                    self.wait_for_home((user, cid), mid, data, at + wait, retry)?;
                    return Ok(None);
                }
                // 跟在后面等的几条也一起算没处理，免得一条条轮流说同一句。
                self.state.waiting_dms.retain(|_, w| w.channel != cid);
                (None, Some(DM_UNSURE.into()))
            }
        };
        if let Some(text) = note.filter(|_| self.state.online) {
            let out = Outgoing::Text {
                text,
                reply_to: None,
                ping: false,
            };
            let (api, db) = (self.api.clone(), self.db);
            let delivered = self
                .write_now(async move {
                    let sent = delivery::send(&api, cid, out, &Default::default())
                        .await
                        .ok()
                        .flatten();
                    if sent.is_some() && chosen.is_some() {
                        db.mark_dm_noticed(user as i64, "dm_memory", at)?;
                    }
                    Ok(sent)
                })
                .await?;
            if let Written::Done(Some(n)) = delivered {
                self.state.own.insert(n);
            }
        }
        Ok(Some(chosen))
    }

    fn wait_for_home(
        &mut self,
        (user, channel): (u64, u64),
        message: u64,
        data: &Value,
        due: f64,
        mut retry: Retry,
    ) -> Result<()> {
        if retry.guild.is_none() {
            retry.guild = self.db.dm_home(user as i64)?.map(|(g, _)| g as u64);
        }
        self.state.waiting_dms.insert(
            message,
            Waiting {
                user,
                channel,
                data: data.clone(),
                due,
                retry,
            },
        );
        Ok(())
    }

    /// 先前没查到的频道再查一次。
    async fn retry_strays(&mut self, at: f64) -> Result<()> {
        let due = (self.strays.iter())
            .filter(|&(&cid, s)| s.due <= at || self.state.location(cid).is_some())
            .map(|(&cid, _)| cid)
            .collect::<Vec<_>>();
        let start = Instant::now();
        let mut result = Ok(());
        for cid in due {
            if start.elapsed() > RETRY_WAIT {
                break;
            }
            let Some(mut stray) = self.strays.remove(&cid) else {
                continue;
            };
            let known = self.learn_now(stray.guild, cid, at).await;
            if !matches!(known, Ok(true)) {
                result = result.and(known.map(drop));
                if let Some(wait) = ASK_RETRIES.get(stray.tries) {
                    stray.due = at + wait;
                    stray.tries += 1;
                    self.strays.insert(cid, stray);
                } else {
                    let lost = stray.messages.len();
                    crate::warning!("一直查不到 {cid} 是哪个频道，丢掉了 {lost} 条消息");
                    let me = self.policy.application;
                    let last = stray.messages.iter().rev().find(|(data, edit)| {
                        let mut named = data["mentions"].as_array().into_iter().flatten();
                        !edit && named.any(|who| id(&who["id"]) == Some(me))
                    });
                    if let Some(mid) = last.and_then(|(data, _)| id(&data["id"])) {
                        self.warn_caller(cid, mid);
                    }
                }
                continue;
            }
            for (data, edit) in stray.messages {
                let done = self.message(data, edit, at, Retry::default()).await;
                result = result.and(done);
            }
        }
        result
    }

    async fn retry_dms(&mut self, at: f64) -> Result<()> {
        // 按消息编号依次取。前一条换了服务器，后面几条跟着换。
        let due = self
            .state
            .waiting_dms
            .iter()
            .filter_map(|(&mid, w)| (w.due <= at).then_some(mid))
            .collect::<Vec<_>>();
        let start = Instant::now();
        let mut result = Ok(());
        for mid in due {
            if start.elapsed() > RETRY_WAIT {
                break;
            }
            if let Some(w) = self.state.waiting_dms.remove(&mid) {
                // 排队期间保留去重标记，只有真正重试时才放行。
                self.state.messages.remove(mid);
                let done = self.message(w.data, false, at, w.retry).await;
                result = result.and(done);
            }
        }
        result
    }

    /// 快照里没有的频道，用一次查询补上。返回 false 是一时问不到，过几秒再来。
    async fn learn_now(&mut self, gid: u64, cid: u64, at: f64) -> Result<bool> {
        if self.state.location(cid).is_some() {
            return Ok(true);
        }
        if self.state.unavailable.contains(&gid) {
            return Ok(false);
        }
        if !self.state.guilds.contains_key(&gid) {
            return Ok(true);
        }
        match self.state.ask(cid, at) {
            Ask::Go => {}
            Ask::Waiting => return Ok(false),
            Ask::Refused => return Ok(true),
        }
        let path = format!("/channels/{cid}");
        let ask = tokio::time::timeout(ASK_WAIT, self.api.call("GET", &path, None));
        let found = self.jobs.wait(ask).await;
        if let Ok(Ok(channel)) = found {
            if id(&channel["id"]) == Some(cid) && id(&channel["guild_id"]) == Some(gid) {
                self.state.adopt(gid, channel, &mut self.engine)?;
            }
        } else if !matches!(found, Ok(Err(e)) if e.hidden()) {
            self.state.ask_again(cid);
            return Ok(false);
        }
        if self.state.location(cid).is_none() {
            self.state.refused(cid, at);
        }
        Ok(true)
    }

    fn restore(&mut self) -> Result<()> {
        for (&cid, p) in &self.state.channels {
            if !self.accepts_channel(cid) {
                continue;
            }
            let ctx = Context {
                guild_id: Some(p.guild_id),
                channel_id: Some(cid),
                parent_id: p.parent_id,
                category_id: p.category_id,
            };
            if self
                .engine
                .settings
                .get("bubble", ctx)
                .and_then(Value::as_str)
                .is_some_and(|s| !matches!(s, "" | "off"))
                && self
                    .engine
                    .register(cid, p.guild_id, p.parent_id, p.category_id, None)?
            {
                self.active.insert(cid);
            }
        }
        if self.policy.direct_messages {
            for &cid in self.db.dm_reach_channels()?.keys() {
                if let Some(&(u, g)) = self.state.homes.get(&(cid as u64))
                    && self.accepts_guild(g)
                    && self.state.guilds.contains_key(&g)
                    && self.engine.register(cid as u64, g, None, None, Some(u))?
                {
                    self.state.users.entry(u).or_insert_with(
                        || serde_json::json!({"id":u.to_string(),"username":"对方"}),
                    );
                    self.active.insert(cid as u64);
                }
            }
        }
        Ok(())
    }
    fn start(&mut self, cid: u64, at: f64) -> Result<()> {
        if let Some(&(user, gid)) = self.state.homes.get(&cid)
            && (!super::state::dm_open(&self.engine, gid)
                || self.state.cached_member(gid, user, at) != Some(true))
        {
            return Ok(());
        }
        if self.permitted(cid)
            && let Some(info) = self.state.info(cid)
        {
            let step = match self.engine.start(cid, &info, at) {
                Ok(step) => step,
                Err(err) => {
                    let calls = self.engine.waiting(cid);
                    return self.stumble(cid, &calls, err, at);
                }
            };
            if let Step::WaitUntil(until) = step {
                self.wakes.insert(cid, until);
            }
            self.enqueue(step)?;
        }
        Ok(())
    }
    pub async fn run(&mut self, mut rx: mpsc::Receiver<Event>) -> Result<()> {
        self.run_events(&mut rx).await
    }
    pub async fn run_events(&mut self, rx: &mut mpsc::Receiver<Event>) -> Result<()> {
        let mut interval = tokio::time::interval(Duration::from_secs_f64(
            self.cfg.bot.tick_seconds.clamp(0.5, 5.),
        ));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        while !*self.stopping.borrow() {
            let wake = self.wakes.values().copied().fold(f64::INFINITY, f64::min);
            let pause = Duration::from_secs_f64((wake - now()).clamp(0., 60.));
            let mut checked = false;
            let result = tokio::select! {
                e=rx.recv()=>if let Some(e)=e{self.event(e,now()).await}else{break},
                _=interval.tick()=>{checked=true;self.tick(now()).await},
                Some(done)=self.jobs.next(),if !self.jobs.is_empty()=>done.and_then(|done|self.completed(done,now())),
                _=tokio::time::sleep(pause),if wake.is_finite()=>self.wake(now()),
            };
            self.survive(result, checked)?;
        }
        Ok(())
    }

    /// 某个频道的一次操作出错，不能带着所有服务器正在回的话一起退出。
    /// 只数定时检查：连着都出错多半是磁盘或数据库坏了，交给外面重启。
    /// 中间收到别的消息、加上了表情，都不说明它好了。
    fn survive(&mut self, result: Result<()>, checked: bool) -> Result<()> {
        let Err(err) = result else {
            if checked {
                self.failures = 0;
            }
            return Ok(());
        };
        self.failures += u32::from(checked);
        crate::error!("处理时出错，跳过这一次：{err}");
        if self.failures < MAX_FAILURES {
            Ok(())
        } else {
            Err(err)
        }
    }

    fn wake(&mut self, at: f64) -> Result<()> {
        let due = (self.wakes.iter())
            .filter_map(|(&cid, &t)| (t <= at).then_some(cid))
            .collect::<Vec<_>>();
        // 一个频道出错，其余的照常看。
        let mut result = Ok(());
        for cid in due {
            self.wakes.remove(&cid);
            result = result.and(self.start(cid, at));
        }
        result
    }
}
