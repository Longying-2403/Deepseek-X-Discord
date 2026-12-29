//! 点歌。找歌、下载、排队、放歌在辅助进程里，见 worker.rs 和 music.rs。
//! 这里转发主网关的语音状态，核对频道权限，管联网搜索的次数和预算。辅助进程没有任何密钥。
mod process;
#[cfg(test)]
mod tests;
mod worker;

pub use worker::{MODE, serve};

use crate::{
    actions::{MusicOp, Removal},
    discord::{
        gateway::{Event, VoiceState},
        id,
    },
    music::Board,
    textutil::one_line,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    cell::RefCell,
    collections::HashMap,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};

/// 一次点歌最多等多久。找歌、拿信息、进频道、等第一首下载，各有自己的时限，加起来不会超过它。
const REQUEST_WAIT: Duration = Duration::from_secs(240);
/// 只是看看在放什么，马上就有结果。
const BOARD_WAIT: Duration = Duration::from_millis(2000);
const RESTART: [f64; 4] = [5., 30., 120., 600.];
const BROKEN: &str = "点歌的程序出错了，正在重启，过一会儿再点";
const ODD: &str = "点歌的时候出错了";

#[derive(Clone)]
pub struct Voice(Rc<RefCell<Inner>>);

/// 某个服务器的一个语音频道：名字、进不去的原因、人数上限。
#[derive(Clone, Default)]
pub struct Place {
    pub id: u64,
    pub name: String,
    pub problem: Option<String>,
    /// 满员了就进不去。有“移动成员”权限的不受限制，写 0。
    pub limit: usize,
}

/// 谁要做什么。said 是他那条消息的原文，模型把链接抄错一两个字时用来改正。
pub struct Ask {
    pub user: u64,
    pub name: String,
    pub said: String,
    pub op: MusicOp,
}

/// 播放面板上的一次操作，和办完以后面板该写什么。
#[derive(Clone, Debug, Deserialize)]
pub struct Pressed {
    #[serde(rename = "texts")]
    text: [String; 1],
    /// 他不在它放歌的语音频道里，所以什么都没做。
    pub outside: bool,
    /// 这次点上的那首，点错了就删它。
    pub added: Option<String>,
    pub board: Board,
}
impl Pressed {
    pub fn text(&self) -> &str {
        &self.text[0]
    }
}

/// 辅助进程请这边按歌名搜 B站视频。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SongSearch {
    pub key: u64,
    pub guild: u64,
    pub channel: u64,
    pub user: u64,
    pub query: String,
}

#[derive(Default)]
struct Guild {
    /// 谁在哪个语音频道，是不是 bot。
    people: HashMap<u64, (u64, bool)>,
    places: HashMap<u64, Place>,
    /// 主网关确认过它自己在哪个语音频道。
    here: Option<u64>,
    playing: Option<String>,
}

struct Inner {
    application: u64,
    /// 辅助进程的程序，和它的下载文件夹。
    folders: (PathBuf, PathBuf),
    events: mpsc::Sender<Event>,
    gateway: mpsc::Sender<VoiceState>,
    worker: Option<mpsc::Sender<Value>>,
    guilds: HashMap<u64, Guild>,
    pending: HashMap<u64, oneshot::Sender<Value>>,
    searches: Vec<SongSearch>,
    notices: Vec<(u64, String)>,
    serial: u64,
    failures: usize,
    /// 上一个辅助进程确实退出了，才能启动新的。
    gone: bool,
    restart_at: f64,
    /// 正在重启辅助进程。
    starting: bool,
    leaving: bool,
    connected: bool,
}

impl Voice {
    /// 启动辅助进程，program 是 dsbot 自己。启动不了时返回原因，文字功能照常。
    pub async fn launch(
        application: u64,
        program: &Path,
        cache: &Path,
        gateway: mpsc::Sender<VoiceState>,
        events: mpsc::Sender<Event>,
    ) -> Result<Self, String> {
        let worker = process::launch(application, program, cache, events.clone()).await?;
        let folders = (program.to_owned(), cache.to_owned());
        Ok(Self::new(application, folders, worker, gateway, events))
    }

    /// 离线回放用：接上替身，不启动任何进程。
    pub fn attached(
        application: u64,
        worker: mpsc::Sender<Value>,
        gateway: mpsc::Sender<VoiceState>,
        events: mpsc::Sender<Event>,
    ) -> Self {
        Self::new(application, Default::default(), worker, gateway, events)
    }

