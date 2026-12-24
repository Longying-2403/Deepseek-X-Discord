//! 频道请求、打字等待与 REST 投递都可与后续 Discord 事件交错。引擎状态只由此事件循环修改。
mod interactions;
mod jobs;
mod uploads;
use super::{
    Restrictions,
    admin::Admin,
    commands, delivery,
    gateway::Event,
    id, incoming,
    owner::Owner,
    rest::{Api, DiscordError},
    state::State,
};
use crate::{
    config::AppConfig,
    engine::Outgoing,
    engine::{Engine, Step, tools::Services},
    net::{Http, HttpClient},
    settings::Context,
    store::Store,
};
use futures_util::{StreamExt, future::LocalBoxFuture, stream::FuturesUnordered};
use jobs::Done;
use rusqlite::{Error, Result};
use serde_json::Value;
use std::{
    collections::HashSet,
    time::{Duration, SystemTime, UNIX_EPOCH},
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
    shared: bool,
) -> std::result::Result<(), DiscordError> {
    let mut failed = None;
    for (guild, path, body) in commands::targets(r, shared) {
        if let Err(err) = api.call("PUT", &path, Some(body)).await {
            if guild.is_none() {
                return Err(err);
            }
            failed = Some(err);
        }
    }
    failed.map_or(Ok(()), Err)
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
    jobs: FuturesUnordered<LocalBoxFuture<'a, Result<Done<'a>>>>,
    // 同步处理事件时也可能正等待已提交的 Discord 写请求。事件循环被取消后仍能收尾。
    immediate: Option<LocalBoxFuture<'a, Result<Option<u64>>>>,
    stopping: watch::Sender<bool>,
    // 弱引用在断线时立即失效，即使限流结束前已经重连，也必须重新检查。
    connection: std::rc::Rc<()>,
    disconnected_at: Option<f64>,
    deferred: Vec<jobs::Deferred<'a>>,
    logged_ready: bool,
    active: HashSet<u64>,
    admin: Admin,
    owner: Owner,
    announcing: bool,
    notices: interactions::Notices,
    uploads: uploads::Queue,
    name_limits: super::mentions::Limits,
    last_prune: f64,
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
            jobs: FuturesUnordered::new(),
            immediate: None,
            stopping: watch::Sender::new(false),
            connection: Default::default(),
            disconnected_at: None,
            deferred: Vec::new(),
            logged_ready: false,
            active: HashSet::new(),
            admin: Admin::default(),
            owner: Owner::default(),
            announcing: false,
            notices: Default::default(),
            uploads: Default::default(),
            name_limits: Default::default(),
            last_prune: 0.,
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
    /// 不属于某一轮回话的消息或反应，在后台发，发不出去就算了。
    fn aside(&mut self, cid: u64, out: Outgoing) {
        let api = self.api.clone();
        let stop = self.stopping.subscribe();
        let valid = self.state.notice_guard(cid, &self.engine);
        self.jobs.push(Box::pin(async move {
            if *stop.borrow() || !valid() {
                return Ok(Done::Sent(None));
            }
            let result = delivery::send_checked(&api, cid, out, &Default::default(), &[], || {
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
            "MESSAGE_CREATE" | "MESSAGE_UPDATE" => {
                // Discord 的补发先于 RESUMED。允许入库和撤回，恢复后再驱动发送。
                if me.is_none() {
                    return Ok(());
                }
                let (Some(cid), Some(mid)) = (cid, id(&data["id"])) else {
                    return Ok(());
                };
                if gid.is_some()
                    && (!self.accepts_channel(cid)
                        || self.state.homes.contains_key(&cid)
                        || self.state.channels.get(&cid).map(|p| p.guild_id) != gid)
                    || gid.is_none()
                        && (!self.accepts_dm(
                            id(&data["author"]["id"])
                                .or_else(|| self.state.homes.get(&cid).map(|h| h.0)),
                        ) || self.state.channels.contains_key(&cid))
                {
                    return Ok(());
                }
                let edit = kind == "MESSAGE_UPDATE";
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
                        let Ok(mut full) = self
                            .api
                            .call("GET", &format!("/channels/{cid}/messages/{mid}"), None)
                            .await
                        else {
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
                    if edit {
                        let Some(&(u, g)) = self.state.homes.get(&cid) else {
                            return Ok(());
                        };
                        if u != user {
                            return Ok(());
                        }
                        match self.state.member(&self.api, g, user, at).await {
                            Some(true) => {}
                            Some(false) => {
                                self.engine.suspend(cid);
                                return Ok(());
                            }
                            None => return Ok(()),
                        }
                        g
                    } else {
                        let Ok(binding) = tokio::time::timeout(
                            Duration::from_millis(1500),
                            self.state
                                .bind(&self.api, &mut self.engine, self.db, user, cid, at),
                        )
                        .await
                        else {
                            return Ok(());
                        };
                        let (chosen, note) = binding?;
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
                            if let Some(n) = delivered {
                                self.state.own.insert(n);
                            }
                        }
                        let Some(g) = chosen else { return Ok(()) };
                        g
                    }
                };
                let Some(g) = self.state.guilds.get(&guild) else {
                    return Ok(());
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
                let Some(msg) = incoming::convert_in_guild(&data, &ctx, g) else {
                    return Ok(());
                };
                self.state.cache(
                    mid,
                    data,
                    (!edit && gid.is_some() && !msg.is_bot).then_some(at),
                );
                if edit {
                    self.engine.handle_edit(msg, edited, at)?;
                } else {
                    self.engine.handle_message(msg, at)?;
                }
                self.active.insert(cid);
                self.start(cid, at)?;
            }
            "MESSAGE_DELETE" | "MESSAGE_DELETE_BULK" => {
                let Some(cid) = cid else { return Ok(()) };
                if !self.in_scope(cid)
                    || self
                        .state
                        .location(cid)
                        .and_then(|(g, u)| u.is_none().then_some(g))
                        != gid
                {
                    return Ok(());
                }
                let ids: Vec<_> = if kind == "MESSAGE_DELETE" {
                    id(&data["id"]).into_iter().collect()
                } else {
                    data["ids"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(id)
                        .collect()
                };
                for &mid in &ids {
                    self.state.forget(mid);
                }
                self.engine.handle_delete(cid, &ids)?;
            }
            "TYPING_START" => {
                if let (Some(c), Some(u)) = (cid, id(&data["user_id"]))
                    && self.permitted(c)
                    && Some(u) != me
                    && data["member"]["user"]["bot"] != true
                    && self
                        .state
                        .location(c)
                        .is_some_and(|(g, person)| match person {
                            Some(p) => p == u && gid.is_none(),
                            None => gid == Some(g),
                        })
                {
                    self.engine.handle_typing(c, at);
                }
            }
            "INTERACTION_CREATE" => self.interaction(data, at).await?,
            _ => {
                if kind == "DISCONNECTED" && self.state.online {
                    self.connection = Default::default();
                    self.disconnected_at = Some(at);
                }
                if kind == "READY" {
                    self.connection = Default::default();
                    self.discard_deferred(at)?;
                }
                self.uploads.observe(&kind, &data);
                self.state.structure(&kind, data, &mut self.engine)?;
                if matches!(
                    kind.as_str(),
                    "GUILD_CREATE" | "CHANNEL_CREATE" | "THREAD_CREATE" | "READY" | "RESUMED"
                ) {
                    self.restore()?;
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
                    eprintln!("Discord 网关与服务器已就绪");
                }
                if kind == "RESUMED" {
                    self.resume_deferred(at)?;
                    for cid in self.active.iter().copied().collect::<Vec<_>>() {
                        self.start(cid, at)?;
                    }
                }
            }
        }
        Ok(())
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
            let step = self.engine.start(cid, &info, at)?;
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
            tokio::select! {
                e=rx.recv()=>if let Some(e)=e{self.event(e,now()).await?}else{break},
                _=interval.tick()=>self.tick(now()).await?,
                Some(done)=self.jobs.next(),if !self.jobs.is_empty()=>self.completed(done?,now())?,
            }
        }
        Ok(())
    }
}