    fn new(
        application: u64,
        folders: (PathBuf, PathBuf),
        worker: mpsc::Sender<Value>,
        gateway: mpsc::Sender<VoiceState>,
        events: mpsc::Sender<Event>,
    ) -> Self {
        Self(Rc::new(RefCell::new(Inner {
            application,
            folders,
            events,
            gateway,
            worker: Some(worker),
            guilds: HashMap::new(),
            pending: HashMap::new(),
            searches: Vec::new(),
            notices: Vec::new(),
            // 重启辅助进程以后，旧请求的编号不会和新的撞上。
            serial: u64::from(rand::random::<u32>()) << 20,
            failures: 0,
            gone: false,
            restart_at: 0.,
            starting: false,
            leaving: false,
            connected: false,
        })))
    }

    pub fn enabled(&self, guild: u64) -> bool {
        self.0.borrow().guilds.contains_key(&guild)
    }

    /// 现在在放什么，写进给模型看的那一句。
    pub fn status(&self, guild: u64) -> Option<String> {
        self.0.borrow().guilds.get(&guild)?.playing.clone()
    }

    /// 管理员不许它在这个文字频道说话以后，一起听歌的人仍然能让它停下。
    pub fn listens_with(&self, guild: u64, user: u64) -> bool {
        let inner = self.0.borrow();
        inner
            .guilds
            .get(&guild)
            .is_some_and(|g| g.here.is_some() && g.people.get(&user).map(|p| p.0) == g.here)
    }

    /// 语音频道的名字和权限变了。
    pub fn set_places(&self, guild: u64, places: Vec<Place>) {
        let mut inner = self.0.borrow_mut();
        let Some(g) = inner.guilds.get_mut(&guild) else {
            return;
        };
        let before = std::mem::take(&mut g.places);
        g.places = places.into_iter().map(|p| (p.id, p)).collect();
        let renamed = |p: &Place| before.get(&p.id).is_none_or(|old| old.name != p.name);
        let names: Vec<_> = (g.places.values().filter(|p| renamed(p)))
            .map(|p| json!([p.id, p.name]))
            .collect();
        if !names.is_empty() {
            inner.send(json!({"op":"places","guild_id":guild,"names":names}));
        }
    }

    /// 按顺序办这几件事，返回每件的结果。round 是模型一轮里写的几个动作：编号都照这一轮开始时的队列算。
    pub fn request(
        &self,
        guild: u64,
        channel: u64,
        asks: &[Ask],
    ) -> impl Future<Output = Vec<String>> + use<> {
        let count = asks.len();
        let answer = (self.0.borrow_mut()).request(guild, channel, asks, true);
        async move {
            let failed = |text: &str| vec![text.to_owned(); count.max(1)];
            match done(answer, REQUEST_WAIT).await {
                Ok(done) => match serde_json::from_value::<Vec<String>>(done["texts"].clone()) {
                    Ok(texts) if !texts.is_empty() => texts,
                    _ => failed(ODD),
                },
                Err(why) => failed(why),
            }
        }
    }

    /// 播放面板上的一次操作。马上交给辅助进程，办完才有结果。
    pub fn press(
        &self,
        guild: u64,
        channel: u64,
        ask: Ask,
    ) -> impl Future<Output = Result<Pressed, &'static str>> + use<> {
        let answer = (self.0.borrow_mut()).request(guild, channel, &[ask], false);
        async move { serde_json::from_value(done(answer, REQUEST_WAIT).await?).map_err(|_| ODD) }
    }

    /// 播放面板现在该写什么。
    pub fn board(&self, guild: u64) -> impl Future<Output = Result<Board, &'static str>> + use<> {
        let answer = (self.0.borrow_mut()).ask(json!({"op":"board","guild_id":guild}));
        async move {
            let mut done = done(answer, BOARD_WAIT).await?;
            serde_json::from_value(done["board"].take()).map_err(|_| ODD)
        }
    }

    /// 他在不在这个服务器的语音频道里。
    pub fn present(&self, guild: u64, user: u64) -> bool {
        let inner = self.0.borrow();
        (inner.guilds.get(&guild)).is_some_and(|g| g.people.contains_key(&user))
    }

    pub fn take_searches(&self) -> Vec<SongSearch> {
        std::mem::take(&mut self.0.borrow_mut().searches)
    }

    /// 搜到的视频和标题，或者这次不能搜的原因。
    pub fn found(&self, key: u64, result: Result<Vec<(String, String)>, String>) {
        let msg = match result {
            Ok(all) => json!({"op":"found","key":key,"results":all}),
            Err(why) => json!({"op":"found","key":key,"refused":why}),
        };
        self.0.borrow_mut().send(msg);
    }

    /// 自动放下一首、下载失败、离开时要在频道里说的话。
    pub fn take_notices(&self) -> Vec<(u64, String)> {
        std::mem::take(&mut self.0.borrow_mut().notices)
    }

    pub fn observe(&self, kind: &str, v: &Value, at: f64) {
        let mut inner = self.0.borrow_mut();
        let guild = id(&v["guild_id"]);
        match kind {
            "READY" => {
                // 主网关重新登录，原来的语音会话都没了。
                for g in inner.guilds.values_mut() {
                    *g = Guild::default();
                }
                inner.send(json!({"op":"reset"}));
            }
            "GUILD_CREATE" if v["unavailable"] != true => {
                let Some(gid) = id(&v["id"]) else { return };
                let me = inner.application;
                let g = inner.guilds.entry(gid).or_default();
                g.people = v["voice_states"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| Some((id(&s["user_id"])?, (id(&s["channel_id"])?, is_bot(s)))))
                    .collect();
                g.here = g.people.remove(&me).map(|p| p.0);
                inner.introduce(gid);
            }
            // 服务器暂时故障（unavailable）不是退出，歌接着放。
            "GUILD_DELETE" if v["unavailable"] != true => {
                if let Some(gid) = id(&v["id"]) {
                    inner.guilds.remove(&gid);
                    inner.send(json!({"op":"leave","guild_id":gid}));
                }
            }
            "VOICE_STATE_UPDATE" => {
                let (Some(gid), Some(user)) = (guild, id(&v["user_id"])) else {
                    return;
                };
                let (channel, me) = (id(&v["channel_id"]), user == inner.application);
                let Some(g) = inner.guilds.get_mut(&gid) else {
                    return;
                };
                if me {
                    g.here = channel;
                    // 只交出本 Bot 的会话编号，不传成员资料。
                    inner.send(json!({"op":"state","guild_id":gid,"data":{
                        "guild_id":v["guild_id"],"user_id":v["user_id"],
                        "session_id":v["session_id"],"channel_id":v["channel_id"]}}));
                    return;
                }
                let bot = is_bot(v);
                match channel {
                    Some(cid) => g.people.insert(user, (cid, bot)),
                    None => g.people.remove(&user),
                };
                inner.send(json!({"op":"person","guild_id":gid,"user_id":user,
                    "channel_id":channel,"bot":bot}));
            }
            "VOICE_SERVER_UPDATE" => {
                if let Some(gid) = guild.filter(|g| inner.guilds.contains_key(g)) {
                    inner.send(json!({"op":"server","guild_id":gid,"data":{
                        "guild_id":v["guild_id"],"token":v["token"],"endpoint":v["endpoint"]}}));
                }
            }
            // 主网关的心跳没有回应：网络悄悄断过
            "DISCONNECTED" if v["silent"] == true => inner.send(json!({"op":"stale"})),
            "VOICE_WORKER" => inner.heard(v),
            "VOICE_WORKER_EXIT" => inner.lost(at),
            _ => {}
        }
    }

    /// 辅助进程意外退出后，隔一阵重新启动。返回要做的启动工作，由事件循环在后台执行。
    pub fn restart(
        &self,
        at: f64,
    ) -> Option<impl Future<Output = Result<mpsc::Sender<Value>, String>> + use<>> {
        let mut inner = self.0.borrow_mut();
        if !inner.gone || inner.starting || inner.leaving || at < inner.restart_at {
            return None;
        }
        inner.starting = true;
        let (application, folders) = (inner.application, inner.folders.clone());
        let events = inner.events.clone();
        Some(async move { process::launch(application, &folders.0, &folders.1, events).await })
    }

    pub fn restarted(&self, result: Result<mpsc::Sender<Value>, String>, at: f64) {
        let mut inner = self.0.borrow_mut();
        inner.starting = false;
        match result {
            Ok(worker) => {
                crate::info!("点歌的辅助进程重新启动了");
                inner.worker = Some(worker);
                inner.gone = false;
                let guilds: Vec<_> = inner.guilds.keys().copied().collect();
                for gid in guilds {
                    inner.introduce(gid);
                }
            }
            Err(why) => {
                crate::warning!("点歌的辅助进程没能重新启动：{why}");
                inner.schedule(at);
            }
        }
    }

    /// 关机：不再接新的点歌，离开所有语音频道。
    pub fn leave(&self) {
        let mut inner = self.0.borrow_mut();
        inner.leaving = true;
        inner.send(json!({"op":"reset"}));
    }
    /// 还有没退出的语音频道。
    pub fn active(&self) -> bool {
        self.0.borrow().guilds.values().any(|g| g.here.is_some())
    }

    /// 联调用：只连上语音，不放任何东西。
    pub fn probe(&self, guild: u64, channel: u64) {
        let msg = json!({"op":"join","guild_id":guild,"channel_id":channel});
        self.0.borrow_mut().send(msg);
    }
    pub fn connected(&self) -> bool {
        self.0.borrow().connected
    }
    pub fn failed(&self) -> bool {
        self.0.borrow().worker.is_none()
    }
}

/// 等辅助进程办完。
async fn done(
    answer: Option<oneshot::Receiver<Value>>,
    wait: Duration,
) -> Result<Value, &'static str> {
    match tokio::time::timeout(wait, answer.ok_or(BROKEN)?).await {
        Ok(Ok(done)) => Ok(done),
        Ok(Err(_)) => Err(BROKEN),
        Err(_) => Err("点歌太久没有结果，过一会儿再试"),
    }
}

fn is_bot(state: &Value) -> bool {
    state["bot"] == true || state["member"]["user"]["bot"] == true
}

/// 辅助进程认的动作名和参数。
fn action(ask: &Ask) -> Value {
    let (op, query, targets) = match &ask.op {
        MusicOp::Play(query) => ("play", query.as_str(), None),
        MusicOp::Skip => ("skip", "", None),
        MusicOp::Pause => ("pause", "", None),
        MusicOp::Resume => ("resume", "", None),
        MusicOp::Stop => ("stop", "", None),
        MusicOp::Queue => ("queue", "", None),
        MusicOp::Clear => ("clear", "", None),
        MusicOp::Remove(which) => ("remove", "", Some(target(which))),
    };
    let mut item = json!({"user_id":ask.user,"name":one_line(&ask.name, 32),"op":op,"query":query});
    if let Some(target) = targets {
        item["targets"] = json!([target]);
    }
    // 只有话里真的有 B站视频时才带上原文。
    let said = ask.said.to_lowercase();
    if op == "play"
        && ["bili", "b23.tv", "bv", "av"]
            .iter()
            .any(|w| said.contains(w))
    {
        item["said"] = json!(ask.said.chars().take(2000).collect::<String>());
    }
    item
}

fn target(which: &Removal) -> String {
    match which {
        Removal::Latest => String::new(),
        Removal::Index(n) => n.to_string(),
        Removal::Query(q) => q.clone(),
    }
}

impl Inner {
    fn send(&mut self, msg: Value) {
        if let Some(worker) = &self.worker
            && worker.try_send(msg).is_err()
        {
            // 收不进去：进程没了或者卡住了。关掉它的输入，等退出事件来了再重启。
            self.worker = None;
        }
    }

    fn ask(&mut self, mut msg: Value) -> Option<oneshot::Receiver<Value>> {
        if self.leaving {
            return None;
        }
        self.serial += 1;
        let key = self.serial;
        msg["key"] = key.into();
        let (tx, rx) = oneshot::channel();
        self.pending.retain(|_, waiting| !waiting.is_closed());
        self.send(msg);
        self.worker.as_ref()?;
        self.pending.insert(key, tx);
        Some(rx)
    }

    fn request(
        &mut self,
        guild: u64,
        channel: u64,
        asks: &[Ask],
        round: bool,
    ) -> Option<oneshot::Receiver<Value>> {
        let g = self.guilds.get(&guild)?;
        // 同一个人接着写的几个删歌一起删，编号按删之前的队列算。
        let mut items = Vec::<Value>::new();
        for ask in asks {
            let mut item = action(ask);
            if item["op"] == "remove"
                && let Some(last) = items.last_mut()
                && last["op"] == "remove"
                && last["user_id"] == item["user_id"]
            {
                let more = item["targets"][0].take();
                last["targets"].as_array_mut()?.push(more);
                continue;
            }
            if let Some(&(cid, _)) = g.people.get(&ask.user) {
                let place = g.places.get(&cid).cloned().unwrap_or_default();
                let inside = g.people.values().filter(|p| p.0 == cid).count();
                let problem = place.problem.or_else(|| {
                    (place.limit > 0 && inside >= place.limit && g.here != Some(cid))
                        .then(|| format!("「{}」满员了，我进不去", place.name))
                });
                item["voice"] = json!({"id":cid,"name":place.name,"problem":problem});
            }
            if round {
                item["sep"] = "；".into();
            }
            items.push(item);
        }
        self.ask(json!({"op":"request","guild_id":guild,"channel_id":channel,
            "round":round,"items":items}))
    }

    /// 把这个服务器现在谁在哪个语音频道告诉辅助进程。
    fn introduce(&mut self, guild: u64) {
        let Some(g) = self.guilds.get(&guild) else {
            return;
        };
        let people: Vec<_> = (g.people.iter())
            .map(|(uid, (cid, bot))| json!([uid, cid, bot]))
            .collect();
        let names: Vec<_> = g.places.values().map(|p| json!([p.id, p.name])).collect();
        self.send(json!({"op":"people","guild_id":guild,"people":people}));
        self.send(json!({"op":"places","guild_id":guild,"names":names}));
    }

    fn heard(&mut self, v: &Value) {
        let guild = id(&v["guild_id"]);
        match v["op"].as_str() {
            Some("done") => {
                self.failures = 0;
                let waiting = v["key"].as_u64().and_then(|key| self.pending.remove(&key));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(v.clone());
                }
            }
            Some("gateway") => {
                if let Some(guild) = guild.filter(|g| self.guilds.contains_key(g)) {
                    let channel = id(&v["channel_id"]);
                    let _ = self.gateway.try_send(VoiceState { guild, channel });
                }
            }
            Some("say") => {
                if let (Some(channel), Some(text)) = (id(&v["channel_id"]), v["text"].as_str()) {
                    self.notices.push((channel, one_line(text, 1500)));
                }
            }
            Some("status") => {
                if let Some(g) = guild.and_then(|g| self.guilds.get_mut(&g)) {
                    g.playing = v["text"].as_str().map(|s| one_line(s, 300));
                }
            }
            Some("search") => {
                if let (Some(key), Some(guild), Some(channel), Some(user), Some(query)) = (
                    v["key"].as_u64(),
                    guild.filter(|g| self.guilds.contains_key(g)),
                    id(&v["channel_id"]),
                    id(&v["user_id"]),
                    v["query"].as_str(),
                ) {
                    self.searches.push(SongSearch {
                        key,
                        guild,
                        channel,
                        user,
                        query: one_line(query, 200),
                    });
                }
            }
            Some("log") => {
                let text = one_line(v["text"].as_str().unwrap_or_default(), 800);
                match v["level"].as_str() {
                    Some("INFO") => crate::info!("点歌：{text}"),
                    _ => crate::warning!("点歌：{text}"),
                }
            }
            Some("connected") => self.connected = true,
            Some("reconnecting" | "disconnected") => self.connected = false,
            _ => {}
        }
    }

    fn schedule(&mut self, at: f64) {
        let wait = RESTART[self.failures.min(RESTART.len() - 1)];
        self.failures += 1;
        self.restart_at = at + wait;
    }

    fn lost(&mut self, at: f64) {
        self.worker = None;
        self.gone = true;
        self.connected = false;
        self.pending.clear();
        self.searches.clear();
        for (&guild, g) in &mut self.guilds {
            g.playing = None;
            if g.here.is_some() {
                let gone = VoiceState {
                    guild,
                    channel: None,
                };
                let _ = self.gateway.try_send(gone);
            }
        }
        if !self.leaving {
            crate::warning!("点歌的辅助进程退出了，过一会儿重新启动");
            self.schedule(at);
        }
    }
}
